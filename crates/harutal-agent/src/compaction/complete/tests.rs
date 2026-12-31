//! Unit tests for `complete`.

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harutal_config::credentials::CredentialRef;
use harutal_config::schema::{ConfigV1, ModelConfig, ProviderConfig, ResponseState};
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::content::ImageMediaType;
use harutal_core::error::{DiagnosticWarning, ImageError};
use harutal_core::events::{ChainResetReason, EventEnvelope, SessionHeader, TurnEndReason};
use harutal_core::ids::{
    ApiProtocol, BaseUrl, CallId, ChainId, ModelId, ProviderId, RequestId, ResponseId, Seq,
    SessionId, Sha256Digest, StepId, TurnId,
};
use harutal_core::llm::{FinishReason, ModelCapabilities, Provenance, Resolved};
use harutal_core::tools::RunCodeArgs;
use harutal_llm::test_support::{MockOpenAiServer, MockResponse};
use harutal_llm::{HttpLlmClient, ProviderResolver};
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::compute_block_chars;
use jiff::Timestamp;
use serde_json::json;

use super::*;
use crate::actor::SessionEventSink;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u128 {
    u128::from(NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

fn session_id() -> SessionId {
    SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0))
}

fn turn_id() -> TurnId {
    TurnId::from_u128(next_id())
}

fn step_id() -> StepId {
    StepId::from_u128(next_id())
}

fn request_id() -> RequestId {
    RequestId::from_u128(next_id())
}

struct NoBlobs;

impl BlobReader for NoBlobs {
    fn read_blob(&self, digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
        Err(ImageError::MissingBlob { digest: *digest })
    }
}

struct TestResolver {
    max_output_tokens: NonZeroU64,
}

impl ProviderResolver for TestResolver {
    fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
        Ok(SecretString::from("offline-test-secret"))
    }

    fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
        let mut capabilities = ModelCapabilities::conservative_fallback();
        capabilities.max_output_tokens = Resolved::new(self.max_output_tokens, Provenance::User);
        capabilities.image_input = Resolved::new(true, Provenance::User);
        capabilities
    }

    fn max_retries(&self, _provider: &ProviderId) -> u32 {
        0
    }

    fn timeout(&self, _provider: &ProviderId) -> Duration {
        Duration::from_secs(5)
    }
}

struct TestFixture {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    log: JsonlLog,
    sink: Arc<SessionEventSink>,
    server: MockOpenAiServer,
    prompt: Arc<Mutex<PromptManager>>,
    llm: Arc<dyn LlmClient>,
    blobs: Arc<dyn BlobReader>,
    origin: OriginIdentity,
    cancel: CancelToken,
    policy: CompactionPolicy,
    output_limit: NonZeroU64,
    max_output_tokens: NonZeroU64,
}

impl TestFixture {
    async fn new(agents_md: Option<&str>, policy: CompactionPolicy) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        if let Some(content) = agents_md {
            std::fs::write(workspace.join("AGENTS.md"), content).unwrap();
        }
        let xdg = XdgRoots::for_home(&root).unwrap();
        let server = MockOpenAiServer::start(true).await.unwrap();
        let provider_id = ProviderId::try_new("mock".to_owned()).unwrap();
        let model_id = ModelId::try_new("mock-model".to_owned()).unwrap();
        let provider = ProviderConfig {
            display_name: "Offline Mock".to_owned(),
            base_url: BaseUrl::parse(&server.base_url()).unwrap(),
            api: ApiProtocol::Responses,
            response_state: ResponseState::Stateless,
            credential: CredentialRef::parse("credential:offline").unwrap(),
            timeout_ms: 5_000,
            max_retries: 0,
            prompt_cache_key: false,
            models: BTreeMap::from([(model_id.clone(), ModelConfig::default())]),
        };
        let mut config = ConfigV1::default();
        config.agent.provider = provider_id.clone();
        config.agent.model = Some(model_id);
        config.providers.insert(provider_id, provider);
        config.validate().unwrap();
        let prompt = PromptManager::new(&xdg, &workspace, &config, &[]).unwrap();
        let origin = prompt.origin().clone();
        let max_output_tokens = NonZeroU64::new(64_000).unwrap();
        let output_limit = NonZeroU64::new(200_000).unwrap();
        let resolver: Arc<dyn ProviderResolver> = Arc::new(TestResolver { max_output_tokens });
        let llm: Arc<dyn LlmClient> = Arc::new(HttpLlmClient::new(resolver, root.join("cache")));
        let log = JsonlLog::new(root.join("events.jsonl"));
        log.create(&SessionHeader::new(
            session_id(),
            Timestamp::now(),
            workspace.clone(),
            "0.0.0",
        ))
        .unwrap();
        let sink = Arc::new(SessionEventSink::new(log.clone()));
        let blobs: Arc<dyn BlobReader> = Arc::new(NoBlobs);
        Self {
            _temp: temp,
            workspace,
            log,
            sink,
            server,
            prompt: Arc::new(Mutex::new(prompt)),
            llm,
            blobs,
            origin,
            cancel: CancelToken::new(),
            policy,
            output_limit,
            max_output_tokens,
        }
    }

    fn driver(&self) -> CompleteCompactionDriver {
        let sink = Arc::clone(&self.sink) as Arc<dyn EventSink>;
        CompleteCompactionDriver::new(CompleteCompactionConfig {
            log: self.log.clone(),
            origin: self.origin.clone(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateless,
            },
            llm: Arc::clone(&self.llm),
            blobs: Arc::clone(&self.blobs),
            policy: self.policy,
            output_limit: self.output_limit,
            max_output_tokens: self.max_output_tokens,
            sink,
            prompt: Arc::clone(&self.prompt),
            cancel: self.cancel.clone(),
            prompt_cache_key: None,
            session_id: None,
        })
    }

    fn append(&self, events: &[SessionEvent]) -> Vec<Seq> {
        self.sink.append_batch(events).unwrap()
    }

    fn events(&self) -> Vec<EventEnvelope> {
        self.log.read_valid_prefix().unwrap().events
    }

    fn projection(&self, active_turn: Option<TurnId>) -> ProjectedHistory {
        ProjectionEngine::derive_model_history(&self.events(), &self.origin, active_turn)
    }
}

