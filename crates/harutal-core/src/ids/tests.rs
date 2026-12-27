//! Unit tests for `ids`.

use std::collections::HashSet;
use std::time::Duration;

use newtype_uuid::GenericUuid as _;
use serde_json::json;

use super::*;
use crate::test_support::{fixed_timestamp, fixed_uuid};

#[test]
fn sha256_digest_hashes_known_input() {
    let digest = Sha256Digest::from_bytes(b"");
    assert_eq!(
        digest.to_hex(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        Sha256Digest::from_bytes(b"abc").to_hex(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(digest.as_bytes().len(), 32);
    assert_eq!(Sha256Digest::from_array(digest.into_bytes()), digest);
    assert_eq!(digest.to_string(), digest.to_hex());
}

#[test]
fn sha256_digest_hex_is_strict_lowercase_64_chars() {
    let hex = "ab".repeat(32);
    let digest = Sha256Digest::from_hex(&hex).unwrap();
    assert_eq!(digest.to_hex(), hex);
    assert_eq!(hex.parse::<Sha256Digest>().unwrap(), digest);
    assert!(Sha256Digest::from_hex(&hex.to_uppercase()).is_err());
    assert!(Sha256Digest::from_hex(&hex[..63]).is_err());
    assert!(Sha256Digest::from_hex(&format!("{hex}0")).is_err());
    assert!(Sha256Digest::from_hex(&format!("0x{}", &hex[2..])).is_err());
    assert!(Sha256Digest::from_hex(&format!("{}zz", &hex[..62])).is_err());
    assert!(Sha256Digest::from_hex(&format!(" {}", &hex[..63])).is_err());
    assert!(Sha256Digest::from_hex("").is_err());
}

#[test]
fn sha256_digest_serde_round_trip_is_strict() {
    let digest = Sha256Digest::from_bytes(b"harutal");
    let json = serde_json::to_string(&digest).unwrap();
    assert_eq!(json, format!("\"{}\"", digest.to_hex()));
    let decoded: Sha256Digest = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, digest);
    assert!(
        serde_json::from_str::<Sha256Digest>(&format!("\"{}\"", digest.to_hex().to_uppercase()))
            .is_err()
    );
    assert!(serde_json::from_str::<Sha256Digest>("42").is_err());
}

#[test]
fn sha256_digest_debug_prints_hex() {
    let digest = Sha256Digest::from_bytes(b"");
    let debug = format!("{digest:?}");
    assert!(debug.starts_with("Sha256Digest("));
    assert!(debug.contains(&digest.to_hex()));
}

#[test]
fn seq_is_transparent_zero_based_u64() {
    assert_eq!(Seq::default().0, 0);
    assert_eq!(Seq::from(7).0, 7);
    assert_eq!(Seq(42).to_string(), "42");
    assert!(Seq(1) < Seq(2));
    assert_eq!(serde_json::to_string(&Seq(9)).unwrap(), "9");
    assert_eq!(serde_json::from_str::<Seq>("9").unwrap(), Seq(9));
    let mut values = HashSet::new();
    values.insert(Seq(0));
    assert!(values.contains(&Seq(0)));
}

#[test]
fn block_id_parses_canonical_values() {
    assert_eq!(BlockId::parse("block 0").unwrap(), BlockId::new(0));
    assert_eq!(BlockId::parse("block 1").unwrap(), BlockId::new(1));
    assert_eq!(BlockId::parse("block 12").unwrap(), BlockId::new(12));
    assert_eq!(BlockId::parse("block14").unwrap(), BlockId::new(14));
    assert_eq!(BlockId::parse("Block 14").unwrap(), BlockId::new(14));
    assert_eq!(BlockId::parse("  block 14  ").unwrap(), BlockId::new(14));
    assert_eq!(BlockId::parse("b14").unwrap(), BlockId::new(14));
    assert_eq!(
        BlockId::parse("block 18446744073709551615").unwrap(),
        BlockId::new(u64::MAX)
    );
    assert_eq!("block 42".parse::<BlockId>().unwrap(), BlockId::from(42));
    assert_eq!("b42".parse::<BlockId>().unwrap(), BlockId::from(42));
    assert_eq!(BlockId::new(7).to_string(), "block 7");
    assert_eq!(BlockId::new(7).as_u64(), 7);
    assert_eq!(BlockId::from(3), BlockId::new(3));
    assert_eq!(
        serde_json::to_string(&BlockId::new(3)).unwrap(),
        "\"block 3\""
    );
    assert_eq!(
        serde_json::from_str::<BlockId>("\"block 3\"").unwrap(),
        BlockId::new(3)
    );
    assert_eq!(
        serde_json::from_str::<BlockId>("\"b3\"").unwrap(),
        BlockId::new(3)
    );
}

#[test]
fn block_id_rejects_noncanonical_values() {
    for invalid in [
        "",
        "b",
        "block",
        "0",
        "1",
        "14",
        "block 00",
        "block 01",
        "block 007",
        "block -1",
        "block +1",
        "block 1x",
        "block 0x10",
        "block 18446744073709551616",
        "b00",
        "b01",
        "b-1",
        "b1x",
        "blocks 1",
    ] {
        assert!(
            BlockId::parse(invalid).is_err(),
            "expected {invalid:?} to be rejected"
        );
    }
    assert!(serde_json::from_str::<BlockId>("\"b01\"").is_err());
    assert!(serde_json::from_str::<BlockId>("1").is_err());
}

#[test]
fn block_id_ordering_is_numeric() {
    assert!(BlockId::new(2) < BlockId::new(10));
    assert!(BlockId::new(0) < BlockId::new(1));
    let mut ids = vec![BlockId::new(10), BlockId::new(2), BlockId::new(0)];
    ids.sort();
    assert_eq!(
        ids,
        vec![BlockId::new(0), BlockId::new(2), BlockId::new(10)]
    );
}

#[test]
fn block_range_invariants_and_queries() {
    let range = BlockRange::new(BlockId::new(2), BlockId::new(5)).unwrap();
    assert_eq!(range.from, BlockId::new(2));
    assert_eq!(range.to, BlockId::new(5));
    assert!(BlockRange::new(BlockId::new(3), BlockId::new(3)).is_ok());
    assert!(BlockRange::new(BlockId::new(6), BlockId::new(5)).is_err());

    assert!(!range.contains(BlockId::new(1)));
    assert!(range.contains(BlockId::new(2)));
    assert!(range.contains(BlockId::new(3)));
    assert!(range.contains(BlockId::new(5)));
    assert!(!range.contains(BlockId::new(6)));

    let inner = BlockRange::new(BlockId::new(3), BlockId::new(4)).unwrap();
    let same = BlockRange::new(BlockId::new(2), BlockId::new(5)).unwrap();
    let wider = BlockRange::new(BlockId::new(1), BlockId::new(6)).unwrap();
    let left_overlap = BlockRange::new(BlockId::new(0), BlockId::new(2)).unwrap();
    let right_overlap = BlockRange::new(BlockId::new(5), BlockId::new(7)).unwrap();
    let disjoint = BlockRange::new(BlockId::new(6), BlockId::new(8)).unwrap();

    assert!(range.contains_range(&inner));
    assert!(range.contains_range(&same));
    assert!(!range.contains_range(&wider));
    assert!(!range.contains_range(&left_overlap));

    assert!(range.intersects(&inner));
    assert!(range.intersects(&same));
    assert!(range.intersects(&wider));
    assert!(range.intersects(&left_overlap));
    assert!(range.intersects(&right_overlap));
    assert!(!range.intersects(&disjoint));
    assert!(!disjoint.intersects(&range));
}

#[test]
fn block_range_serde_round_trip_and_validation() {
    let range = BlockRange::new(BlockId::new(0), BlockId::new(3)).unwrap();
    let value = serde_json::to_value(range).unwrap();
    assert_eq!(value, json!({ "from": "block 0", "to": "block 3" }));
    let decoded: BlockRange = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, range);
    assert!(serde_json::from_value::<BlockRange>(json!({ "from": "b4", "to": "b3" })).is_err());
    assert!(serde_json::from_value::<BlockRange>(json!({ "from": "b01", "to": "b3" })).is_err());
    assert!(serde_json::from_value::<BlockRange>(json!({ "from": "b0" })).is_err());
    assert_eq!(
        serde_json::from_value::<BlockRange>(json!({ "from": "b0", "to": "b3" })).unwrap(),
        range
    );
}

#[test]
fn host_uuid_ids_are_uuidv7_and_round_trip() {
    let timestamp = uuid::Timestamp::from_unix(uuid::NoContext, 1, 0);
    let session = SessionId::new_v7(timestamp);
    let turn = TurnId::new_v7(timestamp);
    let step = StepId::new_v7(timestamp);
    let request = RequestId::new_v7(timestamp);
    let approval = ApprovalId::new_v7(timestamp);
    let compaction = CompactionId::new_v7(timestamp);
    let chain = ChainId::new_v7(timestamp);
    for id in [
        session.to_string(),
        turn.to_string(),
        step.to_string(),
        request.to_string(),
        approval.to_string(),
        compaction.to_string(),
        chain.to_string(),
    ] {
        assert_eq!(id.len(), 36);
    }
    assert_eq!(session.get_version_num(), 7);
    let encoded = serde_json::to_string(&session).unwrap();
    let decoded: SessionId = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, session);
    assert_eq!(session.to_string(), encoded.trim_matches('"'));
}

