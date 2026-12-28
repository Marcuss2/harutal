//! Unit tests for `wire_mapper`.

use std::collections::HashMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

use harutal_core::content::{ImageMediaType, OpaqueProviderPayload, OriginIdentity};
use harutal_core::ids::{ApiProtocol, BaseUrl, BlockId, BlockRange, CallId, ModelId, ProviderId};
use serde_json::json;

use crate::test_support::{MockOpenAiServer, MockResponse};

use super::*;

#[derive(Default)]
struct FakeBlobs {
    blobs: HashMap<Sha256Digest, Vec<u8>>,
}

impl FakeBlobs {
    fn insert(&mut self, bytes: &[u8]) -> Sha256Digest {
        let digest = Sha256Digest::from_bytes(bytes);
        self.blobs.insert(digest, bytes.to_vec());
        digest
    }
}

impl BlobReader for FakeBlobs {
    fn read_blob(&self, digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
        self.blobs
            .get(digest)
            .cloned()
            .ok_or(ImageError::MissingBlob { digest: *digest })
    }
}

fn image_ref(
    blobs: &mut FakeBlobs,
    bytes: &[u8],
    media_type: ImageMediaType,
    name: &str,
) -> ImageRef {
    let sha256 = blobs.insert(bytes);
    ImageRef {
        sha256,
        media_type,
        bytes: NonZeroU64::new(u64::try_from(bytes.len()).unwrap()).unwrap(),
        width: NonZeroU32::new(640).unwrap(),
        height: NonZeroU32::new(480).unwrap(),
        name: Some(name.to_owned()),
    }
}

fn text_part(text: &str) -> UserContentPart {
    UserContentPart::Text {
        text: text.to_owned(),
    }
}

fn assistant_text_part(text: &str) -> AssistantPart {
    AssistantPart::Text {
        text: text.to_owned(),
    }
}

fn call_id(value: &str) -> CallId {
    CallId::try_new(value.to_owned()).unwrap()
}

fn run_code_args(code: &str) -> RunCodeArgs {
    RunCodeArgs {
        code: code.to_owned(),
        timeout: None,
    }
}

fn provider_item(origin: &OriginIdentity, payload: Value) -> ProviderItem {
    ProviderItem {
        origin: origin.clone(),
        payload: OpaqueProviderPayload::from(payload),
    }
}

fn block_range(from: u64, to: u64) -> BlockRange {
    BlockRange::new(BlockId::new(from), BlockId::new(to)).unwrap()
}

fn make_origin(api: ApiProtocol) -> OriginIdentity {
    OriginIdentity {
        provider: ProviderId::try_new("test-provider".to_owned()).unwrap(),
        base_url: BaseUrl::parse("http://127.0.0.1:9/v1").unwrap(),
        model: ModelId::try_new("test-model".to_owned()).unwrap(),
        api,
        prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
        sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
    }
}

#[test]
fn prepare_history_gates_images_and_resolves_blobs() {
    let mut blobs = FakeBlobs::default();
    let image = image_ref(&mut blobs, b"png-bytes", ImageMediaType::Png, "shot.png");
    let history = vec![HistoryItem::User {
        content: vec![UserContentPart::Image(image.clone())],
    }];

    let error = prepare_history(&history, false, &blobs).unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::CapabilityMismatch);
    assert!(
        error.message.contains("CAPABILITY_UNSUPPORTED"),
        "capability gate message must name CAPABILITY_UNSUPPORTED: {}",
        error.message
    );

    let prepared = prepare_history(&history, true, &blobs).unwrap();
    assert_eq!(
        prepared, history,
        "image-only user message must be preserved"
    );

    let missing = ImageRef {
        sha256: Sha256Digest::from_bytes(b"missing-bytes"),
        ..image
    };
    let history = vec![HistoryItem::User {
        content: vec![UserContentPart::Image(missing)],
    }];
    let error = prepare_history(&history, true, &blobs).unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
    assert!(
        error.message.contains("IMAGE_MISSING"),
        "missing blob error must carry the IMAGE_MISSING code: {}",
        error.message
    );
}

#[test]
fn prepare_history_wraps_host_tags_and_coalesces_in_order() {
    let mut blobs = FakeBlobs::default();
    let image = image_ref(&mut blobs, b"png-bytes", ImageMediaType::Png, "shot.png");
    let history = vec![
        HistoryItem::ProjectInstructions {
            text: "project rules".to_owned(),
        },
        HistoryItem::User {
            content: vec![text_part("u1")],
        },
        HistoryItem::User {
            content: vec![
                text_part("before"),
                UserContentPart::Image(image.clone()),
                text_part("after"),
            ],
        },
        HistoryItem::CompactedSummary {
            block_range: block_range(0, 2),
            text: "summary body".to_owned(),
            tag: "[summary block 0–2]".to_owned(),
        },
        HistoryItem::User {
            content: vec![text_part("u2")],
        },
    ];

    let prepared = prepare_history(&history, true, &blobs).unwrap();
    assert_eq!(
        prepared.len(),
        1,
        "all leading user-role items must coalesce"
    );
    let HistoryItem::User { content } = &prepared[0] else {
        panic!("expected coalesced user item");
    };
    let expected = vec![
        text_part("<project-instructions>\nproject rules\n</project-instructions>"),
        text_part("u1"),
        text_part("before"),
        UserContentPart::Image(image),
        text_part("after"),
        text_part("<compacted-summary>\nsummary body\n</compacted-summary>\n[summary block 0–2]"),
        text_part("u2"),
    ];
    assert_eq!(content, &expected);
}