fn responses_sse(response_id: &str, text: &str) -> String {
    let created = json!({
        "type": "response.created",
        "sequence_number": 1,
        "response": {
            "id": response_id,
            "object": "response",
            "status": "in_progress",
            "model": "mock-model",
            "store": false
        }
    });
    let delta = json!({
        "type": "response.output_text.delta",
        "sequence_number": 2,
        "item_id": "msg_live",
        "output_index": 0,
        "delta": text
    });
    let done = json!({
        "type": "response.output_item.done",
        "sequence_number": 3,
        "output_index": 0,
        "item": {
            "id": "msg_live",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}]
        }
    });
    let completed = json!({
        "type": "response.completed",
        "sequence_number": 4,
        "response": {
            "id": response_id,
            "object": "response",
            "status": "completed",
            "model": "mock-model",
            "store": false,
            "usage": {
                "input_tokens": 1000,
                "output_tokens": 50,
                "total_tokens": 1050
            }
        }
    });
    format!(
        "event: response.created\ndata: {created}\n\nevent: response.output_text.delta\ndata: {delta}\n\nevent: response.output_item.done\ndata: {done}\n\nevent: response.completed\ndata: {completed}\n\n"
    )
}

fn push_summary(fixture: &TestFixture, response_id: &str, text: &str) {
    fixture.server.push(
        "/v1/responses",
        MockResponse::sse(&responses_sse(response_id, text)),
    );
}

fn start_turn(fixture: &TestFixture, prompt: &str) -> TurnId {
    let turn = turn_id();
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn },
        SessionEvent::UserMessage {
            turn_id: turn,
            content: vec![UserContentPart::Text {
                text: prompt.to_owned(),
            }],
        },
    ]);
    turn
}

fn start_turn_with_image(fixture: &TestFixture, prompt: &str, image_name: &str) -> TurnId {
    let turn = turn_id();
    let image = ImageRef {
        sha256: Sha256Digest::from_bytes(image_name.as_bytes()),
        media_type: ImageMediaType::Png,
        bytes: NonZeroU64::new(123).unwrap(),
        width: NonZeroU32::new(10).unwrap(),
        height: NonZeroU32::new(10).unwrap(),
        name: Some(image_name.to_owned()),
    };
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn },
        SessionEvent::UserMessage {
            turn_id: turn,
            content: vec![
                UserContentPart::Text {
                    text: prompt.to_owned(),
                },
                UserContentPart::Image(image),
            ],
        },
    ]);
    turn
}

fn end_turn(fixture: &TestFixture, turn: TurnId) {
    fixture.append(&[SessionEvent::TurnEnd {
        turn_id: turn,
        reason: TurnEndReason::Complete,
    }]);
}

fn count_blocks(events: &[EventEnvelope]) -> usize {
    events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::BlockCompleted { .. }))
        .count()
}

/// Appends one 100-character tool block: 83 assistant chars + `pass` + `ok` + footer.
fn tool_block(fixture: &TestFixture, turn: TurnId) -> BlockId {
    let events = fixture.events();
    let block_id = BlockId::new(u64::try_from(count_blocks(&events)).unwrap());
    let step = step_id();
    let call_id = CallId::try_new(format!("call_{}", next_id())).unwrap();
    let seqs = fixture.append(&[
        SessionEvent::AssistantMessage {
            turn_id: turn,
            step_id: step,
            content: vec![AssistantPart::Text {
                text: "a".repeat(83),
            }],
            provider_items: Vec::new(),
            finish_reason: Some(FinishReason::ToolCalls),
        },
        SessionEvent::ToolCall {
            call_id: call_id.clone(),
            turn_id: turn,
            step_id: step,
            payload: ToolCallPayload::RunCode(RunCodeArgs {
                code: "pass".to_owned(),
                timeout: None,
            }),
        },
    ]);
    let first_seq = seqs[0];
    let result_seqs = fixture.append(&[SessionEvent::ToolResult {
        call_id,
        outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
            text: "ok".to_owned(),
        }),
        duration: Duration::ZERO,
    }]);
    let last_seq = result_seqs[0];
    let events = fixture.events();
    let chars = compute_block_chars(&events, first_seq, last_seq, block_id);
    fixture.append(&[SessionEvent::BlockCompleted {
        block_id,
        first_seq,
        last_seq,
        chars,
        tool_results: 1,
        tools: BTreeMap::new(),
        preview: "preview".to_owned(),
    }]);
    block_id
}