#[test]
fn non_empty_string_ids_reject_empty_and_round_trip() {
    assert!(CallId::try_new(String::new()).is_err());
    assert!(ResponseId::try_new(String::new()).is_err());
    assert!(ProviderId::try_new(String::new()).is_err());
    assert!(ModelId::try_new(String::new()).is_err());
    assert!(ToolName::try_new(String::new()).is_err());
    assert!(ReasoningLevel::try_new(String::new()).is_err());

    let call = CallId::try_new("call_1".to_owned()).unwrap();
    assert_eq!(call.to_string(), "call_1");
    assert_eq!(call.as_ref(), "call_1");
    assert_eq!(call.clone().into_inner(), "call_1");
    assert_eq!(serde_json::to_string(&call).unwrap(), "\"call_1\"");
    assert_eq!(serde_json::from_str::<CallId>("\"call_1\"").unwrap(), call);
    assert!(serde_json::from_str::<CallId>("\"\"").is_err());

    let tool = ToolName::try_new("fs.read".to_owned()).unwrap();
    assert_eq!(tool.to_string(), "fs.read");
    let mut tools = std::collections::BTreeMap::new();
    tools.insert(tool.clone(), 1u32);
    assert_eq!(
        tools.get(&ToolName::try_new("fs.read".to_owned()).unwrap()),
        Some(&1)
    );
}