#[test]
fn prepare_history_suffixes_runtime_notices_after_tool_footer() {
    let blobs = FakeBlobs::default();
    let history = vec![
        HistoryItem::Assistant {
            content: vec![assistant_text_part("step")],
            provider_items: Vec::new(),
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_1"),
                args: run_code_args("return 1"),
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_1"),
            content: "result body\n[block 0]".to_owned(),
            suffix_notices: vec!["projection notice".to_owned()],
        },
        HistoryItem::RuntimeNotice {
            text: "worker reset".to_owned(),
        },
        HistoryItem::RuntimeNotice {
            text: "tail reminder".to_owned(),
        },
    ];

    let prepared = prepare_history(&history, true, &blobs).unwrap();
    assert_eq!(
        prepared.len(),
        2,
        "runtime notices must not become standalone items"
    );
    let HistoryItem::ToolResult {
        content,
        suffix_notices,
        ..
    } = &prepared[1]
    else {
        panic!("expected tool result");
    };
    assert_eq!(
        content, "result body\n[block 0]",
        "content must not be rewritten"
    );
    assert_eq!(
        suffix_notices,
        &vec![
            wrap_runtime_notice("projection notice"),
            wrap_runtime_notice("worker reset"),
            wrap_runtime_notice("tail reminder"),
        ]
    );
    let text = tool_result_text(content, suffix_notices);
    let footer_at = text.find("[block 0]").unwrap();
    let runtime_at = text.find("<harutal-runtime>").unwrap();
    assert!(
        footer_at < runtime_at,
        "runtime suffix must follow the block footer"
    );
    assert_eq!(
        text,
        "result body\n[block 0]\n<harutal-runtime>\nprojection notice\n</harutal-runtime>\n<harutal-runtime>\nworker reset\n</harutal-runtime>\n<harutal-runtime>\ntail reminder\n</harutal-runtime>"
    );
}

#[test]
fn prepare_history_keeps_tool_call_adjacency_for_interleaved_notices_and_users() {
    let blobs = FakeBlobs::default();
    let history = vec![
        HistoryItem::Assistant {
            content: Vec::new(),
            provider_items: Vec::new(),
            tool_calls: vec![
                OuterRunCodeCall {
                    call_id: call_id("call_1"),
                    args: run_code_args("return 1"),
                },
                OuterRunCodeCall {
                    call_id: call_id("call_2"),
                    args: run_code_args("return 2"),
                },
            ],
        },
        HistoryItem::RuntimeNotice {
            text: "before first result".to_owned(),
        },
        HistoryItem::User {
            content: vec![text_part("late user text")],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_1"),
            content: "first".to_owned(),
            suffix_notices: Vec::new(),
        },
        HistoryItem::RuntimeNotice {
            text: "between results".to_owned(),
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_2"),
            content: "second".to_owned(),
            suffix_notices: Vec::new(),
        },
    ];

    let prepared = prepare_history(&history, true, &blobs).unwrap();
    let kinds: Vec<&str> = prepared
        .iter()
        .map(|item| match item {
            HistoryItem::User { .. } => "user",
            HistoryItem::Assistant { .. } => "assistant",
            HistoryItem::ToolResult { .. } => "tool",
            _ => "host",
        })
        .collect();
    assert_eq!(kinds, vec!["assistant", "tool", "tool", "user"]);
    let HistoryItem::ToolResult { suffix_notices, .. } = &prepared[1] else {
        panic!("expected first tool result");
    };
    assert_eq!(
        suffix_notices,
        &vec![
            wrap_runtime_notice("before first result"),
            wrap_runtime_notice("between results"),
        ]
    );
    let HistoryItem::User { content } = &prepared[3] else {
        panic!("expected deferred user content after tool results");
    };
    assert_eq!(content, &vec![text_part("late user text")]);
}