fn block_seqs(events: &[EventEnvelope], block_id: BlockId) -> Vec<Seq> {
    let record = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::BlockCompleted {
                block_id: id,
                first_seq,
                last_seq,
                ..
            } if *id == block_id => Some((*first_seq, *last_seq)),
            _ => None,
        })
        .unwrap();
    (record.0.0..=record.1.0).map(Seq).collect()
}

struct SummaryRow {
    block_range: BlockRange,
    anchor_seq: Seq,
    shadowed_seqs: Vec<Seq>,
    text: String,
    chars: u64,
    chars_freed: Option<u64>,
}

fn summaries(events: &[EventEnvelope]) -> Vec<SummaryRow> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionSummary {
                block_range,
                anchor_seq,
                shadowed_seqs,
                text,
                chars,
                chars_freed,
                ..
            } => Some(SummaryRow {
                block_range: *block_range,
                anchor_seq: *anchor_seq,
                shadowed_seqs: shadowed_seqs.clone(),
                text: text.clone(),
                chars: *chars,
                chars_freed: *chars_freed,
            }),
            _ => None,
        })
        .collect()
}

fn last_end_status(events: &[EventEnvelope]) -> Option<CompactionStatus> {
    events.iter().rev().find_map(|env| match &env.event {
        SessionEvent::CompactionEnd { status, .. } => Some(status.clone()),
        _ => None,
    })
}

fn range(from: u64, to: u64) -> BlockRange {
    BlockRange::new(BlockId::new(from), BlockId::new(to)).unwrap()
}

#[tokio::test]
async fn threshold_retains_exact_char_budget_and_requests_seven_section_summary() {
    let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let turn = start_turn(&fixture, "work");
    for _ in 0..5 {
        tool_block(&fixture, turn);
    }
    let before = fixture.projection(Some(turn));
    assert_eq!(
        before
            .live_blocks
            .iter()
            .map(|block| block.chars)
            .collect::<Vec<_>>(),
        vec![99, 99, 99, 99, 99]
    );
    push_summary(&fixture, "resp_1", "S1");

    let plan = fixture
        .driver()
        .run(CompactionTrigger::Threshold, Some(turn))
        .await
        .unwrap();
    assert_eq!(plan.trigger, CompactionTrigger::Threshold);
    assert!(plan.replaced_head);
    assert!(plan.chain_reset);

    let events = fixture.events();
    let summaries = summaries(&events);
    assert_eq!(summaries.len(), 1);
    let row = &summaries[0];
    assert_eq!(row.block_range, range(0, 3));
    let mut expected_shadowed: Vec<Seq> = Vec::new();
    for id in 0..4 {
        expected_shadowed.extend(block_seqs(&events, BlockId::new(id)));
    }
    expected_shadowed.sort();
    assert_eq!(row.anchor_seq, expected_shadowed[0]);
    assert_eq!(row.shadowed_seqs, expected_shadowed);
    assert_eq!(row.text, "S1");
    assert_eq!(row.chars, 2);
    assert_eq!(row.chars_freed, Some(394));
    assert_eq!(last_end_status(&events), Some(CompactionStatus::Ok));

    let after = fixture.projection(Some(turn));
    assert_eq!(
        after
            .live_blocks
            .iter()
            .map(|block| block.block_id)
            .collect::<Vec<_>>(),
        vec![BlockId::new(4)]
    );
    assert_eq!(after.live_summaries.len(), 1);
    assert_eq!(after.live_summaries[0].block_range, range(0, 3));
    assert_eq!(after.live_summaries[0].chars, 2);
    assert_eq!(after.last_input_tokens, None);

    let captured = fixture.server.captured_requests();
    assert_eq!(captured.len(), 1);
    let body = captured[0].json().unwrap();
    assert!(body.get("tools").is_none());
    assert_eq!(body["parallel_tool_calls"], json!(false));
    assert_eq!(body["store"], json!(false));
    assert_eq!(body["max_output_tokens"], json!(64_000));
    let instructions = body["instructions"].as_str().unwrap();
    for section in [
        "## Goal",
        "## Constraints & Preferences",
        "## Progress",
        "## Outstanding Work",
        "## Key Decisions",
        "## Next Steps",
        "## Critical Context",
    ] {
        assert!(instructions.contains(section), "missing section {section}");
    }
    let serialized = serde_json::to_string(&body).unwrap();
    assert!(serialized.contains("aaaa"));
    assert!(serialized.contains("[tool result"));
    assert!(!serialized.contains("image_url"));
    assert!(!serialized.contains("input_image"));
    assert!(!serialized.contains("data:image"));
}

#[tokio::test]
async fn overflow_uses_exact_char_budget_even_with_overestimated_window() {
    let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let turn = start_turn(&fixture, "work");
    for _ in 0..5 {
        tool_block(&fixture, turn);
    }
    push_summary(&fixture, "resp_overflow", "S1");

    let plan = fixture
        .driver()
        .run(CompactionTrigger::Overflow, Some(turn))
        .await
        .unwrap();
    assert_eq!(plan.trigger, CompactionTrigger::Overflow);
    let events = fixture.events();
    let summaries = summaries(&events);
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].block_range, range(0, 3));
    let after = fixture.projection(Some(turn));
    assert_eq!(
        after
            .live_blocks
            .iter()
            .map(|block| block.block_id)
            .collect::<Vec<_>>(),
        vec![BlockId::new(4)]
    );
}

