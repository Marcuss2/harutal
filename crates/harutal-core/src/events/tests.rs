//! Unit tests for `events`.

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::content::{ImageMediaType, ImageRef, OpaqueProviderPayload};
use crate::error::{DiagnosticError, DiagnosticWarning};
use crate::ids::BaseUrl;
use crate::llm::{ProviderErrorKind, ResponsesRequestState, UsageStats};
use crate::test_support::fixed_timestamp;
use crate::tools::{FsReadArgs, FsReadOutput};

const TS: &str = "2026-01-02T03:04:05.006Z";
const SESSION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11";
const TURN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12";
const STEP_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c13";
const REQUEST_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c14";
const APPROVAL_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c15";
const COMPACTION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c16";
const CHAIN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c17";

fn session_id() -> SessionId {
    SESSION_ID.parse().unwrap()
}

fn turn_id() -> TurnId {
    TURN_ID.parse().unwrap()
}

fn step_id() -> StepId {
    STEP_ID.parse().unwrap()
}

fn request_id() -> RequestId {
    REQUEST_ID.parse().unwrap()
}

fn approval_id() -> ApprovalId {
    APPROVAL_ID.parse().unwrap()
}

fn compaction_id() -> CompactionId {
    COMPACTION_ID.parse().unwrap()
}

fn chain_id() -> ChainId {
    CHAIN_ID.parse().unwrap()
}

fn call_id(value: &str) -> CallId {
    CallId::try_new(value.to_owned()).unwrap()
}

fn response_id() -> ResponseId {
    ResponseId::try_new("resp_1".to_owned()).unwrap()
}

fn provider_id() -> ProviderId {
    ProviderId::try_new("deepseek".to_owned()).unwrap()
}

fn model_id() -> ModelId {
    ModelId::try_new("deepseek-v4".to_owned()).unwrap()
}

fn tool_name() -> ToolName {
    ToolName::try_new("fs.read".to_owned()).unwrap()
}

fn reasoning_level() -> ReasoningLevel {
    ReasoningLevel::try_new("high".to_owned()).unwrap()
}

fn prompt_cache_key() -> PromptCacheKey {
    PromptCacheKey::try_new("0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11".to_owned()).unwrap()
}

fn digest() -> Sha256Digest {
    Sha256Digest::from_array([0xab; 32])
}

fn digest_hex() -> String {
    "ab".repeat(32)
}

fn sdk_digest() -> Sha256Digest {
    Sha256Digest::from_array([0xcd; 32])
}

fn sdk_digest_hex() -> String {
    "cd".repeat(32)
}

fn block_range(from: u64, to: u64) -> BlockRange {
    BlockRange::new(BlockId::new(from), BlockId::new(to)).unwrap()
}

fn origin() -> OriginIdentity {
    OriginIdentity {
        provider: provider_id(),
        base_url: BaseUrl::parse("https://api.deepseek.com/v1").unwrap(),
        model: model_id(),
        api: ApiProtocol::Responses,
        prompt_sha256: digest(),
        sdk_sha256: sdk_digest(),
    }
}

fn origin_json() -> Value {
    json!({
        "provider": "deepseek",
        "base_url": "https://api.deepseek.com/v1",
        "model": "deepseek-v4",
        "api": "responses",
        "prompt_sha256": digest_hex(),
        "sdk_sha256": sdk_digest_hex(),
    })
}

fn provider_item() -> ProviderItem {
    ProviderItem {
        origin: origin(),
        payload: OpaqueProviderPayload(json!({
            "type": "reasoning",
            "encrypted_content": "opaque",
        })),
    }
}

fn provider_item_json() -> Value {
    json!({
        "origin": origin_json(),
        "payload": {"type": "reasoning", "encrypted_content": "opaque"},
    })
}

fn host_tool_call() -> HostToolCall {
    HostToolCall::FsRead(FsReadArgs {
        end_line: None,
        force: None,
        path: "src/lib.rs".to_owned(),
        offset: None,
        limit: Some(200),
    })
}

fn host_tool_call_json() -> Value {
    json!({"tool": "fs.read", "args": {"path": "src/lib.rs", "limit": 200}})
}

fn host_tool_output() -> HostToolOutput {
    HostToolOutput::FsRead(FsReadOutput {
        content: "fn main() {}".to_owned(),
        start_line: 1,
        end_line: 1,
        total_lines: 1,
        truncated: false,
        sha256: digest(),
    })
}

fn host_tool_output_json() -> Value {
    json!({
        "tool": "fs.read",
        "result": {
            "content": "fn main() {}",
            "start_line": 1,
            "end_line": 1,
            "total_lines": 1,
            "truncated": false,
            "sha256": digest_hex(),
        },
    })
}

fn error_summary() -> ProviderErrorSummary {
    ProviderErrorSummary {
        kind: ProviderErrorKind::RateLimit {
            retry_after: Some(Duration::from_millis(2000)),
        },
        message: "rate limited".to_owned(),
        status_code: Some(429),
        provider_request_id: Some("req_abc".to_owned()),
    }
}

fn error_summary_json() -> Value {
    json!({
        "kind": {"kind": "rate_limit", "retry_after_ms": 2000},
        "message": "rate limited",
        "status_code": 429,
        "provider_request_id": "req_abc",
    })
}

fn user_content() -> Vec<UserContentPart> {
    vec![
        UserContentPart::Text {
            text: "describe this".to_owned(),
        },
        UserContentPart::Image(ImageRef {
            sha256: digest(),
            media_type: ImageMediaType::Png,
            bytes: NonZeroU64::new(1234).unwrap(),
            width: NonZeroU32::new(640).unwrap(),
            height: NonZeroU32::new(480).unwrap(),
            name: Some("shot.png".to_owned()),
        }),
    ]
}

fn user_content_json() -> Value {
    json!([
        {"type": "text", "text": "describe this"},
        {
            "type": "image",
            "sha256": digest_hex(),
            "media_type": "png",
            "bytes": 1234,
            "width": 640,
            "height": 480,
            "name": "shot.png",
        },
    ])
}

fn assistant_content() -> Vec<AssistantPart> {
    vec![
        AssistantPart::Text {
            text: "Looking.".to_owned(),
        },
        AssistantPart::Reasoning {
            text: "thinking".to_owned(),
        },
    ]
}

fn assistant_content_json() -> Value {
    json!([
        {"type": "text", "text": "Looking."},
        {"type": "reasoning", "text": "thinking"},
    ])
}

fn event_record(seq: u64, event: SessionEvent) -> LogRecord {
    LogRecord::Event(EventEnvelope::new(Seq(seq), fixed_timestamp(), event))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "test helper takes the payload by value for ergonomic json! call sites"
)]
fn event_json(seq: u64, event_type: &str, data: Value) -> Value {
    json!({
        "kind": "event",
        "seq": seq,
        "ts": TS,
        "type": event_type,
        "data": data,
    })
}

fn header_record() -> LogRecord {
    LogRecord::Header(SessionHeader::new(
        session_id(),
        fixed_timestamp(),
        PathBuf::from("/home/user/project"),
        "0.0.0",
    ))
}

fn assert_roundtrip(name: &str, record: &LogRecord, expected: &Value) {
    let serialized = serde_json::to_value(record).unwrap();
    assert_eq!(&serialized, expected, "serialization mismatch for {name}");
    let parsed: LogRecord = serde_json::from_value(expected.clone()).unwrap();
    assert_eq!(&parsed, record, "deserialization mismatch for {name}");
}