#[test]
fn prepare_history_coalesces_consecutive_user_messages_preserving_order() {
    let mut blobs = FakeBlobs::default();
    let image = image_ref(&mut blobs, b"jpeg-bytes", ImageMediaType::Jpeg, "shot.jpg");
    let history = vec![
        HistoryItem::User {
            content: vec![text_part("first")],
        },
        HistoryItem::User {
            content: vec![text_part("second"), UserContentPart::Image(image.clone())],
        },
        HistoryItem::User {
            content: vec![text_part("third")],
        },
    ];
    let prepared = prepare_history(&history, true, &blobs).unwrap();
    assert_eq!(prepared.len(), 1);
    let HistoryItem::User { content } = &prepared[0] else {
        panic!("expected user");
    };
    assert_eq!(
        content,
        &vec![
            text_part("first"),
            text_part("second"),
            UserContentPart::Image(image),
            text_part("third"),
        ]
    );
}

#[test]
fn prepare_history_standalone_runtime_notice_joins_adjacent_user_content() {
    let mut blobs = FakeBlobs::default();
    let image = image_ref(&mut blobs, b"webp-bytes", ImageMediaType::Webp, "shot.webp");
    let history = vec![
        HistoryItem::User {
            content: vec![text_part("hello")],
        },
        HistoryItem::RuntimeNotice {
            text: "worker reset".to_owned(),
        },
        HistoryItem::User {
            content: vec![text_part("world"), UserContentPart::Image(image.clone())],
        },
    ];
    let prepared = prepare_history(&history, true, &blobs).unwrap();
    assert_eq!(prepared.len(), 1);
    let HistoryItem::User { content } = &prepared[0] else {
        panic!("expected user");
    };
    assert_eq!(
        content,
        &vec![
            text_part("hello"),
            text_part("<harutal-runtime>\nworker reset\n</harutal-runtime>"),
            text_part("world"),
            UserContentPart::Image(image),
        ]
    );
}

#[test]
fn prepare_history_preserves_large_tool_result_without_truncating() {
    let blobs = FakeBlobs::default();
    let large = format!("{}\n[block 9]", "x".repeat(100_000));
    let history = vec![
        HistoryItem::Assistant {
            content: vec![assistant_text_part("call")],
            provider_items: Vec::new(),
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_1"),
                args: run_code_args("return 1"),
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_1"),
            content: large.clone(),
            suffix_notices: Vec::new(),
        },
        HistoryItem::RuntimeNotice {
            text: "reminder".to_owned(),
        },
    ];
    let prepared = prepare_history(&history, true, &blobs).unwrap();
    let HistoryItem::ToolResult {
        content,
        suffix_notices,
        ..
    } = &prepared[1]
    else {
        panic!("expected tool result");
    };
    assert_eq!(content, &large);
    let rendered = tool_result_text(content, suffix_notices);
    let suffix = wrap_runtime_notice("reminder");
    assert_eq!(rendered.len(), large.len() + 1 + suffix.len());
    assert!(
        rendered.starts_with(&large),
        "tool content must be a byte-identical prefix"
    );
    assert!(rendered.ends_with(&suffix));
}

#[test]
fn image_data_url_supports_all_media_types() {
    let mut blobs = FakeBlobs::default();
    let cases: [(&[u8], ImageMediaType, &str); 3] = [
        (b"png-bytes", ImageMediaType::Png, "image/png"),
        (b"jpeg-bytes", ImageMediaType::Jpeg, "image/jpeg"),
        (b"webp-bytes", ImageMediaType::Webp, "image/webp"),
    ];
    for (bytes, media_type, mime) in cases {
        let image = image_ref(&mut blobs, bytes, media_type, "image");
        let url = image_data_url(&image, &blobs).unwrap();
        let expected = format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        );
        assert_eq!(url, expected);
        assert!(
            url.starts_with(&format!("data:{mime};base64,")),
            "typed media prefix expected"
        );
    }
    let missing = ImageRef {
        sha256: Sha256Digest::from_bytes(b"missing"),
        media_type: ImageMediaType::Png,
        bytes: NonZeroU64::new(1).unwrap(),
        width: NonZeroU32::new(1).unwrap(),
        height: NonZeroU32::new(1).unwrap(),
        name: None,
    };
    let error = image_data_url(&missing, &blobs).unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
    assert!(
        error.message.contains("IMAGE_MISSING"),
        "missing blob must be typed: {}",
        error.message
    );
}