#[tokio::test]
async fn manual_complete_while_idle_retains_newest_block_and_current_prompt() {
    let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let first = start_turn(&fixture, "first prompt");
    tool_block(&fixture, first);
    tool_block(&fixture, first);
    end_turn(&fixture, first);
    let second = start_turn(&fixture, "second prompt");
    tool_block(&fixture, second);
    tool_block(&fixture, second);
    end_turn(&fixture, second);
    let before = fixture.projection(None);
    let protected = before.protected_user_seq.unwrap();
    let first_user_seq = fixture
        .events()
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::UserMessage { .. } => Some(env.seq),
            _ => None,
        })
        .unwrap();
    push_summary(&fixture, "resp_span_1", "S1");
    push_summary(&fixture, "resp_span_2", "S2");

    let plan = fixture
        .driver()
        .run(CompactionTrigger::ManualComplete, None)
        .await
        .unwrap();
    assert!(plan.replaced_head);
    let events = fixture.events();
    let summaries = summaries(&events);
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0].block_range, range(0, 1));
    assert_eq!(summaries[0].anchor_seq, first_user_seq);
    assert!(summaries[0].shadowed_seqs.contains(&first_user_seq));
    assert_eq!(summaries[0].text, "S1");
    assert_eq!(summaries[1].block_range, range(2, 2));
    assert_eq!(summaries[1].text, "S2");
    for row in &summaries {
        assert!(!row.shadowed_seqs.contains(&protected));
    }

    let after = fixture.projection(None);
    assert_eq!(
        after
            .live_blocks
            .iter()
            .map(|block| block.block_id)
            .collect::<Vec<_>>(),
        vec![BlockId::new(3)]
    );
    assert_eq!(after.live_summaries.len(), 2);
    let order: Vec<&str> = after
        .items
        .iter()
        .map(|item| match item {
            HistoryItem::CompactedSummary { .. } => "summary",
            HistoryItem::User { .. } => "user",
            _ => "other",
        })
        .collect();
    assert_eq!(order, vec!["summary", "user", "summary", "other", "other"]);
    let captured = fixture.server.captured_requests();
    assert_eq!(captured.len(), 2);
    let first_body = serde_json::to_string(&captured[0].json().unwrap()).unwrap();
    assert!(first_body.contains("first prompt"));
    assert!(!first_body.contains("second prompt"));
    let second_body = serde_json::to_string(&captured[1].json().unwrap()).unwrap();
    assert!(!second_body.contains("second prompt"));
}

#[tokio::test]
async fn complete_compaction_subsumes_live_summary_without_splitting_it() {
    let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let turn = start_turn(&fixture, "work");
    for _ in 0..4 {
        tool_block(&fixture, turn);
    }
    let events = fixture.events();
    let b0 = block_seqs(&events, BlockId::new(0));
    let b1 = block_seqs(&events, BlockId::new(1));
    let mut shadowed = b0.clone();
    shadowed.extend(b1.iter().copied());
    shadowed.sort();
    let setup_id = CompactionId::from_u128(9_001);
    fixture.append(&[
        SessionEvent::CompactionStart {
            compaction_id: setup_id,
            trigger: CompactionTrigger::ModelBlocks,
        },
        SessionEvent::CompactionSummary {
            compaction_id: setup_id,
            block_range: range(0, 1),
            anchor_seq: b0[0],
            shadowed_seqs: shadowed,
            text: "OLD_SUMMARY".to_owned(),
            chars: 11,
            chars_freed: None,
            model: None,
        },
        SessionEvent::CompactionEnd {
            compaction_id: setup_id,
            status: CompactionStatus::Ok,
        },
    ]);
    let before = fixture.projection(Some(turn));
    assert_eq!(before.live_summaries.len(), 1);
    assert_eq!(
        before
            .live_blocks
            .iter()
            .map(|block| block.block_id)
            .collect::<Vec<_>>(),
        vec![BlockId::new(2), BlockId::new(3)]
    );
    assert_eq!(
        before
            .compactable_units
            .iter()
            .map(unit_chars)
            .collect::<Vec<_>>(),
        vec![11, 99, 99]
    );
    let old_summary_event_seq = fixture
        .events()
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::CompactionSummary { compaction_id, .. } if *compaction_id == setup_id => {
                Some(env.seq)
            }
            _ => None,
        })
        .unwrap();
    push_summary(&fixture, "resp_merge", "NEW_SUMMARY");

    let plan = fixture
        .driver()
        .run(CompactionTrigger::Threshold, Some(turn))
        .await
        .unwrap();
    assert!(plan.replaced_head);
    let events = fixture.events();
    let summaries = summaries(&events);
    assert_eq!(summaries.len(), 2);
    let merged = &summaries[1];
    assert_eq!(merged.block_range, range(0, 2));
    assert_eq!(merged.anchor_seq, b0[0]);
    assert!(merged.shadowed_seqs.contains(&old_summary_event_seq));
    for seq in &b1 {
        assert!(merged.shadowed_seqs.contains(seq));
    }
    for seq in block_seqs(&events, BlockId::new(2)) {
        assert!(merged.shadowed_seqs.contains(&seq));
    }
    assert_eq!(merged.text, "NEW_SUMMARY");
    assert_eq!(merged.chars, 11);
    assert_eq!(merged.chars_freed, Some(99));

    let after = fixture.projection(Some(turn));
    assert_eq!(
        after
            .live_blocks
            .iter()
            .map(|block| block.block_id)
            .collect::<Vec<_>>(),
        vec![BlockId::new(3)]
    );
    assert_eq!(after.live_summaries.len(), 1);
    assert_eq!(after.live_summaries[0].block_range, range(0, 2));
}