#[test]
fn header_and_envelope_golden_json_roundtrip() {
    let header = header_record();
    let expected_header = json!({
        "kind": "header",
        "format": 1,
        "session_id": SESSION_ID,
        "created_at": TS,
        "workspace": "/home/user/project",
        "app_version": "0.0.0",
    });
    assert_roundtrip("header", &header, &expected_header);
    let LogRecord::Header(value) = &header else {
        panic!("header record must use the header variant");
    };
    assert_eq!(value.format.get(), 1, "header format is version 1");

    let record = event_record(0, SessionEvent::TurnStart { turn_id: turn_id() });
    let expected = event_json(0, "turn/start", json!({"turn_id": TURN_ID}));
    assert_roundtrip("turn/start envelope", &record, &expected);
    let LogRecord::Event(envelope) = &record else {
        panic!("event record must use the event variant");
    };
    assert_eq!(
        envelope.seq,
        Seq(0),
        "envelope seq is the typed 0-based sequence"
    );
    assert_eq!(
        envelope.ts,
        fixed_timestamp(),
        "envelope timestamp is typed"
    );
}

#[test]
fn session_and_turn_events_golden_json() {
    let cases = [
        (
            "system/message",
            event_record(
                1,
                SessionEvent::SystemMessage {
                    text: "You are Harutal.".to_owned(),
                    sha256: digest(),
                },
            ),
            event_json(
                1,
                "system/message",
                json!({"text": "You are Harutal.", "sha256": digest_hex()}),
            ),
        ),
        (
            "instructions/snapshot",
            event_record(
                2,
                SessionEvent::InstructionsSnapshot {
                    sha256: digest(),
                    files: vec![PathBuf::from("/home/user/project/AGENTS.md")],
                    text: "# Rules".to_owned(),
                },
            ),
            event_json(
                2,
                "instructions/snapshot",
                json!({
                    "sha256": digest_hex(),
                    "files": ["/home/user/project/AGENTS.md"],
                    "text": "# Rules",
                }),
            ),
        ),
        (
            "instructions/snapshot empty",
            event_record(
                3,
                SessionEvent::InstructionsSnapshot {
                    sha256: digest(),
                    files: Vec::new(),
                    text: String::new(),
                },
            ),
            event_json(
                3,
                "instructions/snapshot",
                json!({"sha256": digest_hex(), "files": [], "text": ""}),
            ),
        ),
        (
            "turn/start",
            event_record(4, SessionEvent::TurnStart { turn_id: turn_id() }),
            event_json(4, "turn/start", json!({"turn_id": TURN_ID})),
        ),
        (
            "turn/end",
            event_record(
                5,
                SessionEvent::TurnEnd {
                    turn_id: turn_id(),
                    reason: TurnEndReason::Cancelled,
                },
            ),
            event_json(
                5,
                "turn/end",
                json!({"turn_id": TURN_ID, "reason": "cancelled"}),
            ),
        ),
        (
            "user/message",
            event_record(
                6,
                SessionEvent::UserMessage {
                    turn_id: turn_id(),
                    content: user_content(),
                },
            ),
            event_json(
                6,
                "user/message",
                json!({"turn_id": TURN_ID, "content": user_content_json()}),
            ),
        ),
        (
            "assistant/message",
            event_record(
                7,
                SessionEvent::AssistantMessage {
                    turn_id: turn_id(),
                    step_id: step_id(),
                    content: assistant_content(),
                    provider_items: vec![provider_item()],
                    finish_reason: Some(FinishReason::ToolCalls),
                },
            ),
            event_json(
                7,
                "assistant/message",
                json!({
                    "turn_id": TURN_ID,
                    "step_id": STEP_ID,
                    "content": assistant_content_json(),
                    "provider_items": [provider_item_json()],
                    "finish_reason": "tool_calls",
                }),
            ),
        ),
        (
            "assistant/message without finish_reason",
            event_record(
                8,
                SessionEvent::AssistantMessage {
                    turn_id: turn_id(),
                    step_id: step_id(),
                    content: Vec::new(),
                    provider_items: Vec::new(),
                    finish_reason: None,
                },
            ),
            event_json(
                8,
                "assistant/message",
                json!({
                    "turn_id": TURN_ID,
                    "step_id": STEP_ID,
                    "content": [],
                    "provider_items": [],
                }),
            ),
        ),
    ];
    for (name, record, expected) in cases {
        assert_roundtrip(name, &record, &expected);
    }
}

#[test]
fn request_events_golden_json() {
    let cases = [
        (
            "request/header",
            event_record(
                9,
                SessionEvent::RequestHeader {
                    request_id: request_id(),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    origin: origin(),
                    protocol: RequestProtocol::Responses {
                        state: ResponsesRequestState::Stateful {
                            previous_response_id: Some(response_id()),
                        },
                    },
                    reasoning: Some(reasoning_level()),
                    prompt_cache_key: Some(prompt_cache_key()),
                },
            ),
            event_json(
                9,
                "request/header",
                json!({
                    "request_id": REQUEST_ID,
                    "turn_id": TURN_ID,
                    "step_id": STEP_ID,
                    "origin": origin_json(),
                    "protocol": {
                        "api": "responses",
                        "state": {
                            "kind": "stateful",
                            "previous_response_id": "resp_1",
                        },
                    },
                    "reasoning": "high",
                    "prompt_cache_key": "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11",
                }),
            ),
        ),
        (
            "request/header chat without reasoning",
            event_record(
                10,
                SessionEvent::RequestHeader {
                    request_id: request_id(),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    origin: OriginIdentity {
                        api: ApiProtocol::ChatCompletions,
                        ..origin()
                    },
                    protocol: RequestProtocol::ChatCompletions,
                    reasoning: None,
                    prompt_cache_key: None,
                },
            ),
            event_json(
                10,
                "request/header",
                json!({
                    "request_id": REQUEST_ID,
                    "turn_id": TURN_ID,
                    "step_id": STEP_ID,
                    "origin": {
                        "provider": "deepseek",
                        "base_url": "https://api.deepseek.com/v1",
                        "model": "deepseek-v4",
                        "api": "chat_completions",
                        "prompt_sha256": digest_hex(),
                        "sdk_sha256": sdk_digest_hex(),
                    },
                    "protocol": {"api": "chat_completions"},
                }),
            ),
        ),
        (
            "model/switch",
            event_record(
                11,
                SessionEvent::ModelSwitch {
                    request_id: request_id(),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    from_provider: provider_id(),
                    from_model: model_id(),
                    to_provider: provider_id(),
                    to_model: ModelId::try_new("deepseek-v4-mini".to_owned()).unwrap(),
                },
            ),
            event_json(
                11,
                "model/switch",
                json!({
                    "request_id": REQUEST_ID,
                    "turn_id": TURN_ID,
                    "step_id": STEP_ID,
                    "from_provider": "deepseek",
                    "from_model": "deepseek-v4",
                    "to_provider": "deepseek",
                    "to_model": "deepseek-v4-mini",
                }),
            ),
        ),
        (
            "request/attempt",
            event_record(
                11,
                SessionEvent::RequestAttempt {
                    request_id: request_id(),
                    attempt: NonZeroU32::new(1).unwrap(),
                    max_attempts: NonZeroU32::new(4).unwrap(),
                    provider: provider_id(),
                    model: model_id(),
                    api: ApiProtocol::Responses,
                    reasoning: Some(reasoning_level()),
                },
            ),
            event_json(
                11,
                "request/attempt",
                json!({
                    "request_id": REQUEST_ID,
                    "attempt": 1,
                    "max_attempts": 4,
                    "provider": "deepseek",
                    "model": "deepseek-v4",
                    "api": "responses",
                    "reasoning": "high",
                }),
            ),
        ),
        (
            "request/retry",
            event_record(
                12,
                SessionEvent::RequestRetry {
                    request_id: request_id(),
                    attempt: NonZeroU32::new(2).unwrap(),
                    max_attempts: NonZeroU32::new(4).unwrap(),
                    delay: Duration::from_millis(2000),
                    error: error_summary(),
                },
            ),
            event_json(
                12,
                "request/retry",
                json!({
                    "request_id": REQUEST_ID,
                    "attempt": 2,
                    "max_attempts": 4,
                    "delay_ms": 2000,
                    "error": error_summary_json(),
                }),
            ),
        ),
        (
            "request/failed",
            event_record(
                13,
                SessionEvent::RequestFailed {
                    request_id: request_id(),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    attempts: NonZeroU32::new(4).unwrap(),
                    error: error_summary(),
                },
            ),
            event_json(
                13,
                "request/failed",
                json!({
                    "request_id": REQUEST_ID,
                    "turn_id": TURN_ID,
                    "step_id": STEP_ID,
                    "attempts": 4,
                    "error": error_summary_json(),
                }),
            ),
        ),
        (
            "usage",
            event_record(
                14,
                SessionEvent::Usage {
                    request_id: request_id(),
                    attempt: NonZeroU32::new(1).unwrap(),
                    input_tokens: 1000,
                    output_tokens: 200,
                    reasoning_tokens: Some(50),
                    cached_input_tokens: Some(100),
                },
            ),
            event_json(
                14,
                "usage",
                json!({
                    "request_id": REQUEST_ID,
                    "attempt": 1,
                    "input_tokens": 1000,
                    "output_tokens": 200,
                    "reasoning_tokens": 50,
                    "cached_input_tokens": 100,
                }),
            ),
        ),
        (
            "usage without optional token counts",
            event_record(
                15,
                SessionEvent::Usage {
                    request_id: request_id(),
                    attempt: NonZeroU32::new(1).unwrap(),
                    input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: None,
                    cached_input_tokens: None,
                },
            ),
            event_json(
                15,
                "usage",
                json!({
                    "request_id": REQUEST_ID,
                    "attempt": 1,
                    "input_tokens": 0,
                    "output_tokens": 0,
                }),
            ),
        ),
        (
            "response/chain",
            event_record(
                16,
                SessionEvent::ResponseChain {
                    chain_id: chain_id(),
                    response_id: response_id(),
                    provider: provider_id(),
                    model: model_id(),
                    api: ApiProtocol::Responses,
                    request_id: request_id(),
                },
            ),
            event_json(
                16,
                "response/chain",
                json!({
                    "chain_id": CHAIN_ID,
                    "response_id": "resp_1",
                    "provider": "deepseek",
                    "model": "deepseek-v4",
                    "api": "responses",
                    "request_id": REQUEST_ID,
                }),
            ),
        ),
        (
            "response/chain-reset",
            event_record(
                17,
                SessionEvent::ResponseChainReset {
                    reason: ChainResetReason::Compaction,
                    previous_response_id: Some(response_id()),
                },
            ),
            event_json(
                17,
                "response/chain-reset",
                json!({
                    "reason": "compaction",
                    "previous_response_id": "resp_1",
                }),
            ),
        ),
        (
            "response/chain-reset without previous id",
            event_record(
                18,
                SessionEvent::ResponseChainReset {
                    reason: ChainResetReason::ExpiryRecovery,
                    previous_response_id: None,
                },
            ),
            event_json(
                18,
                "response/chain-reset",
                json!({"reason": "expiry_recovery"}),
            ),
        ),
    ];
    for (name, record, expected) in cases {
        assert_roundtrip(name, &record, &expected);
    }
}