#[test]
fn chat_messages_maps_roles_images_reasoning_and_tool_calls() {
    let mut blobs = FakeBlobs::default();
    let image = image_ref(&mut blobs, b"png-bytes", ImageMediaType::Png, "shot.png");
    let origin = make_origin(ApiProtocol::ChatCompletions);
    let history = vec![
        HistoryItem::User {
            content: vec![
                text_part("before"),
                UserContentPart::Image(image),
                text_part("after"),
            ],
        },
        HistoryItem::Assistant {
            content: vec![assistant_text_part("calling")],
            provider_items: vec![provider_item(
                &origin,
                json!({
                    "reasoning_content": "think",
                    "role": "user",
                    "content": "evil",
                    "type": "bad"
                }),
            )],
            tool_calls: vec![
                OuterRunCodeCall {
                    call_id: call_id("call_1"),
                    args: RunCodeArgs {
                        code: "return 1".to_owned(),
                        timeout: Some(Duration::from_millis(1500)),
                    },
                },
                OuterRunCodeCall {
                    call_id: call_id("call_2"),
                    args: run_code_args("return 2"),
                },
            ],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_1"),
            content: "first\n[block 0]".to_owned(),
            suffix_notices: Vec::new(),
        },
        HistoryItem::RuntimeNotice {
            text: "tail reminder".to_owned(),
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_2"),
            content: "second\n[block 0]".to_owned(),
            suffix_notices: Vec::new(),
        },
    ];
    let prepared = prepare_history(&history, true, &blobs).unwrap();
    let messages = chat_messages(
        "system prompt",
        &prepared,
        WireToolMode::CodeMode,
        ReasoningReplayRequirement::None,
        &blobs,
    )
    .unwrap();
    assert_eq!(messages.len(), 5);
    assert_eq!(
        messages[0],
        json!({"role": "system", "content": "system prompt"})
    );
    assert_eq!(messages[1]["role"], json!("user"));
    let parts = messages[1]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0], json!({"type": "text", "text": "before"}));
    let url = parts[1]["image_url"]["url"].as_str().unwrap();
    assert!(
        url.starts_with("data:image/png;base64,"),
        "typed data URL expected: {url}"
    );
    assert!(!url.contains("http"), "no remote image URL may be emitted");
    assert_eq!(parts[2], json!({"type": "text", "text": "after"}));
    let assistant = &messages[2];
    assert_eq!(assistant["role"], json!("assistant"));
    assert_eq!(assistant["content"], json!("calling"));
    assert_eq!(assistant["reasoning_content"], json!("think"));
    assert!(
        assistant.get("type").is_none(),
        "reserved provider keys must not overwrite the message type"
    );
    let calls = assistant["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["id"], json!("call_1"));
    assert_eq!(calls[0]["type"], json!("function"));
    assert_eq!(calls[0]["function"]["name"], json!("run_code"));
    let args: RunCodeArgs =
        serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args.code, "return 1");
    assert_eq!(args.timeout, Some(Duration::from_millis(1500)));
    assert_eq!(calls[1]["id"], json!("call_2"));
    assert_eq!(messages[3]["role"], json!("tool"));
    assert_eq!(messages[3]["tool_call_id"], json!("call_1"));
    assert_eq!(
        messages[3]["content"],
        json!("first\n[block 0]\n<harutal-runtime>\ntail reminder\n</harutal-runtime>")
    );
    assert_eq!(
        messages[4],
        json!({"role": "tool", "tool_call_id": "call_2", "content": "second\n[block 0]"})
    );
}

#[test]
fn chat_messages_requires_explicit_reasoning_replay_for_tools() {
    let blobs = FakeBlobs::default();
    let origin = make_origin(ApiProtocol::ChatCompletions);
    let history = vec![
        HistoryItem::User {
            content: vec![text_part("hello")],
        },
        HistoryItem::Assistant {
            content: vec![assistant_text_part("answer")],
            provider_items: Vec::new(),
            tool_calls: Vec::new(),
        },
    ];
    let error = chat_messages(
        "sys",
        &history,
        WireToolMode::CodeMode,
        ReasoningReplayRequirement::ReasoningContent,
        &blobs,
    )
    .unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::CapabilityMismatch);
    assert!(
        error.message.contains("reasoning_content"),
        "error must name reasoning_content: {}",
        error.message
    );

    let messages = chat_messages(
        "sys",
        &history,
        WireToolMode::CodeMode,
        ReasoningReplayRequirement::None,
        &blobs,
    )
    .unwrap();
    assert_eq!(
        messages.len(),
        3,
        "default/disabled reasoning replay must not require reasoning_content"
    );

    let with_reasoning = vec![
        history[0].clone(),
        HistoryItem::Assistant {
            content: vec![assistant_text_part("answer")],
            provider_items: vec![provider_item(
                &origin,
                json!({"reasoning_content": "thought"}),
            )],
            tool_calls: Vec::new(),
        },
    ];
    let messages = chat_messages(
        "sys",
        &with_reasoning,
        WireToolMode::CodeMode,
        ReasoningReplayRequirement::ReasoningContent,
        &blobs,
    )
    .unwrap();
    assert_eq!(messages[2]["reasoning_content"], json!("thought"));

    let messages = chat_messages(
        "sys",
        &history,
        WireToolMode::None,
        ReasoningReplayRequirement::ReasoningContent,
        &blobs,
    )
    .unwrap();
    assert_eq!(
        messages.len(),
        3,
        "no-tools mode does not require reasoning replay"
    );
}