#[tokio::test]
async fn non_shrinking_summary_appends_failed_end_and_changes_nothing() {
    let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let turn = start_turn(&fixture, "work");
    tool_block(&fixture, turn);
    tool_block(&fixture, turn);
    let before = fixture.events().len();
    push_summary(&fixture, "resp_big", &"x".repeat(150));

    let result = fixture
        .driver()
        .run(CompactionTrigger::ManualComplete, Some(turn))
        .await;
    assert!(matches!(
        result,
        Err(AgentError::Tool(ToolError::Compaction(
            CompactionError::SummaryNotSmaller { .. }
        )))
    ));
    let events = fixture.events();
    assert!(events.len() > before);
    assert!(matches!(
        last_end_status(&events),
        Some(CompactionStatus::Failed { .. })
    ));
    assert!(summaries(&events).is_empty());
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::CompactionSummarizer {
                usage: Some(usage),
                ..
            } if usage.input_tokens == 1000 && usage.output_tokens == 50
        )),
        "a rejected summary still records its summarizer usage"
    );
    let after = fixture.projection(Some(turn));
    assert_eq!(after.live_blocks.len(), 2);
    assert!(after.live_summaries.is_empty());
}

#[tokio::test]
async fn oversized_and_empty_summaries_append_failed_end() {
    let policy = CompactionPolicy {
        max_summary_chars: NonZeroU64::new(50).unwrap(),
        ..CompactionPolicy::default()
    };
    let fixture = TestFixture::new(None, policy).await;
    let turn = start_turn(&fixture, "work");
    tool_block(&fixture, turn);
    tool_block(&fixture, turn);
    push_summary(&fixture, "resp_oversized", &"x".repeat(60));
    let result = fixture
        .driver()
        .run(CompactionTrigger::ManualComplete, Some(turn))
        .await;
    assert!(matches!(
        result,
        Err(AgentError::Tool(ToolError::Compaction(
            CompactionError::SummaryTooLarge { .. }
        )))
    ));
    let events = fixture.events();
    assert!(matches!(
        last_end_status(&events),
        Some(CompactionStatus::Failed { .. })
    ));
    assert!(summaries(&events).is_empty());

    let empty_fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let empty_turn = start_turn(&empty_fixture, "work");
    tool_block(&empty_fixture, empty_turn);
    tool_block(&empty_fixture, empty_turn);
    push_summary(&empty_fixture, "resp_empty", "");
    let empty_result = empty_fixture
        .driver()
        .run(CompactionTrigger::ManualComplete, Some(empty_turn))
        .await;
    assert!(matches!(
        empty_result,
        Err(AgentError::Tool(ToolError::Compaction(
            CompactionError::InvalidRange { .. }
        )))
    ));
    let empty_events = empty_fixture.events();
    assert!(matches!(
        last_end_status(&empty_events),
        Some(CompactionStatus::Failed { .. })
    ));
    assert!(summaries(&empty_events).is_empty());
}

#[tokio::test]
async fn no_eligible_content_is_a_noop_with_no_events() {
    let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let turn = start_turn(&fixture, "work");
    tool_block(&fixture, turn);
    let before = fixture.events().len();
    let result = fixture
        .driver()
        .run(CompactionTrigger::ManualComplete, Some(turn))
        .await;
    assert!(matches!(
        result,
        Err(AgentError::Tool(ToolError::Compaction(
            CompactionError::Noop { .. }
        )))
    ));
    assert_eq!(fixture.events().len(), before);
    assert!(fixture.server.captured_requests().is_empty());

    let empty_fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let empty_turn = start_turn(&empty_fixture, "work");
    let empty_before = empty_fixture.events().len();
    let empty_result = empty_fixture
        .driver()
        .run(CompactionTrigger::ManualComplete, Some(empty_turn))
        .await;
    assert!(matches!(
        empty_result,
        Err(AgentError::Tool(ToolError::Compaction(
            CompactionError::Noop { .. }
        )))
    ));
    assert_eq!(empty_fixture.events().len(), empty_before);
}

#[tokio::test]
async fn stop_before_summarization_appends_cancelled_end_without_partial_spans() {
    let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let turn = start_turn(&fixture, "work");
    tool_block(&fixture, turn);
    tool_block(&fixture, turn);
    fixture.cancel.cancel();
    let result = fixture
        .driver()
        .run(CompactionTrigger::ManualComplete, Some(turn))
        .await;
    assert!(matches!(
        result,
        Err(AgentError::Tool(ToolError::Cancelled))
    ));
    let events = fixture.events();
    assert!(matches!(
        last_end_status(&events),
        Some(CompactionStatus::Cancelled)
    ));
    assert!(summaries(&events).is_empty());
    let after = fixture.projection(Some(turn));
    assert_eq!(after.live_blocks.len(), 2);
    assert!(after.live_summaries.is_empty());
}