#[test]
fn tool_program_and_approval_events_golden_json() {
    let mut tool_counts = BTreeMap::new();
    tool_counts.insert(tool_name(), 2);
    let mut program_map = BTreeMap::new();
    program_map.insert("a".to_owned(), ProgramValue::Int(1));
    program_map.insert(
        "b".to_owned(),
        ProgramValue::List(vec![
            ProgramValue::Bool(true),
            ProgramValue::Str("x".to_owned()),
        ]),
    );
    let cases = [
        (
            "tool/call run_code",
            event_record(
                19,
                SessionEvent::ToolCall {
                    call_id: call_id("call_1"),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::RunCode(RunCodeArgs {
                        code: "print(1)".to_owned(),
                        timeout: Some(Duration::from_millis(5000)),
                    }),
                },
            ),
            event_json(
                19,
                "tool/call",
                json!({
                    "call_id": "call_1",
                    "turn_id": TURN_ID,
                    "step_id": STEP_ID,
                    "payload": {
                        "run_code": {"code": "print(1)", "timeout_ms": 5000},
                    },
                }),
            ),
        ),
        (
            "tool/call run_code without timeout",
            event_record(
                20,
                SessionEvent::ToolCall {
                    call_id: call_id("call_1"),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::RunCode(RunCodeArgs {
                        code: "print(1)".to_owned(),
                        timeout: None,
                    }),
                },
            ),
            event_json(
                20,
                "tool/call",
                json!({
                    "call_id": "call_1",
                    "turn_id": TURN_ID,
                    "step_id": STEP_ID,
                    "payload": {"run_code": {"code": "print(1)"}},
                }),
            ),
        ),
        (
            "tool/call host tool",
            event_record(
                21,
                SessionEvent::ToolCall {
                    call_id: call_id("call_2"),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::HostTool {
                        parent_call_id: call_id("call_1"),
                        call: host_tool_call(),
                    },
                },
            ),
            event_json(
                21,
                "tool/call",
                json!({
                    "call_id": "call_2",
                    "turn_id": TURN_ID,
                    "step_id": STEP_ID,
                    "payload": {
                        "host_tool": {
                            "parent_call_id": "call_1",
                            "call": host_tool_call_json(),
                        },
                    },
                }),
            ),
        ),
        (
            "tool/result run_code ok",
            event_record(
                22,
                SessionEvent::ToolResult {
                    call_id: call_id("call_1"),
                    outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                        text: "1".to_owned(),
                    }),
                    duration: Duration::from_millis(12),
                },
            ),
            event_json(
                22,
                "tool/result",
                json!({
                    "call_id": "call_1",
                    "outcome": {"ok": {"run_code": {"text": "1"}}},
                    "duration_ms": 12,
                }),
            ),
        ),
        (
            "tool/result host tool ok",
            event_record(
                23,
                SessionEvent::ToolResult {
                    call_id: call_id("call_2"),
                    outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(host_tool_output())),
                    duration: Duration::from_millis(3),
                },
            ),
            event_json(
                23,
                "tool/result",
                json!({
                    "call_id": "call_2",
                    "outcome": {"ok": {"host_tool": host_tool_output_json()}},
                    "duration_ms": 3,
                }),
            ),
        ),
        (
            "tool/result cancelled",
            event_record(
                24,
                SessionEvent::ToolResult {
                    call_id: call_id("call_3"),
                    outcome: ToolOutcome::Err(ToolError::Cancelled),
                    duration: Duration::from_millis(0),
                },
            ),
            event_json(
                24,
                "tool/result",
                json!({
                    "call_id": "call_3",
                    "outcome": {"err": {"code": "CANCELLED", "message": "cancelled"}},
                    "duration_ms": 0,
                }),
            ),
        ),
        (
            "tool/result validation error",
            event_record(
                25,
                SessionEvent::ToolResult {
                    call_id: call_id("call_4"),
                    outcome: ToolOutcome::Err(ToolError::Validation {
                        message: "bad input".to_owned(),
                    }),
                    duration: Duration::from_millis(1),
                },
            ),
            event_json(
                25,
                "tool/result",
                json!({
                    "call_id": "call_4",
                    "outcome": {"err": {"code": "VALIDATION", "message": "bad input"}},
                    "duration_ms": 1,
                }),
            ),
        ),
        (
            "program/start",
            event_record(
                26,
                SessionEvent::ProgramStart {
                    call_id: call_id("call_1"),
                    code: "print(1)".to_owned(),
                    timeout: Duration::from_millis(300_000),
                },
            ),
            event_json(
                26,
                "program/start",
                json!({
                    "call_id": "call_1",
                    "code": "print(1)",
                    "timeout_ms": 300_000,
                }),
            ),
        ),
        (
            "program/output stdout",
            event_record(
                27,
                SessionEvent::ProgramOutput {
                    call_id: call_id("call_1"),
                    stream: OutputStream::Stdout,
                    text: "1\n".to_owned(),
                },
            ),
            event_json(
                27,
                "program/output",
                json!({"call_id": "call_1", "stream": "stdout", "text": "1\n"}),
            ),
        ),
        (
            "program/output stderr",
            event_record(
                28,
                SessionEvent::ProgramOutput {
                    call_id: call_id("call_1"),
                    stream: OutputStream::Stderr,
                    text: "warn\n".to_owned(),
                },
            ),
            event_json(
                28,
                "program/output",
                json!({"call_id": "call_1", "stream": "stderr", "text": "warn\n"}),
            ),
        ),
        (
            "program/end ok int",
            event_record(
                29,
                SessionEvent::ProgramEnd {
                    call_id: call_id("call_1"),
                    outcome: ProgramOutcome::Ok {
                        value: Some(ProgramValue::Int(7)),
                    },
                    duration: Duration::from_millis(15),
                },
            ),
            event_json(
                29,
                "program/end",
                json!({
                    "call_id": "call_1",
                    "outcome": {"kind": "ok", "value": 7},
                    "duration_ms": 15,
                }),
            ),
        ),
        (
            "program/end ok none",
            event_record(
                30,
                SessionEvent::ProgramEnd {
                    call_id: call_id("call_1"),
                    outcome: ProgramOutcome::Ok { value: None },
                    duration: Duration::from_millis(2),
                },
            ),
            event_json(
                30,
                "program/end",
                json!({
                    "call_id": "call_1",
                    "outcome": {"kind": "ok", "value": null},
                    "duration_ms": 2,
                }),
            ),
        ),
        (
            "program/end ok map",
            event_record(
                31,
                SessionEvent::ProgramEnd {
                    call_id: call_id("call_1"),
                    outcome: ProgramOutcome::Ok {
                        value: Some(ProgramValue::Map(program_map)),
                    },
                    duration: Duration::from_millis(4),
                },
            ),
            event_json(
                31,
                "program/end",
                json!({
                    "call_id": "call_1",
                    "outcome": {"kind": "ok", "value": {"a": 1, "b": [true, "x"]}},
                    "duration_ms": 4,
                }),
            ),
        ),
        (
            "program/end error",
            event_record(
                32,
                SessionEvent::ProgramEnd {
                    call_id: call_id("call_1"),
                    outcome: ProgramOutcome::Error {
                        message: "boom".to_owned(),
                    },
                    duration: Duration::from_millis(5),
                },
            ),
            event_json(
                32,
                "program/end",
                json!({
                    "call_id": "call_1",
                    "outcome": {"kind": "error", "message": "boom"},
                    "duration_ms": 5,
                }),
            ),
        ),
        (
            "program/end timeout",
            event_record(
                33,
                SessionEvent::ProgramEnd {
                    call_id: call_id("call_1"),
                    outcome: ProgramOutcome::Timeout,
                    duration: Duration::from_millis(300_000),
                },
            ),
            event_json(
                33,
                "program/end",
                json!({
                    "call_id": "call_1",
                    "outcome": {"kind": "timeout"},
                    "duration_ms": 300_000,
                }),
            ),
        ),
        (
            "program/end abort",
            event_record(
                34,
                SessionEvent::ProgramEnd {
                    call_id: call_id("call_1"),
                    outcome: ProgramOutcome::Abort,
                    duration: Duration::from_millis(6),
                },
            ),
            event_json(
                34,
                "program/end",
                json!({
                    "call_id": "call_1",
                    "outcome": {"kind": "abort"},
                    "duration_ms": 6,
                }),
            ),
        ),
        (
            "program/end output_limit",
            event_record(
                35,
                SessionEvent::ProgramEnd {
                    call_id: call_id("call_1"),
                    outcome: ProgramOutcome::OutputLimit,
                    duration: Duration::from_millis(7),
                },
            ),
            event_json(
                35,
                "program/end",
                json!({
                    "call_id": "call_1",
                    "outcome": {"kind": "output_limit"},
                    "duration_ms": 7,
                }),
            ),
        ),
        (
            "program/end worker_exit with code",
            event_record(
                36,
                SessionEvent::ProgramEnd {
                    call_id: call_id("call_1"),
                    outcome: ProgramOutcome::WorkerExit { exit_code: Some(1) },
                    duration: Duration::from_millis(8),
                },
            ),
            event_json(
                36,
                "program/end",
                json!({
                    "call_id": "call_1",
                    "outcome": {"kind": "worker_exit", "exit_code": 1},
                    "duration_ms": 8,
                }),
            ),
        ),
        (
            "program/end worker_exit without code",
            event_record(
                37,
                SessionEvent::ProgramEnd {
                    call_id: call_id("call_1"),
                    outcome: ProgramOutcome::WorkerExit { exit_code: None },
                    duration: Duration::from_millis(9),
                },
            ),
            event_json(
                37,
                "program/end",
                json!({
                    "call_id": "call_1",
                    "outcome": {"kind": "worker_exit"},
                    "duration_ms": 9,
                }),
            ),
        ),
        (
            "runtime/reset",
            event_record(
                38,
                SessionEvent::RuntimeReset {
                    reason: ResetReason::AppRestart,
                },
            ),
            event_json(38, "runtime/reset", json!({"reason": "app_restart"})),
        ),
        (
            "block/completed",
            event_record(
                39,
                SessionEvent::BlockCompleted {
                    block_id: BlockId::new(2),
                    first_seq: Seq(4),
                    last_seq: Seq(9),
                    chars: 512,
                    tool_results: 2,
                    tools: tool_counts,
                    preview: "read src/lib.rs".to_owned(),
                },
            ),
            event_json(
                39,
                "block/completed",
                json!({
                    "block_id": "block 2",
                    "first_seq": 4,
                    "last_seq": 9,
                    "chars": 512,
                    "tool_results": 2,
                    "tools": {"fs.read": 2},
                    "preview": "read src/lib.rs",
                }),
            ),
        ),
        (
            "approval/requested",
            event_record(
                40,
                SessionEvent::ApprovalRequested {
                    approval_id: approval_id(),
                    call_id: call_id("call_2"),
                    call: host_tool_call(),
                    grant_key: SessionGrantKey::OutsideWorkspaceRead {
                        tool: tool_name(),
                        canonical_path: PathBuf::from("/tmp/outside.txt"),
                    },
                    reason: Some("run tests".to_owned()),
                },
            ),
            event_json(
                40,
                "approval/requested",
                json!({
                    "approval_id": APPROVAL_ID,
                    "call_id": "call_2",
                    "call": host_tool_call_json(),
                    "grant_key": {
                        "kind": "outside_workspace_read",
                        "tool": "fs.read",
                        "canonical_path": "/tmp/outside.txt",
                    },
                    "reason": "run tests",
                }),
            ),
        ),
        (
            "approval/requested without reason",
            event_record(
                41,
                SessionEvent::ApprovalRequested {
                    approval_id: approval_id(),
                    call_id: call_id("call_2"),
                    call: host_tool_call(),
                    grant_key: SessionGrantKey::ShellExec {
                        command: "cargo test".to_owned(),
                        resolved_cwd: PathBuf::from("/home/user/project"),
                    },
                    reason: None,
                },
            ),
            event_json(
                41,
                "approval/requested",
                json!({
                    "approval_id": APPROVAL_ID,
                    "call_id": "call_2",
                    "call": host_tool_call_json(),
                    "grant_key": {
                        "kind": "shell_exec",
                        "command": "cargo test",
                        "resolved_cwd": "/home/user/project",
                    },
                }),
            ),
        ),
        (
            "approval/decided",
            event_record(
                42,
                SessionEvent::ApprovalDecided {
                    approval_id: approval_id(),
                    decision: ApprovalDecision::Session,
                    decided_by: ApprovalActor::User,
                },
            ),
            event_json(
                42,
                "approval/decided",
                json!({
                    "approval_id": APPROVAL_ID,
                    "decision": "session",
                    "decided_by": "user",
                }),
            ),
        ),
    ];
    for (name, record, expected) in cases {
        assert_roundtrip(name, &record, &expected);
    }
}