#[test]
fn chat_tool_call_extras_replay_on_reconstructed_calls_and_ignore_reserved_keys() {
    let blobs = FakeBlobs::default();
    let origin = make_origin(ApiProtocol::ChatCompletions);
    let extras = provider_item(
        &origin,
        json!({
            "type": "tool_call_extras",
            "call_id": "call_1",
            "fields": {
                "extra_content": {"google": {"thought_signature": "sig_1"}},
                "id": "must-not-overwrite",
                "type": "must-not-overwrite"
            }
        }),
    );
    let history = vec![
        HistoryItem::User {
            content: vec![text_part("hello")],
        },
        HistoryItem::Assistant {
            content: vec![assistant_text_part("calling")],
            provider_items: vec![extras],
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_1"),
                args: run_code_args("return 1"),
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_1"),
            content: "ok".to_owned(),
            suffix_notices: Vec::new(),
        },
    ];
    let messages = chat_messages(
        "sys",
        &history,
        WireToolMode::CodeMode,
        ReasoningReplayRequirement::ToolCallSignature,
        &blobs,
    )
    .unwrap();
    let call = &messages[2]["tool_calls"][0];
    assert_eq!(call["id"], json!("call_1"));
    assert_eq!(call["type"], json!("function"));
    assert_eq!(
        call["extra_content"]["google"]["thought_signature"],
        json!("sig_1")
    );
}

#[test]
fn tool_call_signature_requirement_only_validates_current_turn() {
    let blobs = FakeBlobs::default();
    let origin = make_origin(ApiProtocol::ChatCompletions);
    let current_extras = provider_item(
        &origin,
        json!({
            "type": "tool_call_extras",
            "call_id": "call_2",
            "fields": {"extra_content": {"google": {"thought_signature": "sig_2"}}}
        }),
    );
    let history = vec![
        HistoryItem::User {
            content: vec![text_part("first")],
        },
        HistoryItem::Assistant {
            content: vec![assistant_text_part("old")],
            provider_items: vec![],
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_1"),
                args: run_code_args("return 1"),
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_1"),
            content: "ok".to_owned(),
            suffix_notices: Vec::new(),
        },
        HistoryItem::User {
            content: vec![text_part("second")],
        },
        HistoryItem::Assistant {
            content: vec![assistant_text_part("current")],
            provider_items: vec![current_extras],
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_2"),
                args: run_code_args("return 2"),
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_2"),
            content: "ok".to_owned(),
            suffix_notices: Vec::new(),
        },
    ];
    let messages = chat_messages(
        "sys",
        &history,
        WireToolMode::CodeMode,
        ReasoningReplayRequirement::ToolCallSignature,
        &blobs,
    )
    .unwrap();
    let current = messages
        .iter()
        .rev()
        .find(|message| message["role"] == json!("assistant"))
        .unwrap();
    assert_eq!(
        current["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        json!("sig_2")
    );
}

#[test]
fn chat_messages_empty_reasoning_does_not_satisfy_replay() {
    let blobs = FakeBlobs::default();
    let origin = make_origin(ApiProtocol::ChatCompletions);
    let history = vec![
        HistoryItem::User {
            content: vec![text_part("hello")],
        },
        HistoryItem::Assistant {
            content: vec![assistant_text_part("answer")],
            provider_items: vec![provider_item(&origin, json!({"reasoning_content": ""}))],
            tool_calls: Vec::new(),
        },
    ];
    let error = chat_messages(
        "sys",
        &history,
        WireToolMode::CodeMode,
        ReasoningReplayRequirement::ReasoningContent,
        &blobs,
    )
    .unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::CapabilityMismatch);
    assert!(
        error.message.contains("reasoning_content"),
        "empty reasoning must be reported as missing: {}",
        error.message
    );
}