#[test]
fn base_url_normalizes_http_and_https() {
    let with_slash = BaseUrl::parse("https://api.example.com/v1/").unwrap();
    let without_slash = BaseUrl::parse("https://api.example.com/v1").unwrap();
    assert_eq!(with_slash, without_slash);
    assert_eq!(with_slash.to_string(), "https://api.example.com/v1");
    assert_eq!(with_slash.as_str(), "https://api.example.com/v1");

    let root = BaseUrl::parse("https://api.example.com/").unwrap();
    let root_no_slash = BaseUrl::parse("https://api.example.com").unwrap();
    assert_eq!(root, root_no_slash);
    assert_eq!(root.as_str(), "https://api.example.com/");

    let double = BaseUrl::parse("https://api.example.com/v1//").unwrap();
    assert_eq!(double.as_str(), "https://api.example.com/v1/");
    assert_ne!(double, without_slash);

    let http = BaseUrl::parse("http://localhost:8080/").unwrap();
    assert_eq!(http.as_str(), "http://localhost:8080/");

    let mut set = HashSet::new();
    set.insert(with_slash);
    assert!(set.contains(&without_slash));

    let encoded = serde_json::to_string(&root).unwrap();
    assert_eq!(encoded, "\"https://api.example.com/\"");
    assert_eq!(serde_json::from_str::<BaseUrl>(&encoded).unwrap(), root);
}