#[test]
fn compaction_events_golden_json() {
    let cases = [
        (
            "compaction/reminder",
            event_record(
                43,
                SessionEvent::CompactionReminder {
                    tier: ReminderTier::Hard,
                    message: "Compact now".to_owned(),
                    input_tokens: 500_000,
                    effective_input_tokens: 869_952,
                    images: ImageAggregate {
                        count: 1,
                        bytes: 4321,
                    },
                    compactable: CompactableAggregate {
                        span: Some(block_range(0, 2)),
                        count: 3,
                        chars: 1234,
                        tool_results: 4,
                    },
                    summaries: SummaryAggregate { count: 0, chars: 0 },
                    memory: None,
                },
            ),
            event_json(
                43,
                "compaction/reminder",
                json!({
                    "tier": "hard",
                    "message": "Compact now",
                    "input_tokens": 500_000,
                    "effective_input_tokens": 869_952,
                    "images": {"count": 1, "bytes": 4321},
                    "compactable": {
                        "span": {"from": "block 0", "to": "block 2"},
                        "count": 3,
                        "chars": 1234,
                        "tool_results": 4,
                    },
                    "summaries": {"count": 0, "chars": 0},
                }),
            ),
        ),
        (
            "compaction/start",
            event_record(
                44,
                SessionEvent::CompactionStart {
                    compaction_id: compaction_id(),
                    trigger: CompactionTrigger::ModelBlocks,
                },
            ),
            event_json(
                44,
                "compaction/start",
                json!({
                    "compaction_id": COMPACTION_ID,
                    "trigger": "model_blocks",
                }),
            ),
        ),
        (
            "compaction/prune tool results dropped",
            event_record(
                45,
                SessionEvent::CompactionPrune {
                    compaction_id: compaction_id(),
                    target_seq: Seq(5),
                    action: PruneAction::ToolResultsDropped {
                        block_id: BlockId::new(1),
                        replacement_text: "[block 1 · tool result dropped]".to_owned(),
                    },
                },
            ),
            event_json(
                45,
                "compaction/prune",
                json!({
                    "compaction_id": COMPACTION_ID,
                    "target_seq": 5,
                    "action": {
                        "kind": "tool_results_dropped",
                        "block_id": "block 1",
                        "replacement_text": "[block 1 · tool result dropped]",
                    },
                }),
            ),
        ),
        (
            "compaction/prune images dropped",
            event_record(
                46,
                SessionEvent::CompactionPrune {
                    compaction_id: compaction_id(),
                    target_seq: Seq(2),
                    action: PruneAction::ImagesDropped {
                        replacement: vec![UserContentPart::Text {
                            text: "[image omitted]".to_owned(),
                        }],
                    },
                },
            ),
            event_json(
                46,
                "compaction/prune",
                json!({
                    "compaction_id": COMPACTION_ID,
                    "target_seq": 2,
                    "action": {
                        "kind": "images_dropped",
                        "replacement": [{"type": "text", "text": "[image omitted]"}],
                    },
                }),
            ),
        ),
        (
            "compaction/summary",
            event_record(
                47,
                SessionEvent::CompactionSummary {
                    compaction_id: compaction_id(),
                    block_range: block_range(0, 3),
                    anchor_seq: Seq(0),
                    shadowed_seqs: vec![Seq(0), Seq(1), Seq(2)],
                    text: "summary".to_owned(),
                    chars: 7,
                    chars_freed: Some(100),
                    model: Some(model_id()),
                },
            ),
            event_json(
                47,
                "compaction/summary",
                json!({
                    "compaction_id": COMPACTION_ID,
                    "block_range": {"from": "block 0", "to": "block 3"},
                    "anchor_seq": 0,
                    "shadowed_seqs": [0, 1, 2],
                    "text": "summary",
                    "chars": 7,
                    "chars_freed": 100,
                    "model": "deepseek-v4",
                }),
            ),
        ),
        (
            "compaction/summary minimal",
            event_record(
                48,
                SessionEvent::CompactionSummary {
                    compaction_id: compaction_id(),
                    block_range: block_range(2, 2),
                    anchor_seq: Seq(8),
                    shadowed_seqs: Vec::new(),
                    text: "short".to_owned(),
                    chars: 5,
                    chars_freed: None,
                    model: None,
                },
            ),
            event_json(
                48,
                "compaction/summary",
                json!({
                    "compaction_id": COMPACTION_ID,
                    "block_range": {"from": "block 2", "to": "block 2"},
                    "anchor_seq": 8,
                    "shadowed_seqs": [],
                    "text": "short",
                    "chars": 5,
                }),
            ),
        ),
        (
            "compaction/violation",
            event_record(
                49,
                SessionEvent::CompactionViolation {
                    step_id: step_id(),
                    reason: ViolationReason::NoCompaction,
                },
            ),
            event_json(
                49,
                "compaction/violation",
                json!({"step_id": STEP_ID, "reason": "no_compaction"}),
            ),
        ),
        (
            "compaction/end ok",
            event_record(
                50,
                SessionEvent::CompactionEnd {
                    compaction_id: compaction_id(),
                    status: CompactionStatus::Ok,
                },
            ),
            event_json(
                50,
                "compaction/end",
                json!({"compaction_id": COMPACTION_ID, "status": "ok"}),
            ),
        ),
        (
            "compaction/end failed",
            event_record(
                51,
                SessionEvent::CompactionEnd {
                    compaction_id: compaction_id(),
                    status: CompactionStatus::Failed {
                        error: "boom".to_owned(),
                    },
                },
            ),
            event_json(
                51,
                "compaction/end",
                json!({
                    "compaction_id": COMPACTION_ID,
                    "status": "failed",
                    "error": "boom",
                }),
            ),
        ),
        (
            "compaction/end cancelled",
            event_record(
                52,
                SessionEvent::CompactionEnd {
                    compaction_id: compaction_id(),
                    status: CompactionStatus::Cancelled,
                },
            ),
            event_json(
                52,
                "compaction/end",
                json!({"compaction_id": COMPACTION_ID, "status": "cancelled"}),
            ),
        ),
        (
            "compaction/summarizer",
            event_record(
                53,
                SessionEvent::CompactionSummarizer {
                    compaction_id: compaction_id(),
                    block_range: block_range(0, 3),
                    usage: Some(UsageStats {
                        input_tokens: 1000,
                        output_tokens: 50,
                        reasoning_tokens: Some(5),
                        cached_input_tokens: Some(200),
                    }),
                    duration: Duration::from_millis(1234),
                },
            ),
            event_json(
                53,
                "compaction/summarizer",
                json!({
                    "compaction_id": COMPACTION_ID,
                    "block_range": {"from": "block 0", "to": "block 3"},
                    "usage": {
                        "input_tokens": 1000,
                        "output_tokens": 50,
                        "reasoning_tokens": 5,
                        "cached_input_tokens": 200,
                    },
                    "duration_ms": 1234,
                }),
            ),
        ),
        (
            "compaction/summarizer without usage",
            event_record(
                54,
                SessionEvent::CompactionSummarizer {
                    compaction_id: compaction_id(),
                    block_range: block_range(2, 2),
                    usage: None,
                    duration: Duration::ZERO,
                },
            ),
            event_json(
                54,
                "compaction/summarizer",
                json!({
                    "compaction_id": COMPACTION_ID,
                    "block_range": {"from": "block 2", "to": "block 2"},
                    "duration_ms": 0,
                }),
            ),
        ),
    ];
    for (name, record, expected) in cases {
        assert_roundtrip(name, &record, &expected);
    }
}