#[test]
fn responses_input_items_maps_user_images_reasoning_and_tool_flow() {
    let mut blobs = FakeBlobs::default();
    let image = image_ref(&mut blobs, b"jpeg-bytes", ImageMediaType::Jpeg, "shot.jpg");
    let origin = make_origin(ApiProtocol::Responses);
    let history = vec![
        HistoryItem::User {
            content: vec![
                text_part("before"),
                UserContentPart::Image(image),
                text_part("after"),
            ],
        },
        HistoryItem::Assistant {
            content: vec![assistant_text_part("working")],
            provider_items: vec![provider_item(
                &origin,
                json!({
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [],
                    "encrypted_content": "opaque"
                }),
            )],
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_1"),
                args: run_code_args("return 42"),
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_1"),
            content: "tool output\n[block 0]".to_owned(),
            suffix_notices: Vec::new(),
        },
        HistoryItem::RuntimeNotice {
            text: "worker reset".to_owned(),
        },
        HistoryItem::CompactedSummary {
            block_range: block_range(0, 0),
            text: "summary".to_owned(),
            tag: "[summary block 0]".to_owned(),
        },
        HistoryItem::User {
            content: vec![text_part("after summary")],
        },
    ];
    let prepared = prepare_history(&history, true, &blobs).unwrap();
    let items = responses_input_items(&prepared, &blobs).unwrap();
    assert_eq!(items.len(), 6);
    assert_eq!(items[0]["type"], json!("message"));
    assert_eq!(items[0]["role"], json!("user"));
    let parts = items[0]["content"].as_array().unwrap();
    assert_eq!(parts[0], json!({"type": "input_text", "text": "before"}));
    assert_eq!(parts[1]["type"], json!("input_image"));
    assert!(
        parts[1]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,")
    );
    assert_eq!(parts[2], json!({"type": "input_text", "text": "after"}));
    assert_eq!(
        items[1],
        json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "opaque"})
    );
    assert_eq!(
        items[2],
        json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "working"}]})
    );
    assert_eq!(items[3]["type"], json!("function_call"));
    assert_eq!(items[3]["call_id"], json!("call_1"));
    assert_eq!(items[3]["name"], json!("run_code"));
    let args: RunCodeArgs = serde_json::from_str(items[3]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args.code, "return 42");
    assert_eq!(items[4]["type"], json!("function_call_output"));
    assert_eq!(items[4]["call_id"], json!("call_1"));
    assert_eq!(
        items[4]["output"],
        json!("tool output\n[block 0]\n<harutal-runtime>\nworker reset\n</harutal-runtime>")
    );
    assert_eq!(items[5]["type"], json!("message"));
    assert_eq!(items[5]["role"], json!("user"));
    assert_eq!(
        items[5]["content"][0]["text"],
        json!(
            "<compacted-summary>\nsummary\n</compacted-summary>\n[summary block 0]\nafter summary"
        )
    );
}

#[test]
fn responses_input_items_replays_message_provider_item_without_duplication() {
    let blobs = FakeBlobs::default();
    let origin = make_origin(ApiProtocol::Responses);
    let history = vec![HistoryItem::Assistant {
        content: vec![assistant_text_part("canonical text")],
        provider_items: vec![provider_item(
            &origin,
            json!({
                "type": "message",
                "role": "assistant",
                "id": "msg_1",
                "status": "completed",
                "phase": "final_answer",
                "content": [{"type": "output_text", "text": "provider text"}]
            }),
        )],
        tool_calls: Vec::new(),
    }];
    let items = responses_input_items(&history, &blobs).unwrap();
    assert_eq!(
        items.len(),
        1,
        "stored assistant message item must not be duplicated"
    );
    assert_eq!(items[0]["id"], json!("msg_1"));
    assert_eq!(items[0]["phase"], json!("final_answer"));
    assert_eq!(items[0]["content"][0]["text"], json!("provider text"));
}

#[test]
fn responses_input_items_merges_metadata_only_message_provider_item() {
    let blobs = FakeBlobs::default();
    let origin = make_origin(ApiProtocol::Responses);
    let history = vec![HistoryItem::Assistant {
        content: vec![assistant_text_part("canonical text")],
        provider_items: vec![provider_item(
            &origin,
            json!({
                "type": "message",
                "role": "assistant",
                "id": "msg_1",
                "status": "completed",
                "phase": "final_answer",
                "content": []
            }),
        )],
        tool_calls: Vec::new(),
    }];
    let items = responses_input_items(&history, &blobs).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["type"], json!("message"));
    assert_eq!(items[0]["role"], json!("assistant"));
    assert_eq!(items[0]["id"], json!("msg_1"));
    assert_eq!(items[0]["phase"], json!("final_answer"));
    assert_eq!(items[0]["content"][0]["text"], json!("canonical text"));
}

#[test]
fn responses_input_items_skips_stored_function_call_items() {
    let blobs = FakeBlobs::default();
    let origin = make_origin(ApiProtocol::Responses);
    let history = vec![HistoryItem::Assistant {
        content: Vec::new(),
        provider_items: vec![
            provider_item(
                &origin,
                json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "opaque"}),
            ),
            provider_item(
                &origin,
                json!({"type": "function_call", "call_id": "call_1", "name": "run_code", "arguments": "{}"}),
            ),
        ],
        tool_calls: vec![OuterRunCodeCall {
            call_id: call_id("call_1"),
            args: run_code_args("return 1"),
        }],
    }];
    let items = responses_input_items(&history, &blobs).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["type"], json!("reasoning"));
    assert_eq!(items[1]["type"], json!("function_call"));
    assert_eq!(items[1]["arguments"], json!("{\"code\":\"return 1\"}"));
}