#[tokio::test]
async fn stop_during_summarizer_stream_appends_cancelled_end() {
    let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let turn = start_turn(&fixture, "work");
    tool_block(&fixture, turn);
    tool_block(&fixture, turn);
    let mut response = MockResponse::sse(&responses_sse("resp_slow", "S1"));
    response.chunk_delay = Duration::from_millis(200);
    fixture.server.push("/v1/responses", response);
    let driver = fixture.driver();
    let run = driver.run(CompactionTrigger::ManualComplete, Some(turn));
    let cancel_task = async {
        loop {
            if !fixture.server.captured_requests().is_empty() {
                fixture.cancel.cancel();
                break;
            }
            tokio::task::yield_now().await;
        }
    };
    let (result, ()) = tokio::join!(run, cancel_task);
    assert!(matches!(
        result,
        Err(AgentError::Tool(ToolError::Cancelled))
    ));
    let events = fixture.events();
    assert!(matches!(
        last_end_status(&events),
        Some(CompactionStatus::Cancelled)
    ));
    assert!(summaries(&events).is_empty());
    assert!(
        events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::CompactionSummarizer { .. })),
        "a cancelled summarizer call still records its audit event"
    );
    let after = fixture.projection(Some(turn));
    assert_eq!(after.live_blocks.len(), 2);
    assert!(after.live_summaries.is_empty());
}

#[tokio::test]
async fn complete_compaction_records_summarizer_usage_and_duration() {
    let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let turn = start_turn(&fixture, "work");
    for _ in 0..5 {
        tool_block(&fixture, turn);
    }
    let mut response = MockResponse::sse(&responses_sse("resp_usage", "S1"));
    response.chunk_delay = Duration::from_millis(5);
    fixture.server.push("/v1/responses", response);

    let plan = fixture
        .driver()
        .run(CompactionTrigger::Threshold, Some(turn))
        .await
        .unwrap();
    assert_eq!(plan.trigger, CompactionTrigger::Threshold);
    let events = fixture.events();
    let summarizer = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::CompactionSummarizer {
                block_range,
                usage,
                duration,
                ..
            } => Some((*block_range, *usage, *duration)),
            _ => None,
        })
        .expect("summarizer audit event");
    assert_eq!(summarizer.0, range(0, 3));
    assert_eq!(
        summarizer.1,
        Some(UsageStats {
            input_tokens: 1000,
            output_tokens: 50,
            reasoning_tokens: None,
            cached_input_tokens: None,
        })
    );
    assert!(summarizer.2 >= Duration::from_millis(5));
    let summary_index = events
        .iter()
        .position(|env| matches!(env.event, SessionEvent::CompactionSummary { .. }))
        .unwrap();
    let summarizer_index = events
        .iter()
        .position(|env| matches!(env.event, SessionEvent::CompactionSummarizer { .. }))
        .unwrap();
    let end_index = events
        .iter()
        .position(|env| matches!(env.event, SessionEvent::CompactionEnd { .. }))
        .unwrap();
    assert!(summary_index < summarizer_index && summarizer_index < end_index);
}

#[tokio::test]
async fn complete_compaction_invalidates_usage_and_requests_chain_reset() {
    let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
    let turn = start_turn(&fixture, "work");
    for _ in 0..3 {
        tool_block(&fixture, turn);
    }
    let req = request_id();
    fixture.append(&[
        SessionEvent::RequestHeader {
            request_id: req,
            turn_id: turn,
            step_id: step_id(),
            origin: fixture.origin.clone(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: None,
                },
            },
            reasoning: None,
            prompt_cache_key: None,
        },
        SessionEvent::ResponseChain {
            chain_id: ChainId::from_u128(77),
            response_id: ResponseId::try_new("resp_chain".to_owned()).unwrap(),
            provider: fixture.origin.provider.clone(),
            model: fixture.origin.model.clone(),
            api: ApiProtocol::Responses,
            request_id: req,
        },
        SessionEvent::Usage {
            request_id: req,
            attempt: NonZeroU32::MIN,
            input_tokens: 500_000,
            output_tokens: 10,
            reasoning_tokens: None,
            cached_input_tokens: None,
        },
    ]);
    let before = fixture.projection(Some(turn));
    assert_eq!(before.last_input_tokens, Some(500_000));
    assert!(before.chain_tip.is_some());
    assert_eq!(before.chain_reset_needed, None);
    push_summary(&fixture, "resp_reset", "S1");

    let plan = fixture
        .driver()
        .run(CompactionTrigger::Threshold, Some(turn))
        .await
        .unwrap();
    assert!(plan.chain_reset);
    let after = fixture.projection(Some(turn));
    assert_eq!(after.last_input_tokens, None);
    assert_eq!(after.chain_reset_needed, Some(ChainResetReason::Compaction));
}