#[test]
fn base_url_rejects_non_http_and_malformed_urls() {
    for invalid in [
        "",
        "not a url",
        "ftp://example.com",
        "file:///tmp/base",
        "mailto:user@example.com",
        "https://",
        "ws://example.com/v1",
        "https://user:pass@example.com/v1",
        "https://user@example.com/v1",
        "https://:pass@example.com/v1",
    ] {
        assert!(
            BaseUrl::parse(invalid).is_err(),
            "expected {invalid:?} to be rejected"
        );
    }
    assert!(serde_json::from_str::<BaseUrl>("\"ftp://example.com\"").is_err());
    assert!(serde_json::from_str::<BaseUrl>("42").is_err());
}

#[test]
fn api_protocol_serde_and_display() {
    assert_eq!(
        serde_json::to_string(&ApiProtocol::ChatCompletions).unwrap(),
        "\"chat_completions\""
    );
    assert_eq!(
        serde_json::to_string(&ApiProtocol::Responses).unwrap(),
        "\"responses\""
    );
    assert_eq!(ApiProtocol::ChatCompletions.to_string(), "chat_completions");
    assert_eq!(
        serde_json::from_str::<ApiProtocol>("\"responses\"").unwrap(),
        ApiProtocol::Responses
    );
    assert!(serde_json::from_str::<ApiProtocol>("\"chat\"").is_err());
}

#[test]
fn secret_string_debug_is_redacted_and_value_is_explicit() {
    use secrecy::ExposeSecret as _;

    let secret = SecretString::from("super-secret-value".to_owned());
    let debug = format!("{secret:?}");
    assert!(debug.contains("[REDACTED]"));
    assert!(!debug.contains("super-secret-value"));
    assert_eq!(secret.expose_secret(), "super-secret-value");
    let from_str = SecretString::from("another-secret");
    assert_eq!(from_str.expose_secret(), "another-secret");
}

#[test]
fn duration_millis_round_trips_as_integer_milliseconds() {
    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Sample {
        #[serde(with = "crate::ids::duration_millis")]
        duration_ms: Duration,
    }

    let sample = Sample {
        duration_ms: Duration::from_millis(1500),
    };
    let encoded = serde_json::to_string(&sample).unwrap();
    assert_eq!(encoded, "{\"duration_ms\":1500}");
    assert_eq!(serde_json::from_str::<Sample>(&encoded).unwrap(), sample);
    assert!(serde_json::from_str::<Sample>("{\"duration_ms\":-1}").is_err());
}

#[test]
fn millis_timestamp_normalizes_sub_millisecond_input_and_formats_exactly() {
    let sub_ms: Timestamp = "2026-01-02T03:04:05.006789123Z".parse().unwrap();
    let normalized = MillisTimestamp::new(sub_ms);
    assert_eq!(
        normalized.to_string(),
        "2026-01-02T03:04:05.006Z",
        "sub-millisecond input floors to exactly three fractional digits"
    );
    assert_eq!(
        normalized.as_timestamp(),
        "2026-01-02T03:04:05.006Z".parse::<Timestamp>().unwrap(),
        "normalized instant is exact milliseconds"
    );
    assert_eq!(
        normalized.as_timestamp().subsec_nanosecond(),
        6_000_000,
        "nanoseconds below one millisecond are cleared"
    );
    assert_eq!(
        MillisTimestamp::new("2026-01-02T03:04:05Z".parse().unwrap()).to_string(),
        "2026-01-02T03:04:05.000Z",
        "whole seconds keep exactly three fractional digits"
    );
    assert_eq!(
        MillisTimestamp::new("2026-01-02T03:04:05.120999Z".parse().unwrap()).to_string(),
        "2026-01-02T03:04:05.120Z",
        "trailing fractional zeros are preserved"
    );
    assert_eq!(
        MillisTimestamp::new("1969-12-31T23:59:59.999999999Z".parse().unwrap()).to_string(),
        "1969-12-31T23:59:59.999Z",
        "pre-epoch sub-millisecond input floors toward the earlier instant"
    );
    assert_eq!(
        MillisTimestamp::new("1969-12-31T23:59:59.9994Z".parse().unwrap()).to_string(),
        "1969-12-31T23:59:59.999Z",
        "pre-epoch fractional milliseconds floor instead of truncating toward zero"
    );
}