#[test]
fn session_renamed_event_golden_json_roundtrips() {
    let record = event_record(
        55,
        SessionEvent::SessionRenamed {
            title: "Release checklist".to_owned(),
        },
    );
    let expected = event_json(55, "session/renamed", json!({"title": "Release checklist"}));
    assert_roundtrip("session/renamed", &record, &expected);
}

#[test]
fn diagnostic_and_unknown_events_golden_json() {
    let error_event = event_record(
        53,
        SessionEvent::Diagnostic(SessionDiagnostic::Error(DiagnosticError::Store {
            message: "disk full".to_owned(),
        })),
    );
    let expected_error = event_json(
        53,
        "diagnostic/error",
        json!({"kind": "store", "message": "disk full"}),
    );
    assert_roundtrip("diagnostic/error", &error_event, &expected_error);
    let LogRecord::Event(error_envelope) = &error_event else {
        panic!("diagnostic event must use the event variant");
    };
    assert_eq!(
        error_envelope.event.event_type(),
        "diagnostic/error",
        "diagnostic error event type"
    );

    let warning_event = event_record(
        54,
        SessionEvent::Diagnostic(SessionDiagnostic::Warning(
            DiagnosticWarning::ContextWindowBelowBaseline {
                context_window: 500_000,
                baseline: 1_000_000,
            },
        )),
    );
    let expected_warning = event_json(
        54,
        "diagnostic/warning",
        json!({
            "kind": "context_window_below_baseline",
            "context_window": 500_000,
            "baseline": 1_000_000,
        }),
    );
    assert_roundtrip("diagnostic/warning", &warning_event, &expected_warning);
    let LogRecord::Event(warning_envelope) = &warning_event else {
        panic!("diagnostic event must use the event variant");
    };
    assert_eq!(
        warning_envelope.event.event_type(),
        "diagnostic/warning",
        "diagnostic warning event type"
    );

    let data = json!({"x": 1, "nested": {"list": [true, null]}});
    let unknown_event = event_record(
        55,
        SessionEvent::Unknown {
            event_type: "future/event".to_owned(),
            data: data.clone(),
        },
    );
    let expected_unknown = event_json(55, "future/event", data.clone());
    assert_roundtrip("unknown event type", &unknown_event, &expected_unknown);
    let LogRecord::Event(unknown_envelope) = &unknown_event else {
        panic!("unknown event must use the event variant");
    };
    assert_eq!(
        unknown_envelope.event.event_type(),
        "future/event",
        "unknown event type string is preserved"
    );
    match &unknown_envelope.event {
        SessionEvent::Unknown {
            event_type,
            data: preserved,
        } => {
            assert_eq!(event_type, "future/event", "unknown type stored on variant");
            assert_eq!(preserved, &data, "unknown data payload is preserved");
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}

#[test]
fn unknown_extra_fields_are_preserved() {
    let raw_event = json!({
        "kind": "event",
        "seq": 7,
        "ts": TS,
        "type": "turn/start",
        "data": {"turn_id": TURN_ID, "future_data_field": {"nested": [1, 2, 3]}},
        "future_envelope_field": "keep me",
    });
    let record: LogRecord = serde_json::from_value(raw_event.clone()).unwrap();
    let LogRecord::Event(envelope) = &record else {
        panic!("record must deserialize to an event");
    };
    assert_eq!(
        envelope.unknown_fields().get("future_envelope_field"),
        Some(&json!("keep me")),
        "unknown envelope field is retained"
    );
    assert_eq!(
        envelope.unknown_data_fields().get("future_data_field"),
        Some(&json!({"nested": [1, 2, 3]})),
        "unknown data field is retained"
    );
    assert_eq!(
        serde_json::to_value(&record).unwrap(),
        raw_event,
        "unknown event fields round-trip"
    );

    let raw_header = json!({
        "kind": "header",
        "format": 1,
        "session_id": SESSION_ID,
        "created_at": TS,
        "workspace": "/home/user/project",
        "app_version": "0.0.0",
        "future_header_field": 42,
    });
    let record: LogRecord = serde_json::from_value(raw_header.clone()).unwrap();
    let LogRecord::Header(header) = &record else {
        panic!("record must deserialize to a header");
    };
    assert_eq!(
        header.unknown_fields().get("future_header_field"),
        Some(&json!(42)),
        "unknown header field is retained"
    );
    assert_eq!(
        serde_json::to_value(&record).unwrap(),
        raw_header,
        "unknown header field round-trips"
    );

    let raw_null = json!({
        "kind": "event",
        "seq": 8,
        "ts": TS,
        "type": "assistant/message",
        "data": {
            "turn_id": TURN_ID,
            "step_id": STEP_ID,
            "content": [],
            "provider_items": [],
            "finish_reason": null,
        },
    });
    let record: LogRecord = serde_json::from_value(raw_null.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(&record).unwrap(),
        raw_null,
        "explicit null optional field round-trips"
    );
}

#[test]
fn swarm_post_reply_to_round_trips_and_omits_none() {
    use crate::ids::SwarmPostId;
    use crate::subagent::{SwarmAuthor, SwarmMention};

    let session_id = SESSION_ID.parse().unwrap();
    let post_id = SwarmPostId::from_u128(10);
    let root_post_id = SwarmPostId::from_u128(1);
    let ts = jiff::Timestamp::from_second(1_700_000_000).unwrap();
    let reply_event = SessionEvent::SwarmPost {
        post_id,
        author_session_id: session_id,
        author: SwarmAuthor::Agent {
            name: crate::subagent::SubagentName::try_new("impl-1").unwrap(),
        },
        body: "@lead fixed".to_owned(),
        mentions: vec![SwarmMention::Lead],
        reply_to: Some(root_post_id),
    };
    let record = LogRecord::Event(EventEnvelope::new(Seq(9), ts, reply_event.clone()));
    let encoded = serde_json::to_value(&record).unwrap();
    assert_eq!(encoded["data"]["reply_to"], serde_json::json!(root_post_id));
    let LogRecord::Event(decoded) = serde_json::from_value(encoded).unwrap() else {
        panic!("event record expected");
    };
    assert_eq!(decoded.event, reply_event);

    let root_post = SessionEvent::SwarmPost {
        post_id: root_post_id,
        author_session_id: session_id,
        author: SwarmAuthor::Lead,
        body: "hello".to_owned(),
        mentions: Vec::new(),
        reply_to: None,
    };
    let root_record = LogRecord::Event(EventEnvelope::new(Seq(10), ts, root_post.clone()));
    let encoded_root = serde_json::to_value(&root_record).unwrap();
    assert!(encoded_root["data"].get("reply_to").is_none());
    let LogRecord::Event(decoded_root) = serde_json::from_value(encoded_root).unwrap() else {
        panic!("event record expected");
    };
    assert_eq!(decoded_root.event, root_post);
}

fn assert_rejected(name: &str, value: Value) {
    assert!(
        serde_json::from_value::<LogRecord>(value).is_err(),
        "{name} must be rejected"
    );
}

#[test]
fn strict_deserialization_rejects_incomplete_or_invalid_records() {
    assert_rejected(
        "compaction/summary without block_range",
        event_json(
            0,
            "compaction/summary",
            json!({
                "compaction_id": COMPACTION_ID,
                "anchor_seq": 0,
                "shadowed_seqs": [],
                "text": "summary",
                "chars": 7,
            }),
        ),
    );
    assert_rejected(
        "compaction/summary with null block_range",
        event_json(
            0,
            "compaction/summary",
            json!({
                "compaction_id": COMPACTION_ID,
                "block_range": null,
                "anchor_seq": 0,
                "shadowed_seqs": [],
                "text": "summary",
                "chars": 7,
            }),
        ),
    );
    assert_rejected(
        "compaction/summary with reversed block_range",
        event_json(
            0,
            "compaction/summary",
            json!({
                "compaction_id": COMPACTION_ID,
                "block_range": {"from": "block 3", "to": "block 0"},
                "anchor_seq": 0,
                "shadowed_seqs": [],
                "text": "summary",
                "chars": 7,
            }),
        ),
    );
    assert_rejected(
        "compaction/summary without compaction_id",
        event_json(
            0,
            "compaction/summary",
            json!({
                "block_range": {"from": "block 0", "to": "block 1"},
                "anchor_seq": 0,
                "shadowed_seqs": [],
                "text": "summary",
                "chars": 7,
            }),
        ),
    );
    assert_rejected(
        "envelope without seq",
        json!({"kind": "event", "ts": TS, "type": "turn/start", "data": {"turn_id": TURN_ID}}),
    );
    assert_rejected(
        "envelope without ts",
        json!({"kind": "event", "seq": 0, "type": "turn/start", "data": {"turn_id": TURN_ID}}),
    );
    assert_rejected(
        "envelope without type",
        json!({"kind": "event", "seq": 0, "ts": TS, "data": {"turn_id": TURN_ID}}),
    );
    assert_rejected(
        "envelope without data",
        json!({"kind": "event", "seq": 0, "ts": TS, "type": "turn/start"}),
    );
    assert_rejected(
        "negative seq",
        json!({"kind": "event", "seq": -1, "ts": TS, "type": "turn/start", "data": {"turn_id": TURN_ID}}),
    );
    assert_rejected(
        "string seq",
        json!({"kind": "event", "seq": "0", "ts": TS, "type": "turn/start", "data": {"turn_id": TURN_ID}}),
    );
    assert_rejected(
        "fractional seq",
        json!({"kind": "event", "seq": 1.5, "ts": TS, "type": "turn/start", "data": {"turn_id": TURN_ID}}),
    );
    assert_rejected(
        "invalid timestamp",
        json!({"kind": "event", "seq": 0, "ts": "not-a-timestamp", "type": "turn/start", "data": {"turn_id": TURN_ID}}),
    );
    assert_rejected(
        "header format zero",
        json!({
            "kind": "header",
            "format": 0,
            "session_id": SESSION_ID,
            "created_at": TS,
            "workspace": "/home/user/project",
            "app_version": "0.0.0",
        }),
    );
    assert_rejected(
        "header without app_version",
        json!({
            "kind": "header",
            "format": 1,
            "session_id": SESSION_ID,
            "created_at": TS,
            "workspace": "/home/user/project",
        }),
    );
    assert_rejected(
        "unknown record kind",
        json!({"kind": "mystery", "seq": 0, "ts": TS, "type": "turn/start", "data": {}}),
    );
    assert_rejected(
        "unknown turn end reason",
        event_json(
            0,
            "turn/end",
            json!({"turn_id": TURN_ID, "reason": "bogus"}),
        ),
    );
    assert_rejected(
        "unknown reset reason",
        event_json(0, "runtime/reset", json!({"reason": "bogus"})),
    );
    assert_rejected(
        "negative usage token count",
        event_json(
            0,
            "usage",
            json!({
                "request_id": REQUEST_ID,
                "attempt": 1,
                "input_tokens": -1,
                "output_tokens": 0,
            }),
        ),
    );
    assert_rejected(
        "string usage token count",
        event_json(
            0,
            "usage",
            json!({
                "request_id": REQUEST_ID,
                "attempt": 1,
                "input_tokens": "1000",
                "output_tokens": 0,
            }),
        ),
    );
    assert_rejected(
        "failed compaction status without error",
        event_json(
            0,
            "compaction/end",
            json!({"compaction_id": COMPACTION_ID, "status": "failed"}),
        ),
    );
    assert_rejected(
        "unknown compaction status",
        event_json(
            0,
            "compaction/end",
            json!({"compaction_id": COMPACTION_ID, "status": "bogus"}),
        ),
    );
    assert_rejected(
        "wrong turn_id type",
        event_json(0, "turn/start", json!({"turn_id": 42})),
    );
    assert_rejected(
        "missing turn/start data field",
        event_json(0, "turn/start", json!({})),
    );
    assert_rejected(
        "diagnostic/error without message",
        event_json(0, "diagnostic/error", json!({"kind": "store"})),
    );
    let duplicate = r#"{"kind":"event","seq":0,"seq":1,"ts":"2026-01-02T03:04:05.006Z","type":"turn/start","data":{"turn_id":"0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12"}}"#;
    assert!(
        serde_json::from_str::<LogRecord>(duplicate).is_err(),
        "duplicate seq must be rejected"
    );
}

#[test]
fn usage_preserves_exact_u64_tokens() {
    let record = event_record(
        5,
        SessionEvent::Usage {
            request_id: request_id(),
            attempt: NonZeroU32::new(1).unwrap(),
            input_tokens: u64::MAX,
            output_tokens: 0,
            reasoning_tokens: Some(u64::MAX),
            cached_input_tokens: Some(0),
        },
    );
    let expected = event_json(
        5,
        "usage",
        json!({
            "request_id": REQUEST_ID,
            "attempt": 1,
            "input_tokens": u64::MAX,
            "output_tokens": 0,
            "reasoning_tokens": u64::MAX,
            "cached_input_tokens": 0,
        }),
    );
    assert_roundtrip("usage exact u64", &record, &expected);
    let text = serde_json::to_string(&record).unwrap();
    assert!(
        text.contains("18446744073709551615"),
        "u64 token counts must serialize as exact integers"
    );
    let LogRecord::Event(envelope) = &record else {
        panic!("usage event must use the event variant");
    };
    let SessionEvent::Usage {
        input_tokens,
        reasoning_tokens,
        ..
    } = &envelope.event
    else {
        panic!("expected usage event");
    };
    assert_eq!(*input_tokens, u64::MAX, "input token count is exact");
    assert_eq!(
        *reasoning_tokens,
        Some(u64::MAX),
        "reasoning token count is exact"
    );
}

#[test]
fn seq_is_zero_based_and_typed() {
    let record = event_record(0, SessionEvent::TurnStart { turn_id: turn_id() });
    let serialized = serde_json::to_value(&record).unwrap();
    assert_eq!(serialized["seq"], json!(0), "first event seq is zero");
    let max_record = event_record(u64::MAX, SessionEvent::TurnStart { turn_id: turn_id() });
    assert_eq!(
        serde_json::to_value(&max_record).unwrap()["seq"],
        json!(u64::MAX),
        "seq preserves the full u64 range"
    );
    assert!(
        serde_json::from_value::<LogRecord>(event_json(
            0,
            "turn/start",
            json!({"turn_id": TURN_ID}),
        ))
        .is_ok(),
        "zero-based seq is accepted"
    );
}

#[test]
fn event_enum_wire_names() {
    let turn_end = [
        (TurnEndReason::Complete, "complete"),
        (TurnEndReason::Cancelled, "cancelled"),
        (TurnEndReason::Limit, "limit"),
        (TurnEndReason::Error, "error"),
        (TurnEndReason::Interrupted, "interrupted"),
    ];
    for (value, expected) in turn_end {
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!(expected),
            "turn end reason {expected}"
        );
        assert_eq!(
            serde_json::from_value::<TurnEndReason>(json!(expected)).unwrap(),
            value,
            "turn end reason {expected}"
        );
    }
    let chain_reset = [
        (ChainResetReason::Compaction, "compaction"),
        (ChainResetReason::HistoryEdit, "history_edit"),
        (ChainResetReason::ModelChange, "model_change"),
        (ChainResetReason::ProviderChange, "provider_change"),
        (ChainResetReason::ProtocolChange, "protocol_change"),
        (
            ChainResetReason::ResponseStateChange,
            "response_state_change",
        ),
        (ChainResetReason::SystemPromptChange, "system_prompt_change"),
        (ChainResetReason::ToolsChange, "tools_change"),
        (ChainResetReason::ManualReset, "manual_reset"),
        (ChainResetReason::StateUnavailable, "state_unavailable"),
        (ChainResetReason::ExpiryRecovery, "expiry_recovery"),
        (
            ChainResetReason::StatefulUnsupported,
            "stateful_unsupported",
        ),
        (
            ChainResetReason::StatefulProbeIgnored,
            "stateful_probe_ignored",
        ),
    ];
    for (value, expected) in chain_reset {
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!(expected),
            "chain reset reason {expected}"
        );
        assert_eq!(
            serde_json::from_value::<ChainResetReason>(json!(expected)).unwrap(),
            value,
            "chain reset reason {expected}"
        );
    }
    let triggers = [
        (CompactionTrigger::ModelBlocks, "model_blocks"),
        (CompactionTrigger::Threshold, "threshold"),
        (CompactionTrigger::Overflow, "overflow"),
        (CompactionTrigger::ManualComplete, "manual_complete"),
    ];
    for (value, expected) in triggers {
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!(expected),
            "compaction trigger {expected}"
        );
    }
    let streams = [
        (OutputStream::Stdout, "stdout"),
        (OutputStream::Stderr, "stderr"),
    ];
    for (value, expected) in streams {
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!(expected),
            "output stream {expected}"
        );
    }
    let resets = [
        (ResetReason::Stop, "stop"),
        (ResetReason::Timeout, "timeout"),
        (ResetReason::OutputLimit, "output_limit"),
        (ResetReason::ToolCallLimit, "tool_call_limit"),
        (ResetReason::WorkerExit, "worker_exit"),
        (ResetReason::IdleEviction, "idle_eviction"),
        (ResetReason::ToolSetChange, "tool_set_change"),
        (ResetReason::AppRestart, "app_restart"),
    ];
    for (value, expected) in resets {
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!(expected),
            "reset reason {expected}"
        );
    }
    let tiers = [
        (ReminderTier::Soft, "soft"),
        (ReminderTier::Hard, "hard"),
        (ReminderTier::Enforced, "enforced"),
    ];
    for (value, expected) in tiers {
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!(expected),
            "reminder tier {expected}"
        );
    }
    let violations = [
        (ViolationReason::NoCompaction, "no_compaction"),
        (ViolationReason::InvalidCompaction, "invalid_compaction"),
    ];
    for (value, expected) in violations {
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!(expected),
            "violation reason {expected}"
        );
    }
    let actors = [
        (ApprovalActor::User, "user"),
        (ApprovalActor::Policy, "policy"),
        (ApprovalActor::Cancelled, "cancelled"),
    ];
    for (value, expected) in actors {
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!(expected),
            "approval actor {expected}"
        );
    }
    assert_eq!(
        serde_json::to_value(CompactionStatus::Ok).unwrap(),
        json!({"status": "ok"}),
        "compaction status ok"
    );
    assert_eq!(
        serde_json::to_value(CompactionStatus::Cancelled).unwrap(),
        json!({"status": "cancelled"}),
        "compaction status cancelled"
    );
    assert_eq!(
        serde_json::to_value(CompactionStatus::Failed {
            error: "boom".to_owned(),
        })
        .unwrap(),
        json!({"status": "failed", "error": "boom"}),
        "compaction status failed"
    );
}