#[tokio::test]
async fn complete_compaction_folds_old_images_and_refreshes_agents_md() {
    let fixture = TestFixture::new(Some("AGENTS v1"), CompactionPolicy::default()).await;
    let initial = {
        let mut prompt = fixture.prompt.lock().unwrap();
        prompt.initial_events()
    };
    fixture.append(&initial);
    let first = start_turn_with_image(&fixture, "old turn", "old.png");
    tool_block(&fixture, first);
    tool_block(&fixture, first);
    end_turn(&fixture, first);
    let second = start_turn_with_image(&fixture, "new turn", "new.png");
    tool_block(&fixture, second);
    end_turn(&fixture, second);
    let snapshot_before = fixture
        .events()
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::InstructionsSnapshot { .. }))
        .count();
    std::fs::write(fixture.workspace.join("AGENTS.md"), "AGENTS v2").unwrap();
    push_summary(&fixture, "resp_images", "S1");

    let plan = fixture
        .driver()
        .run(CompactionTrigger::ManualComplete, None)
        .await
        .unwrap();
    assert!(plan.replaced_head);
    let events = fixture.events();
    let end_index = events
        .iter()
        .position(|env| matches!(env.event, SessionEvent::CompactionEnd { .. }))
        .unwrap();
    let snapshots: Vec<&EventEnvelope> = events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::InstructionsSnapshot { .. }))
        .collect();
    assert_eq!(snapshots.len(), snapshot_before + 1);
    let refreshed = snapshots.last().unwrap();
    assert!(refreshed.seq.0 > events[end_index].seq.0);
    let SessionEvent::InstructionsSnapshot { text, .. } = &refreshed.event else {
        panic!("expected instructions/snapshot");
    };
    assert!(text.contains("AGENTS v2"));

    let after = fixture.projection(None);
    assert_eq!(after.live_blocks.len(), 1);
    assert_eq!(after.live_summaries.len(), 1);
    assert_eq!(after.images.count, 1);
    let instructions = after.instructions_snapshot.unwrap();
    assert!(instructions.text.contains("AGENTS v2"));

    let captured = fixture.server.captured_requests();
    assert_eq!(captured.len(), 1);
    let body = serde_json::to_string(&captured[0].json().unwrap()).unwrap();
    assert!(body.contains("[image: old.png"));
    assert!(!body.contains("[image: new.png"));
    assert!(!body.contains("image_url"));
    assert!(!body.contains("input_image"));
    assert!(!body.contains("data:image"));
}

#[tokio::test]
async fn noop_complete_compaction_does_not_refresh_agents_md() {
    let fixture = TestFixture::new(Some("AGENTS v1"), CompactionPolicy::default()).await;
    let initial = {
        let mut prompt = fixture.prompt.lock().unwrap();
        prompt.initial_events()
    };
    fixture.append(&initial);
    let turn = start_turn(&fixture, "work");
    tool_block(&fixture, turn);
    std::fs::write(fixture.workspace.join("AGENTS.md"), "AGENTS v2").unwrap();
    let before = fixture.events().len();
    let result = fixture
        .driver()
        .run(CompactionTrigger::ManualComplete, Some(turn))
        .await;
    assert!(matches!(
        result,
        Err(AgentError::Tool(ToolError::Compaction(
            CompactionError::Noop { .. }
        )))
    ));
    assert_eq!(fixture.events().len(), before);
}

#[tokio::test]
async fn complete_compaction_appends_warnings_after_snapshot() {
    let fixture = TestFixture::new(Some("AGENTS v1"), CompactionPolicy::default()).await;
    let initial = {
        let mut prompt = fixture.prompt.lock().unwrap();
        prompt.initial_events()
    };
    fixture.append(&initial);
    let turn = start_turn(&fixture, "work");
    tool_block(&fixture, turn);
    tool_block(&fixture, turn);
    end_turn(&fixture, turn);
    let project_path = fixture.workspace.join("AGENTS.md");
    let truncated = format!("AGENTS v2\n{}", "line\n".repeat(20_000));
    std::fs::write(&project_path, &truncated).unwrap();
    push_summary(&fixture, "resp_warn", "S1");

    let plan = fixture
        .driver()
        .run(CompactionTrigger::ManualComplete, None)
        .await
        .unwrap();
    assert!(plan.replaced_head);
    let events = fixture.events();
    let end_seq = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            } => Some(env.seq),
            _ => None,
        })
        .unwrap();
    let snapshot_index = events
        .iter()
        .position(|env| {
            matches!(
                &env.event,
                SessionEvent::InstructionsSnapshot { text, .. }
                    if text.contains("AGENTS v2")
            )
        })
        .unwrap();
    let diagnostic_index = events
        .iter()
        .position(|env| {
            matches!(
                &env.event,
                SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    DiagnosticWarning::AgentsMdTruncated { file, .. }
                )) if *file == project_path
            )
        })
        .unwrap();
    assert!(end_seq.0 < events[snapshot_index].seq.0);
    assert!(events[snapshot_index].seq.0 < events[diagnostic_index].seq.0);
    assert_eq!(diagnostic_index, events.len() - 1);
}