#[test]
fn tools_honor_wire_tool_mode() {
    assert!(
        chat_tools(WireToolMode::None).is_none(),
        "None mode must omit Chat tools"
    );
    assert!(
        responses_tools(WireToolMode::None).is_none(),
        "None mode must omit Responses tools"
    );
    let chat = chat_tools(WireToolMode::CodeMode).unwrap();
    assert_eq!(chat.len(), 1);
    assert_eq!(chat[0]["type"], json!("function"));
    assert_eq!(chat[0]["function"]["name"], json!("run_code"));
    assert_eq!(
        chat[0]["function"]["description"],
        json!(
            "Execute a Python 3 program that calls the generated tools SDK and returns a JSON result. The code argument must be Python source, never JavaScript."
        )
    );
    assert_eq!(chat[0]["function"]["parameters"], run_code_parameters());
    let responses = responses_tools(WireToolMode::CodeMode).unwrap();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["type"], json!("function"));
    assert_eq!(responses[0]["name"], json!("run_code"));
    assert_eq!(responses[0]["parameters"], run_code_parameters());
    let parameters = run_code_parameters();
    assert_eq!(parameters["required"], json!(["code"]));
    assert_eq!(parameters["additionalProperties"], json!(false));
    assert_eq!(parameters["properties"]["code"]["type"], json!("string"));
    assert_eq!(parameters["properties"]["timeout_ms"]["minimum"], json!(1));
}

#[test]
fn tool_result_text_appends_suffixes_after_content() {
    let suffix = wrap_runtime_notice("reminder");
    assert_eq!(
        tool_result_text("result\n[block 4]", std::slice::from_ref(&suffix)),
        format!("result\n[block 4]\n{suffix}")
    );
    assert_eq!(
        tool_result_text("result\n", std::slice::from_ref(&suffix)),
        format!("result\n{suffix}")
    );
    assert_eq!(tool_result_text("", std::slice::from_ref(&suffix)), suffix);
}

#[tokio::test]
async fn strict_mock_accepts_prepared_chat_history() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/chat/completions",
        MockResponse::json(200, json!({"ok": true})),
    );
    let mut blobs = FakeBlobs::default();
    let image = image_ref(&mut blobs, b"png-bytes", ImageMediaType::Png, "shot.png");
    let origin = make_origin(ApiProtocol::ChatCompletions);
    let history = vec![
        HistoryItem::ProjectInstructions {
            text: "project rules".to_owned(),
        },
        HistoryItem::User {
            content: vec![
                text_part("look"),
                UserContentPart::Image(image),
                text_part("now"),
            ],
        },
        HistoryItem::CompactedSummary {
            block_range: block_range(0, 3),
            text: "summary body".to_owned(),
            tag: "[summary block 0–3]".to_owned(),
        },
        HistoryItem::User {
            content: vec![text_part("next")],
        },
        HistoryItem::Assistant {
            content: vec![assistant_text_part("calling")],
            provider_items: vec![provider_item(
                &origin,
                json!({"reasoning_content": "think"}),
            )],
            tool_calls: vec![
                OuterRunCodeCall {
                    call_id: call_id("call_1"),
                    args: run_code_args("return 1"),
                },
                OuterRunCodeCall {
                    call_id: call_id("call_2"),
                    args: run_code_args("return 2"),
                },
            ],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_1"),
            content: "first\n[block 1]".to_owned(),
            suffix_notices: Vec::new(),
        },
        HistoryItem::RuntimeNotice {
            text: "worker reset".to_owned(),
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_2"),
            content: "second\n[block 1]".to_owned(),
            suffix_notices: Vec::new(),
        },
        HistoryItem::RuntimeNotice {
            text: "tail reminder".to_owned(),
        },
    ];
    let prepared = prepare_history(&history, true, &blobs).unwrap();
    let messages = chat_messages(
        "system prompt",
        &prepared,
        WireToolMode::CodeMode,
        ReasoningReplayRequirement::None,
        &blobs,
    )
    .unwrap();
    let body = json!({
        "model": "test-model",
        "messages": messages,
        "store": false,
        "parallel_tool_calls": false,
        "tools": chat_tools(WireToolMode::CodeMode).unwrap(),
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    let response = reqwest::Client::new()
        .post(format!("{}/chat/completions", server.base_url()))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        200,
        "strict mock must accept mapped Chat history"
    );
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1);
    let sent = captured[0].json().unwrap();
    let roles: Vec<&str> = sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["system", "user", "assistant", "tool", "tool"]);
    let user_parts = sent["messages"][1]["content"].as_array().unwrap();
    assert_eq!(user_parts.len(), 6);
    assert_eq!(
        user_parts[0]["text"],
        json!("<project-instructions>\nproject rules\n</project-instructions>")
    );
    assert_eq!(user_parts[1]["text"], json!("look"));
    assert!(
        user_parts[2]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert_eq!(user_parts[3]["text"], json!("now"));
    assert_eq!(
        user_parts[4]["text"],
        json!("<compacted-summary>\nsummary body\n</compacted-summary>\n[summary block 0–3]")
    );
    assert_eq!(user_parts[5]["text"], json!("next"));
    assert_eq!(sent["messages"][2]["reasoning_content"], json!("think"));
    assert_eq!(
        sent["messages"][2]["tool_calls"].as_array().unwrap().len(),
        2
    );
    let first_tool = sent["messages"][3]["content"].as_str().unwrap();
    assert!(
        first_tool.starts_with("first\n[block 1]\n<harutal-runtime>"),
        "runtime suffix must follow footer: {first_tool}"
    );
    assert!(first_tool.contains("worker reset"));
    let second_tool = sent["messages"][4]["content"].as_str().unwrap();
    assert!(
        second_tool.starts_with("second\n[block 1]\n<harutal-runtime>"),
        "trailing runtime suffix must follow footer: {second_tool}"
    );
    assert!(second_tool.contains("tail reminder"));
}