#[test]
fn submillisecond_timestamps_normalize_to_exact_milliseconds() {
    let sub_ms: Timestamp = "2026-01-02T03:04:05.006789123Z".parse().unwrap();
    let normalized: Timestamp = "2026-01-02T03:04:05.006Z".parse().unwrap();
    assert_ne!(
        sub_ms, normalized,
        "fixture carries sub-millisecond precision"
    );

    let header = SessionHeader::new(
        session_id(),
        sub_ms,
        PathBuf::from("/home/user/project"),
        "0.0.0",
    );
    assert_eq!(
        header.created_at, normalized,
        "header construction floors to exact milliseconds"
    );
    let header_record = LogRecord::Header(header);
    let expected_header = json!({
        "kind": "header",
        "format": 1,
        "session_id": SESSION_ID,
        "created_at": "2026-01-02T03:04:05.006Z",
        "workspace": "/home/user/project",
        "app_version": "0.0.0",
    });
    assert_roundtrip("normalized header", &header_record, &expected_header);

    let envelope = EventEnvelope::new(
        Seq(0),
        sub_ms,
        SessionEvent::TurnStart { turn_id: turn_id() },
    );
    assert_eq!(
        envelope.ts, normalized,
        "envelope construction floors to exact milliseconds"
    );
    let event_record = LogRecord::Event(envelope);
    let expected_event = event_json(0, "turn/start", json!({"turn_id": TURN_ID}));
    assert_roundtrip("normalized event", &event_record, &expected_event);

    let raw_header = json!({
        "kind": "header",
        "format": 1,
        "session_id": SESSION_ID,
        "created_at": "2026-01-02T04:04:05.006789123+01:00",
        "workspace": "/home/user/project",
        "app_version": "0.0.0",
    });
    let parsed: LogRecord = serde_json::from_value(raw_header).unwrap();
    assert_eq!(
        serde_json::to_value(&parsed).unwrap(),
        expected_header,
        "deserialized header normalizes offset and sub-millisecond input"
    );

    let raw_event = json!({
        "kind": "event",
        "seq": 0,
        "ts": "2026-01-02T04:04:05.006789123+01:00",
        "type": "turn/start",
        "data": {"turn_id": TURN_ID},
    });
    let parsed: LogRecord = serde_json::from_value(raw_event).unwrap();
    assert_eq!(
        serde_json::to_value(&parsed).unwrap(),
        expected_event,
        "deserialized event normalizes offset and sub-millisecond input"
    );

    let mut header = SessionHeader::new(
        session_id(),
        fixed_timestamp(),
        PathBuf::from("/home/user/project"),
        "0.0.0",
    );
    header.created_at = sub_ms;
    assert_eq!(
        serde_json::to_value(LogRecord::Header(header)).unwrap()["created_at"],
        json!("2026-01-02T03:04:05.006Z"),
        "header serialization always emits normalized milliseconds"
    );
    let mut envelope = EventEnvelope::new(
        Seq(0),
        fixed_timestamp(),
        SessionEvent::TurnStart { turn_id: turn_id() },
    );
    envelope.ts = sub_ms;
    assert_eq!(
        serde_json::to_value(LogRecord::Event(envelope)).unwrap()["ts"],
        json!("2026-01-02T03:04:05.006Z"),
        "envelope serialization always emits normalized milliseconds"
    );

    let whole_second: Timestamp = "2026-01-02T03:04:05Z".parse().unwrap();
    let envelope = EventEnvelope::new(
        Seq(0),
        whole_second,
        SessionEvent::TurnStart { turn_id: turn_id() },
    );
    assert_eq!(
        serde_json::to_value(LogRecord::Event(envelope)).unwrap()["ts"],
        json!("2026-01-02T03:04:05.000Z"),
        "whole-second event timestamps keep exactly three fractional digits"
    );
}