#[tokio::test]
async fn failed_complete_compaction_does_not_refresh_or_emit_warnings() {
    let fixture = TestFixture::new(Some("AGENTS v1"), CompactionPolicy::default()).await;
    let initial = {
        let mut prompt = fixture.prompt.lock().unwrap();
        prompt.initial_events()
    };
    fixture.append(&initial);
    let turn = start_turn(&fixture, "work");
    tool_block(&fixture, turn);
    tool_block(&fixture, turn);
    end_turn(&fixture, turn);
    std::fs::write(
        fixture.workspace.join("AGENTS.md"),
        format!("AGENTS v2\n{}", "line\n".repeat(20_000)),
    )
    .unwrap();
    push_summary(&fixture, "resp_fail", &"x".repeat(200));

    let result = fixture
        .driver()
        .run(CompactionTrigger::ManualComplete, None)
        .await;
    assert!(matches!(
        result,
        Err(AgentError::Tool(ToolError::Compaction(_)))
    ));
    let events = fixture.events();
    assert!(matches!(
        last_end_status(&events),
        Some(CompactionStatus::Failed { .. })
    ));
    assert!(!events.iter().any(|env| matches!(
        &env.event,
        SessionEvent::InstructionsSnapshot { text, .. } if text.contains("AGENTS v2")
    )));
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::Diagnostic(_)))
    );
    assert!(
        fixture
            .prompt
            .lock()
            .unwrap()
            .take_pending_warnings()
            .is_empty()
    );
}

#[test]
fn complete_span_excludes_compaction_events_emitted_inside_selected_block() {
    let ts: jiff::Timestamp = "2026-01-02T03:04:05.006Z".parse().unwrap();
    let t1 = turn_id();
    let cid1 = CompactionId::from_u128(9_100);
    let s1 = step_id();
    let s2 = step_id();
    let events = vec![
        EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id: t1 }),
        EventEnvelope::new(
            Seq(1),
            ts,
            SessionEvent::UserMessage {
                turn_id: t1,
                content: vec![harutal_core::content::UserContentPart::Text {
                    text: "prompt".to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(2),
            ts,
            SessionEvent::AssistantMessage {
                turn_id: t1,
                step_id: s1,
                content: vec![harutal_core::content::AssistantPart::Text {
                    text: "b0".to_owned(),
                }],
                finish_reason: Some(FinishReason::Stop),
                provider_items: Vec::new(),
            },
        ),
        EventEnvelope::new(
            Seq(3),
            ts,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(2),
                last_seq: Seq(2),
                chars: 2,
                tool_results: 0,
                tools: std::collections::BTreeMap::new(),
                preview: "b0".to_owned(),
            },
        ),
        EventEnvelope::new(
            Seq(4),
            ts,
            SessionEvent::AssistantMessage {
                turn_id: t1,
                step_id: s2,
                content: vec![harutal_core::content::AssistantPart::Text {
                    text: "compacting b0".to_owned(),
                }],
                finish_reason: Some(FinishReason::ToolCalls),
                provider_items: Vec::new(),
            },
        ),
        EventEnvelope::new(
            Seq(5),
            ts,
            SessionEvent::CompactionStart {
                compaction_id: cid1,
                trigger: CompactionTrigger::ModelBlocks,
            },
        ),
        EventEnvelope::new(
            Seq(6),
            ts,
            SessionEvent::CompactionSummary {
                compaction_id: cid1,
                block_range: BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap(),
                anchor_seq: Seq(2),
                shadowed_seqs: vec![Seq(2)],
                text: "S0".to_owned(),
                chars: 2,
                chars_freed: Some(1),
                model: None,
            },
        ),
        EventEnvelope::new(
            Seq(7),
            ts,
            SessionEvent::CompactionEnd {
                compaction_id: cid1,
                status: CompactionStatus::Ok,
            },
        ),
        EventEnvelope::new(
            Seq(8),
            ts,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(1),
                first_seq: Seq(4),
                last_seq: Seq(7),
                chars: 13,
                tool_results: 0,
                tools: std::collections::BTreeMap::new(),
                preview: "b1".to_owned(),
            },
        ),
    ];
    let origin = harutal_core::content::OriginIdentity {
        provider: harutal_core::ids::ProviderId::try_new("test".to_owned()).unwrap(),
        base_url: harutal_core::ids::BaseUrl::parse("http://localhost").unwrap(),
        model: harutal_core::ids::ModelId::try_new("test".to_owned()).unwrap(),
        api: harutal_core::ids::ApiProtocol::ChatCompletions,
        prompt_sha256: harutal_core::ids::Sha256Digest::from_bytes(b""),
        sdk_sha256: harutal_core::ids::Sha256Digest::from_bytes(b""),
    };
    let history = ProjectionEngine::derive_model_history(&events, &origin, None);
    let compaction = crate::compaction::validate::derive_active_compaction_map(&events);
    let b1 = history
        .live_blocks
        .iter()
        .find(|b| b.block_id == BlockId::new(1))
        .unwrap()
        .clone();
    let span = super::build_complete_span(
        &events,
        &history,
        &compaction,
        &[b1],
        &[],
        Some(Seq(2)),
        Seq(8),
    )
    .unwrap();
    assert!(!span.shadowed_seqs.contains(&Seq(5)));
    assert!(!span.shadowed_seqs.contains(&Seq(6)));
    assert!(!span.shadowed_seqs.contains(&Seq(7)));
    assert!(span.shadowed_seqs.contains(&Seq(4)));
}