#[tokio::test]
async fn strict_mock_accepts_prepared_responses_history() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/responses",
        MockResponse::json(200, json!({"ok": true})),
    );
    let mut blobs = FakeBlobs::default();
    let image = image_ref(&mut blobs, b"jpeg-bytes", ImageMediaType::Jpeg, "shot.jpg");
    let origin = make_origin(ApiProtocol::Responses);
    let history = vec![
        HistoryItem::ProjectInstructions {
            text: "project rules".to_owned(),
        },
        HistoryItem::User {
            content: vec![
                text_part("see"),
                UserContentPart::Image(image),
                text_part("this"),
            ],
        },
        HistoryItem::Assistant {
            content: vec![assistant_text_part("working")],
            provider_items: vec![provider_item(
                &origin,
                json!({
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [],
                    "encrypted_content": "opaque"
                }),
            )],
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_1"),
                args: run_code_args("return 42"),
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_1"),
            content: "tool output\n[block 0]".to_owned(),
            suffix_notices: Vec::new(),
        },
        HistoryItem::RuntimeNotice {
            text: "worker reset".to_owned(),
        },
        HistoryItem::CompactedSummary {
            block_range: block_range(0, 0),
            text: "summary".to_owned(),
            tag: "[summary block 0]".to_owned(),
        },
        HistoryItem::User {
            content: vec![text_part("after")],
        },
    ];
    let prepared = prepare_history(&history, true, &blobs).unwrap();
    let items = responses_input_items(&prepared, &blobs).unwrap();
    let body = json!({
        "model": "test-model",
        "instructions": "system prompt",
        "input": items,
        "parallel_tool_calls": false,
        "tools": responses_tools(WireToolMode::CodeMode).unwrap(),
        "stream": true,
        "store": false,
    });
    let response = reqwest::Client::new()
        .post(format!("{}/responses", server.base_url()))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        200,
        "strict mock must accept mapped Responses history"
    );
    let sent = server.captured_requests()[0].json().unwrap();
    let types: Vec<&str> = sent["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        vec![
            "message",
            "reasoning",
            "message",
            "function_call",
            "function_call_output",
            "message",
        ]
    );
    assert_eq!(sent["input"][0]["role"], json!("user"));
    let parts = sent["input"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 4);
    assert!(
        parts[2]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,")
    );
    assert_eq!(sent["input"][1]["encrypted_content"], json!("opaque"));
    assert_eq!(sent["input"][3]["call_id"], json!("call_1"));
    assert_eq!(sent["input"][4]["call_id"], json!("call_1"));
    let output = sent["input"][4]["output"].as_str().unwrap();
    assert!(
        output.starts_with("tool output\n[block 0]\n<harutal-runtime>"),
        "runtime suffix must follow footer: {output}"
    );
    assert!(output.contains("worker reset"));
    assert_eq!(
        sent["input"][5]["content"][0]["text"],
        json!("<compacted-summary>\nsummary\n</compacted-summary>\n[summary block 0]\nafter")
    );
}

#[tokio::test]
async fn strict_mock_rejects_broken_coalescing_and_suffix_placement() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let client = reqwest::Client::new();
    let broken_chat = json!({
        "parallel_tool_calls": false,
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "", "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "run_code", "arguments": "{\"code\":\"return 1\"}"}}
            ]},
            {"role": "user", "content": "<harutal-runtime>\nnotice\n</harutal-runtime>"},
            {"role": "tool", "tool_call_id": "call_1", "content": "result"}
        ]
    });
    let response = client
        .post(format!("{}/chat/completions", server.base_url()))
        .json(&broken_chat)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        400,
        "user message between tool call and result must be rejected"
    );

    let broken_roles = json!({
        "parallel_tool_calls": false,
        "messages": [{"role": "summary", "content": "summary body"}]
    });
    let response = client
        .post(format!("{}/chat/completions", server.base_url()))
        .json(&broken_roles)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400, "custom wire roles must be rejected");

    let broken_responses = json!({
        "parallel_tool_calls": false,
        "input": [
            {"type": "function_call", "call_id": "call_1", "name": "run_code", "arguments": "{\"code\":\"return 1\"}"},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "interleaved"}]},
            {"type": "function_call_output", "call_id": "call_1", "output": "result"}
        ]
    });
    let response = client
        .post(format!("{}/responses", server.base_url()))
        .json(&broken_responses)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        400,
        "item between function call and output must be rejected"
    );
}