#[test]
fn millis_timestamp_normalization_preserves_instant_ordering() {
    let earlier: Timestamp = "2026-01-02T03:04:05.006100Z".parse().unwrap();
    let later: Timestamp = "2026-01-02T03:04:05.006900Z".parse().unwrap();
    assert!(earlier < later, "raw timestamps are ordered");
    assert_eq!(
        MillisTimestamp::new(earlier),
        MillisTimestamp::new(later),
        "sub-millisecond instants in one millisecond collapse deterministically"
    );
    let next_ms: Timestamp = "2026-01-02T03:04:05.007000Z".parse().unwrap();
    assert!(
        MillisTimestamp::new(later).as_timestamp() < MillisTimestamp::new(next_ms).as_timestamp(),
        "normalized ordering is monotonic across millisecond boundaries"
    );
    assert_eq!(
        MillisTimestamp::new(Timestamp::MIN)
            .as_timestamp()
            .subsec_nanosecond(),
        0,
        "minimum timestamp normalizes to exact milliseconds"
    );
    assert_eq!(
        MillisTimestamp::new(Timestamp::MAX).to_string(),
        "9999-12-30T22:00:00.999Z",
        "maximum timestamp floors to exact milliseconds"
    );
}

#[test]
fn millis_timestamp_serde_round_trips_and_helper_matches() {
    let sub_ms: Timestamp = "2026-01-02T03:04:05.006789123Z".parse().unwrap();
    let normalized = MillisTimestamp::new(sub_ms);
    let encoded = serde_json::to_string(&normalized).unwrap();
    assert_eq!(
        encoded, "\"2026-01-02T03:04:05.006Z\"",
        "wrapper serializes exactly three fractional digits"
    );
    assert_eq!(
        serde_json::from_str::<MillisTimestamp>(&encoded).unwrap(),
        normalized,
        "wrapper round-trips"
    );
    assert_eq!(
        serde_json::from_str::<MillisTimestamp>("\"2026-01-02T03:04:05.006789123Z\"").unwrap(),
        normalized,
        "wrapper deserialization floors sub-millisecond input"
    );
    assert_eq!(
        serde_json::from_str::<MillisTimestamp>("\"2026-01-02T04:04:05.006789123+01:00\"").unwrap(),
        normalized,
        "wrapper deserialization normalizes offsets to UTC"
    );
    assert!(
        serde_json::from_str::<MillisTimestamp>("\"not-a-timestamp\"").is_err(),
        "invalid timestamp is rejected"
    );
    assert_eq!(
        timestamp_millis::format(sub_ms),
        "2026-01-02T03:04:05.006Z",
        "helper formats exactly three fractional digits"
    );
    assert_eq!(
        timestamp_millis::normalize(sub_ms),
        normalized.as_timestamp(),
        "helper normalizes to exact milliseconds"
    );

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Sample {
        #[serde(with = "crate::ids::timestamp_millis")]
        created_at: Timestamp,
    }

    let sample = Sample { created_at: sub_ms };
    let encoded = serde_json::to_string(&sample).unwrap();
    assert_eq!(
        encoded, "{\"created_at\":\"2026-01-02T03:04:05.006Z\"}",
        "field helper serializes normalized milliseconds"
    );
    let parsed: Sample =
        serde_json::from_str("{\"created_at\":\"2026-01-02T03:04:05.006789123Z\"}").unwrap();
    assert_eq!(
        parsed.created_at,
        normalized.as_timestamp(),
        "field helper deserialization floors sub-millisecond input"
    );
    assert_eq!(
        serde_json::from_str::<Sample>(&encoded).unwrap(),
        Sample {
            created_at: normalized.as_timestamp(),
        },
        "field helper round-trips"
    );
}

#[test]
fn test_support_fixtures_are_usable_with_ids() {
    let timestamp = fixed_timestamp();
    assert_eq!(timestamp.to_string(), "2026-01-02T03:04:05.006Z");
    let raw = fixed_uuid(7);
    let id = SessionId::from_untyped_uuid(raw);
    assert_eq!(id.to_string(), raw.to_string());
}
