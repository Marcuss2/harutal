//! Unit tests for `view_model`.

use harutal_config::credentials::CredentialRef;
use harutal_config::schema::{
    AgentConfig, CompactionConfig, LimitsConfig, ModelConfig, PermissionsConfig, ProviderConfig,
};
use harutal_core::compaction::{CompactableAggregate, ImageAggregate, SummaryAggregate};
use harutal_core::content::{AssistantPart, OriginIdentity, UserContentPart};
use harutal_core::events::{
    CompactionTrigger, OutputStream, ProgramOutcome, ToolCallPayload, ToolOutcome,
    ToolResultPayload,
};
use harutal_core::ids::{
    BaseUrl, ChainId, CompactionId, ModelId, ProviderId, ReasoningLevel, ResponseId, Sha256Digest,
};
use harutal_core::llm::{
    ProviderErrorKind, ReasoningCapability, RequestProtocol, ResponsesRequestState,
};
use harutal_core::policy::ApprovalDecision;
use harutal_core::tools::{RunCodeArgs, ShellExecArgs};
use harutal_store::projection::SessionSummaryMessage;

use super::*;

const TS: &str = "2026-01-02T03:04:05.006Z";
const SESSION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11";
const SESSION2_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c21";
const TURN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12";
const STEP_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c13";
const REQUEST_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c14";
const APPROVAL_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c15";
const COMPACTION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c16";
const CHAIN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c17";
const OTHER_STEP_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c23";

fn ts() -> Timestamp {
    TS.parse().unwrap()
}

fn session_id() -> SessionId {
    SESSION_ID.parse().unwrap()
}

fn session2_id() -> SessionId {
    SESSION2_ID.parse().unwrap()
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

fn provider_id() -> ProviderId {
    ProviderId::try_new("deepseek".to_owned()).unwrap()
}

fn model_id() -> ModelId {
    ModelId::try_new("deepseek-v4".to_owned()).unwrap()
}

fn workspace() -> PathBuf {
    PathBuf::from("/tmp/workspace")
}

fn env(seq: u64, event: SessionEvent) -> EventEnvelope {
    EventEnvelope::new(Seq(seq), ts(), event)
}

fn turn_start() -> SessionEvent {
    SessionEvent::TurnStart { turn_id: turn_id() }
}

fn turn_end(reason: TurnEndReason) -> SessionEvent {
    SessionEvent::TurnEnd {
        turn_id: turn_id(),
        reason,
    }
}

fn user_message() -> SessionEvent {
    SessionEvent::UserMessage {
        turn_id: turn_id(),
        content: vec![UserContentPart::Text {
            text: "hello".to_owned(),
        }],
    }
}

fn assistant_message() -> SessionEvent {
    SessionEvent::AssistantMessage {
        turn_id: turn_id(),
        step_id: step_id(),
        content: vec![
            AssistantPart::Reasoning {
                text: "why".to_owned(),
            },
            AssistantPart::Text {
                text: "answer".to_owned(),
            },
        ],
        provider_items: Vec::new(),
        finish_reason: None,
    }
}

fn shell_call() -> HostToolCall {
    HostToolCall::ShellExec(ShellExecArgs {
        command: "ls -la".to_owned(),
        cwd: Some("/tmp/workspace".to_owned()),
        timeout_ms: None,
    })
}

fn approval_requested() -> SessionEvent {
    SessionEvent::ApprovalRequested {
        approval_id: approval_id(),
        call_id: call_id("call-1"),
        call: shell_call(),
        grant_key: SessionGrantKey::shell_exec("ls -la", "/tmp/workspace"),
        reason: Some("shell requires approval".to_owned()),
    }
}

fn provider_error() -> ProviderErrorSummary {
    ProviderErrorSummary {
        kind: ProviderErrorKind::RateLimit { retry_after: None },
        message: "rate limited".to_owned(),
        status_code: Some(429),
        provider_request_id: None,
    }
}

fn retry_event(attempt: u32) -> SessionEvent {
    SessionEvent::RequestRetry {
        request_id: request_id(),
        attempt: NonZeroU32::new(attempt).unwrap(),
        max_attempts: NonZeroU32::new(3).unwrap(),
        delay: Duration::from_secs(4),
        error: provider_error(),
    }
}

fn request_attempt(attempt: u32) -> SessionEvent {
    SessionEvent::RequestAttempt {
        request_id: request_id(),
        attempt: NonZeroU32::new(attempt).unwrap(),
        max_attempts: NonZeroU32::new(3).unwrap(),
        provider: provider_id(),
        model: model_id(),
        api: ApiProtocol::Responses,
        reasoning: None,
    }
}

fn usage_event(tokens: u64) -> SessionEvent {
    SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::new(1).unwrap(),
        input_tokens: tokens,
        output_tokens: 10,
        reasoning_tokens: None,
        cached_input_tokens: None,
    }
}

fn usage_with_cache(input_tokens: u64, cached_input_tokens: Option<u64>) -> SessionEvent {
    SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::new(1).unwrap(),
        input_tokens,
        output_tokens: 10,
        reasoning_tokens: None,
        cached_input_tokens,
    }
}

fn reminder_event(tier: ReminderTier) -> SessionEvent {
    SessionEvent::CompactionReminder {
        tier,
        message: "compact".to_owned(),
        input_tokens: 350_000,
        effective_input_tokens: 869_952,
        images: ImageAggregate::default(),
        compactable: CompactableAggregate::default(),
        summaries: SummaryAggregate::default(),
        memory: None,
    }
}

fn compaction_start() -> SessionEvent {
    SessionEvent::CompactionStart {
        compaction_id: compaction_id(),
        trigger: CompactionTrigger::ManualComplete,
    }
}

fn compaction_end(status: CompactionStatus) -> SessionEvent {
    SessionEvent::CompactionEnd {
        compaction_id: compaction_id(),
        status,
    }
}

fn instructions_snapshot() -> SessionEvent {
    SessionEvent::InstructionsSnapshot {
        sha256: Sha256Digest::from_bytes(b"instructions"),
        files: vec![
            PathBuf::from("/tmp/workspace/AGENTS.md"),
            PathBuf::from("/tmp/workspace/AGENTS.local.md"),
        ],
        text: "project guidance".to_owned(),
    }
}

fn chain_event() -> SessionEvent {
    SessionEvent::ResponseChain {
        chain_id: chain_id(),
        response_id: ResponseId::try_new("resp_1".to_owned()).unwrap(),
        provider: provider_id(),
        model: model_id(),
        api: ApiProtocol::Responses,
        request_id: request_id(),
    }
}

fn request_header() -> SessionEvent {
    SessionEvent::RequestHeader {
        request_id: request_id(),
        turn_id: turn_id(),
        step_id: step_id(),
        origin: OriginIdentity {
            provider: provider_id(),
            base_url: BaseUrl::parse("https://api.deepseek.com/v1").unwrap(),
            model: model_id(),
            api: ApiProtocol::Responses,
            prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
            sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
        },
        protocol: RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: None,
            },
        },
        reasoning: None,
        prompt_cache_key: None,
    }
}

fn block_completed(id: BlockId) -> SessionEvent {
    let mut tools = BTreeMap::new();
    tools.insert(ToolName::try_new("shell.exec".to_owned()).unwrap(), 1);
    SessionEvent::BlockCompleted {
        block_id: id,
        first_seq: Seq(0),
        last_seq: Seq(4),
        chars: 42,
        tool_results: 1,
        tools,
        preview: "ran ls".to_owned(),
    }
}

fn list_item(session_id: SessionId, updated_seconds: i64) -> SessionListItem {
    SessionListItem {
        session_id,
        workspace: workspace(),
        created_at: ts(),
        updated_at: Timestamp::from_second(updated_seconds).unwrap(),
        preview: None,
        preview_role: None,
        title: None,
        running: false,
        lineage: None,
    }
}

fn full_turn_events() -> Vec<EventEnvelope> {
    vec![
        env(0, turn_start()),
        env(1, user_message()),
        env(2, request_attempt(1)),
        env(3, retry_event(1)),
        env(4, request_attempt(2)),
        env(5, usage_event(350_000)),
        env(6, assistant_message()),
        env(
            7,
            SessionEvent::ToolCall {
                call_id: call_id("call-1"),
                turn_id: turn_id(),
                step_id: step_id(),
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: "print(1)".to_owned(),
                    timeout: None,
                }),
            },
        ),
        env(
            8,
            SessionEvent::ProgramStart {
                call_id: call_id("call-1"),
                code: "print(1)".to_owned(),
                timeout: Duration::from_secs(30),
            },
        ),
        env(
            9,
            SessionEvent::ProgramOutput {
                call_id: call_id("call-1"),
                stream: OutputStream::Stdout,
                text: "1".to_owned(),
            },
        ),
        env(
            10,
            SessionEvent::ProgramEnd {
                call_id: call_id("call-1"),
                outcome: ProgramOutcome::Ok { value: None },
                duration: Duration::from_millis(5),
            },
        ),
        env(
            11,
            SessionEvent::ToolResult {
                call_id: call_id("call-1"),
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                    text: "1".to_owned(),
                }),
                duration: Duration::from_millis(5),
            },
        ),
        env(12, block_completed(BlockId::new(0))),
        env(13, approval_requested()),
        env(
            14,
            SessionEvent::ApprovalDecided {
                approval_id: approval_id(),
                decision: ApprovalDecision::Once,
                decided_by: harutal_core::events::ApprovalActor::User,
            },
        ),
        env(15, turn_end(TurnEndReason::Complete)),
    ]
}

fn test_config(stateful: bool) -> ConfigV1 {
    let provider = provider_id();
    let model = model_id();
    let mut models = BTreeMap::new();
    models.insert(
        model.clone(),
        ModelConfig {
            context_window: Some(NonZeroU64::new(1_000_000).unwrap()),
            image_input: Some(true),
            reasoning: Some(
                ReasoningCapability::supported(
                    vec![ReasoningLevel::try_new("high".to_owned()).unwrap()],
                    None,
                )
                .unwrap(),
            ),
            ..ModelConfig::default()
        },
    );
    let mut providers = BTreeMap::new();
    providers.insert(
        provider.clone(),
        ProviderConfig {
            display_name: "DeepSeek".to_owned(),
            base_url: BaseUrl::parse("https://api.deepseek.com/v1").unwrap(),
            api: ApiProtocol::Responses,
            response_state: if stateful {
                ResponseState::Stateful
            } else {
                ResponseState::Stateless
            },
            credential: CredentialRef::parse("credential:canary-secret").unwrap(),
            timeout_ms: 600_000,
            max_retries: 3,
            prompt_cache_key: false,
            models,
        },
    );
    ConfigV1 {
        version: 1,
        agent: AgentConfig {
            provider,
            model: Some(model),
            reasoning: Some(ReasoningLevel::try_new("high".to_owned()).unwrap()),
            system_prompt: "test".to_owned(),
            output_limit_tokens: NonZeroU64::new(128_000).unwrap(),
            max_steps_per_turn: NonZeroU32::new(100).unwrap(),
            subagents_enabled: true,
            ast_tools_enabled: true,
            subagent_provider: None,
            subagent_model: None,
            subagent_reasoning: None,
        },
        permissions: PermissionsConfig {
            mode: PermissionMode::DangerFullAccess,
        },
        compaction: CompactionConfig::default(),
        limits: LimitsConfig::default(),
        session_memory: Default::default(),
        daemon: Default::default(),
        skills: Default::default(),
        providers,
    }
}

#[test]
fn status_labels_and_activity_flags() {
    assert_eq!(SessionUiStatus::Idle.label(), "idle");
    assert_eq!(SessionUiStatus::Streaming.label(), "streaming");
    assert_eq!(SessionUiStatus::Running.label(), "running");
    assert_eq!(
        SessionUiStatus::AwaitingApproval.label(),
        "awaiting approval"
    );
    assert_eq!(SessionUiStatus::Compacting.label(), "compacting");
    let retrying = SessionUiStatus::Retrying {
        attempt: NonZeroU32::new(2).unwrap(),
        max_attempts: NonZeroU32::new(3).unwrap(),
        delay: Duration::from_secs(4),
    };
    assert_eq!(retrying.label(), "retrying");
    assert!(!SessionUiStatus::Idle.is_active());
    assert!(retrying.is_active());
    assert!(SessionUiStatus::Streaming.is_streaming());
    assert!(!SessionUiStatus::Running.is_streaming());
}

#[test]
fn live_idle_running_streaming_running_idle_transitions() {
    let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
    assert_eq!(view.status, SessionUiStatus::Idle);
    assert!(view.is_empty());

    view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
    assert_eq!(view.status, SessionUiStatus::Running);

    view.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        turn_start(),
    )));
    view.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        user_message(),
    )));
    assert_eq!(view.status, SessionUiStatus::Running);

    view.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: step_id(),
        channel: StreamChannel::Text,
        text: "Hi".to_owned(),
    });
    assert_eq!(view.status, SessionUiStatus::Streaming);
    assert_eq!(view.provisional_text(), "Hi");
    view.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: step_id(),
        channel: StreamChannel::Text,
        text: "lo".to_owned(),
    });
    view.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: step_id(),
        channel: StreamChannel::Reasoning,
        text: "think".to_owned(),
    });
    assert_eq!(view.provisional_text(), "Hilo");
    assert_eq!(view.provisional_reasoning(), "think");
    assert!(!view.is_empty());

    view.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        assistant_message(),
    )));
    assert!(view.provisional_text().is_empty());
    assert!(view.provisional_reasoning().is_empty());
    assert_eq!(view.status, SessionUiStatus::Running);

    view.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        turn_end(TurnEndReason::Complete),
    )));
    assert_eq!(view.last_turn_end, Some(TurnEndReason::Complete));
    assert!(!view.interrupted);
    view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
    assert_eq!(view.status, SessionUiStatus::Idle);
}

#[test]
fn stream_delta_for_new_step_resets_provisional() {
    let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
    view.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: step_id(),
        channel: StreamChannel::Text,
        text: "old".to_owned(),
    });
    view.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: step_id(),
        channel: StreamChannel::Reasoning,
        text: "old reason".to_owned(),
    });
    let other_step: StepId = OTHER_STEP_ID.parse().unwrap();
    view.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: other_step,
        channel: StreamChannel::Text,
        text: "new".to_owned(),
    });
    assert_eq!(view.provisional_text(), "new");
    assert!(view.provisional_reasoning().is_empty());
    assert_eq!(view.status, SessionUiStatus::Streaming);
}

#[test]
fn stop_and_idle_discard_uncommitted_provisional() {
    let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
    view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
    view.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: step_id(),
        channel: StreamChannel::Text,
        text: "partial".to_owned(),
    });
    assert_eq!(view.status, SessionUiStatus::Streaming);
    view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
    assert!(view.provisional_text().is_empty());
    assert_eq!(view.status, SessionUiStatus::Idle);
}

#[test]
fn approval_state_from_projection_and_live_events() {
    let events = vec![
        env(0, turn_start()),
        env(1, user_message()),
        env(2, approval_requested()),
    ];
    let projected = SessionViewModel::from_events(session_id(), workspace(), &events);
    assert_eq!(projected.status, SessionUiStatus::AwaitingApproval);
    let pending = projected.pending_approval().unwrap();
    assert_eq!(pending.approval_id, Some(approval_id()));
    assert_eq!(pending.tool.as_ref(), "shell.exec");
    assert_eq!(pending.requested_seq, Some(Seq(2)));
    assert!(pending.is_actionable());
    assert_eq!(
        pending.grant_key.as_ref(),
        Some(&SessionGrantKey::shell_exec("ls -la", "/tmp/workspace"))
    );
    let prompt = pending.prompt();
    assert_eq!(prompt.tool.as_ref(), "shell.exec");
    assert_eq!(prompt.reason, "shell requires approval");

    let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
    live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        approval_requested(),
    )));
    assert_eq!(live.status, SessionUiStatus::AwaitingApproval);
    assert_eq!(
        live.pending_approval().unwrap().approval_id,
        Some(approval_id())
    );
    live.apply_ui_event(&UiEvent::ApprovalRequired {
        approval_id: approval_id(),
        prompt,
        child_session_id: None,
    });
    assert_eq!(
        live.pending_approval().unwrap().reason.as_deref(),
        Some("shell requires approval")
    );
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        SessionEvent::ApprovalDecided {
            approval_id: approval_id(),
            decision: ApprovalDecision::Deny,
            decided_by: harutal_core::events::ApprovalActor::User,
        },
    )));
    assert!(live.pending_approval().is_none());
    assert_eq!(live.status, SessionUiStatus::Running);

    let mut prompt_only = SessionViewModel::from_events(session_id(), workspace(), &[]);
    prompt_only.apply_ui_event(&UiEvent::ApprovalRequired {
        approval_id: approval_id(),
        prompt: ApprovalPrompt {
            tool: ToolName::try_new("shell.exec".to_owned()).unwrap(),
            call: shell_call(),
            reason: "needs approval".to_owned(),
        },
        child_session_id: None,
    });
    let pending = prompt_only.pending_approval().unwrap();
    // Since Wave 0 (ADR 0050), UiEvent::ApprovalRequired always carries the host-assigned ApprovalId.
    assert!(pending.is_actionable());
    assert_eq!(pending.approval_id, Some(approval_id()));
    assert_eq!(pending.reason.as_deref(), Some("needs approval"));
    assert_eq!(prompt_only.status, SessionUiStatus::AwaitingApproval);
    prompt_only.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        SessionEvent::ApprovalDecided {
            approval_id: approval_id(),
            decision: ApprovalDecision::Deny,
            decided_by: harutal_core::events::ApprovalActor::User,
        },
    )));
    assert!(prompt_only.pending_approval().is_none());
}

#[test]
fn approval_refresh_converges_with_replay() {
    let events = vec![
        env(0, turn_start()),
        env(1, user_message()),
        env(2, approval_requested()),
    ];
    let replay = SessionViewModel::from_events(session_id(), workspace(), &events);
    let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
    live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
    for envelope in &events {
        live.apply_ui_event(&UiEvent::EventAppended(envelope.clone()));
    }
    live.apply_events(&events);
    assert!(live.same_projected_state(&replay));
    assert_eq!(live.status, SessionUiStatus::AwaitingApproval);
}

#[test]
fn retry_state_enters_and_clears() {
    let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
    live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
    live.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: step_id(),
        channel: StreamChannel::Text,
        text: "partial".to_owned(),
    });
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        retry_event(2),
    )));
    assert_eq!(
        live.status,
        SessionUiStatus::Retrying {
            attempt: NonZeroU32::new(2).unwrap(),
            max_attempts: NonZeroU32::new(3).unwrap(),
            delay: Duration::from_secs(4),
        }
    );
    assert!(live.provisional_text().is_empty());
    let retry = live.retry.as_ref().unwrap();
    assert_eq!(retry.headline(), "Retrying request (2/3) in 4s");
    assert_eq!(retry.error.message, "rate limited");
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        request_attempt(2),
    )));
    assert!(live.retry.is_none());
    assert_eq!(live.status, SessionUiStatus::Running);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        retry_event(3),
    )));
    assert_eq!(live.status.label(), "retrying");
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        SessionEvent::RequestFailed {
            request_id: request_id(),
            turn_id: turn_id(),
            step_id: step_id(),
            attempts: NonZeroU32::new(3).unwrap(),
            error: provider_error(),
        },
    )));
    assert!(live.retry.is_none());
    assert_eq!(live.status, SessionUiStatus::Running);

    let events = vec![
        env(0, turn_start()),
        env(1, request_attempt(1)),
        env(2, retry_event(1)),
    ];
    let projected = SessionViewModel::from_events(session_id(), workspace(), &events);
    assert_eq!(projected.status.label(), "retrying");
    let retry = projected.retry.as_ref().unwrap();
    assert_eq!(retry.attempt.get(), 1);
    assert_eq!(retry.error.message, "rate limited");
}

#[test]
fn live_retry_scheduled_event_sets_retry_status_without_logging() {
    let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
    live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
    live.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: step_id(),
        channel: StreamChannel::Text,
        text: "partial".to_owned(),
    });
    live.apply_ui_event(&UiEvent::RetryScheduled {
        request_id: request_id(),
        attempt: NonZeroU32::new(2).unwrap(),
        max_attempts: NonZeroU32::new(3).unwrap(),
        delay: Duration::from_secs(4),
        error: provider_error(),
    });
    assert_eq!(
        live.status,
        SessionUiStatus::Retrying {
            attempt: NonZeroU32::new(2).unwrap(),
            max_attempts: NonZeroU32::new(3).unwrap(),
            delay: Duration::from_secs(4),
        }
    );
    assert!(live.provisional_text().is_empty());
    let retry = live.retry.as_ref().unwrap();
    assert_eq!(retry.headline(), "Retrying request (2/3) in 4s");
    assert_eq!(retry.error.message, "rate limited");
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        request_attempt(2),
    )));
    assert!(live.retry.is_none());
    assert_eq!(live.status, SessionUiStatus::Running);
}

#[test]
fn compacting_reminder_tier_and_unclosed_transaction() {
    let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        compaction_start(),
    )));
    assert_eq!(live.status, SessionUiStatus::Compacting);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        reminder_event(ReminderTier::Hard),
    )));
    assert_eq!(
        live.projection.context.active_reminder_tier,
        Some(ReminderTier::Hard)
    );
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        compaction_end(CompactionStatus::Ok),
    )));
    assert_eq!(live.projection.context.active_reminder_tier, None);
    assert_eq!(live.projection.context.last_input_tokens, None);
    assert_eq!(live.status, SessionUiStatus::Idle);

    live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Compacting));
    assert_eq!(live.status, SessionUiStatus::Compacting);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        compaction_start(),
    )));
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        compaction_end(CompactionStatus::Ok),
    )));
    assert_eq!(live.status, SessionUiStatus::Idle);
    live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
    assert_eq!(live.status, SessionUiStatus::Idle);

    let unclosed = vec![
        env(0, compaction_start()),
        env(1, reminder_event(ReminderTier::Soft)),
    ];
    let projected = SessionViewModel::from_events(session_id(), workspace(), &unclosed);
    assert_eq!(projected.status, SessionUiStatus::Compacting);
    assert_eq!(
        projected.projection.failed_compactions,
        vec![compaction_id()]
    );
    assert_eq!(
        projected.projection.context.active_reminder_tier,
        Some(ReminderTier::Soft)
    );
    let meter = projected.context_meter(&ContextBudget::default());
    assert!(!meter.full_compaction_enabled);
    assert_eq!(meter.status, SessionUiStatus::Compacting);
}

#[test]
fn auto_compaction_during_turn_returns_to_running() {
    let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
    view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
    view.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        compaction_start(),
    )));
    assert_eq!(view.status, SessionUiStatus::Compacting);
    view.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        compaction_end(CompactionStatus::Ok),
    )));
    assert_eq!(view.status, SessionUiStatus::Running);
}

#[test]
fn exact_context_stats_and_budget_warnings() {
    let events = vec![
        env(0, turn_start()),
        env(1, usage_event(350_000)),
        env(2, reminder_event(ReminderTier::Soft)),
        env(3, turn_end(TurnEndReason::Complete)),
    ];
    let view = SessionViewModel::from_events(session_id(), workspace(), &events);
    assert_eq!(view.projection.context.last_input_tokens, Some(350_000));
    assert_eq!(
        view.projection.context.active_reminder_tier,
        Some(ReminderTier::Soft)
    );
    let budget = ContextBudget::default();
    let stats = view.context_stats(&budget);
    assert_eq!(stats.last_input_tokens, Some(350_000));
    assert_eq!(stats.effective_input_tokens, 869_952);
    assert_eq!(stats.context_window.get(), 1_000_000);
    assert_eq!(stats.output_limit_tokens.get(), 128_000);
    assert_eq!(stats.reminder_ratio.get(), 0.40);
    assert!(stats.range.is_none());
    let meter = view.context_meter(&budget);
    assert!(meter.warnings.is_empty());
    assert!(meter.full_compaction_enabled);
    assert_eq!(meter.active_reminder_tier, Some(ReminderTier::Soft));

    let small_window = ContextBudget {
        context_window: NonZeroU64::new(500_000).unwrap(),
        output_limit_tokens: NonZeroU64::new(128_000).unwrap(),
        policy: CompactionPolicy::default(),
    };
    assert_eq!(
        view.context_stats(&small_window).effective_input_tokens,
        369_952
    );
    let small_meter = view.context_meter(&small_window);
    assert!(small_meter.warnings.iter().any(|warning| matches!(
        warning,
        CompactionWarning::ContextWindowBelowBaseline { .. }
    )));

    let exhausted = ContextBudget {
        context_window: NonZeroU64::new(100_000).unwrap(),
        output_limit_tokens: NonZeroU64::new(100_000).unwrap(),
        policy: CompactionPolicy::default(),
    };
    let exhausted_meter = view.context_meter(&exhausted);
    assert_eq!(exhausted_meter.stats.effective_input_tokens, 0);
    assert!(exhausted_meter.warnings.iter().any(|warning| matches!(
        warning,
        CompactionWarning::OutputLimitExceedsInputBudget { .. }
    )));

    let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        usage_event(123),
    )));
    assert_eq!(live.projection.context.last_input_tokens, Some(123));
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        compaction_end(CompactionStatus::Ok),
    )));
    assert_eq!(live.projection.context.last_input_tokens, None);
    live.apply_ui_event(&UiEvent::CompactionProgress {
        status: CompactionStatus::Ok,
    });
    assert_eq!(live.projection.context.last_input_tokens, None);
}

#[test]
fn instructions_notice_and_stateful_chain_indicator() {
    let events = vec![
        env(
            0,
            SessionEvent::SystemMessage {
                text: "system".to_owned(),
                sha256: Sha256Digest::from_bytes(b"system"),
            },
        ),
        env(1, instructions_snapshot()),
        env(2, request_header()),
        env(3, chain_event()),
    ];
    let view = SessionViewModel::from_events(session_id(), workspace(), &events);
    assert_eq!(view.projection.system_prompt.as_deref(), Some("system"));
    let instructions = view.instructions().unwrap();
    assert_eq!(instructions.files.len(), 2);
    assert_eq!(
        instructions.files[0],
        PathBuf::from("/tmp/workspace/AGENTS.md")
    );
    assert_eq!(instructions.text, "project guidance");
    assert!(view.projection.context.chain_tip.is_some());
    assert_eq!(view.projection.context.chain_reset_needed, None);

    let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        instructions_snapshot(),
    )));
    assert!(live.instructions().is_some());
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        chain_event(),
    )));
    assert!(live.projection.context.chain_tip.is_some());
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        SessionEvent::ResponseChainReset {
            reason: ChainResetReason::ModelChange,
            previous_response_id: None,
        },
    )));
    assert_eq!(
        live.projection.context.chain_reset_needed,
        Some(ChainResetReason::ModelChange)
    );
}

#[test]
fn block_summaries_interrupted_turn_and_enforcement_violation() {
    let events = vec![
        env(0, turn_start()),
        env(1, block_completed(BlockId::new(0))),
        env(
            2,
            SessionEvent::CompactionViolation {
                step_id: step_id(),
                reason: ViolationReason::NoCompaction,
            },
        ),
        env(3, compaction_start()),
        env(4, compaction_end(CompactionStatus::Ok)),
        env(5, turn_end(TurnEndReason::Interrupted)),
    ];
    let view = SessionViewModel::from_events(session_id(), workspace(), &events);
    let summary = &view.block_summaries[&BlockId::new(0)];
    assert_eq!(summary.chars, 42);
    assert_eq!(summary.tool_results, 1);
    assert_eq!(
        summary
            .tools
            .get(&ToolName::try_new("shell.exec".to_owned()).unwrap()),
        Some(&1)
    );
    assert_eq!(view.enforcement_violation, None);
    assert!(view.interrupted);
    assert_eq!(view.last_turn_end, Some(TurnEndReason::Interrupted));

    let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        turn_start(),
    )));
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        block_completed(BlockId::new(1)),
    )));
    assert!(live.block_summaries.contains_key(&BlockId::new(1)));
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        SessionEvent::CompactionViolation {
            step_id: step_id(),
            reason: ViolationReason::InvalidCompaction,
        },
    )));
    assert_eq!(
        live.enforcement_violation,
        Some(ViolationReason::InvalidCompaction)
    );
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        compaction_start(),
    )));
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        compaction_end(CompactionStatus::Ok),
    )));
    assert_eq!(live.enforcement_violation, None);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        turn_end(TurnEndReason::Interrupted),
    )));
    assert!(live.interrupted);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        turn_start(),
    )));
    assert!(!live.interrupted);
}

#[test]
fn replay_rebuild_matches_live_state() {
    let events = full_turn_events();
    let replay = SessionViewModel::from_events(session_id(), workspace(), &events);

    let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
    live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
    live.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: step_id(),
        channel: StreamChannel::Reasoning,
        text: "why".to_owned(),
    });
    live.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: step_id(),
        channel: StreamChannel::Text,
        text: "answer".to_owned(),
    });
    for envelope in &events {
        live.apply_ui_event(&UiEvent::EventAppended(envelope.clone()));
        if matches!(envelope.event, SessionEvent::ApprovalRequested { .. }) {
            live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::AwaitingApproval));
            live.apply_ui_event(&UiEvent::ApprovalRequired {
                approval_id: approval_id(),
                prompt: ApprovalPrompt {
                    tool: ToolName::try_new("shell.exec".to_owned()).unwrap(),
                    call: shell_call(),
                    reason: "shell requires approval".to_owned(),
                },
                child_session_id: None,
            });
        }
        if matches!(envelope.event, SessionEvent::ApprovalDecided { .. }) {
            live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
        }
    }

    live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
    live.apply_events(&events);

    assert!(live.same_projected_state(&replay));
    assert_ne!(
        live, replay,
        "honest PartialEq distinguishes distinct revision counters"
    );
    assert_eq!(replay.status, SessionUiStatus::Idle);
    assert_eq!(replay.last_turn_end, Some(TurnEndReason::Complete));
    assert!(replay.provisional_text().is_empty());
    assert!(replay.provisional_reasoning().is_empty());
    assert!(replay.pending_approvals.is_empty());
    assert!(replay.retry.is_none());
    assert_eq!(replay.raw_events, events);
    assert_eq!(replay.block_summaries.len(), 1);

    let mut idempotent = replay.clone();
    idempotent.apply_events(&events);
    assert!(idempotent.same_projected_state(&replay));
}

#[test]
fn live_usage_updates_cache_and_compaction_resets_only_since_epoch() {
    let events = vec![
        env(0, usage_with_cache(100, Some(80))),
        env(1, usage_with_cache(300, Some(300))),
        env(2, compaction_end(CompactionStatus::Ok)),
        env(3, usage_with_cache(200, Some(150))),
    ];
    let projected = SessionViewModel::from_events(session_id(), workspace(), &events);
    let stats = projected.context_stats(&ContextBudget::default());
    assert_eq!(stats.session_cache.input_tokens, 600);
    assert_eq!(stats.session_cache.cached_input_tokens, 530);
    assert_eq!(stats.session_cache.requests, 3);
    assert_eq!(stats.since_compaction_cache.input_tokens, 200);
    assert_eq!(stats.since_compaction_cache.cached_input_tokens, 150);
    assert_eq!(stats.since_compaction_cache.requests, 1);
    assert_eq!(stats.last_cached_input_tokens, Some(150));

    let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        usage_with_cache(100, Some(80)),
    )));
    assert_eq!(live.projection.context.last_cached_input_tokens, Some(80));
    assert_eq!(
        live.projection.context.session_cache.cached_input_tokens,
        80
    );
    assert_eq!(live.projection.context.since_compaction_cache.requests, 1);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        usage_with_cache(300, Some(300)),
    )));
    assert_eq!(live.projection.context.session_cache.input_tokens, 400);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        compaction_end(CompactionStatus::Ok),
    )));
    assert_eq!(live.projection.context.last_input_tokens, None);
    assert_eq!(live.projection.context.last_cached_input_tokens, None);
    assert_eq!(
        live.projection.context.session_cache.cached_input_tokens,
        380
    );
    assert_eq!(live.projection.context.since_compaction_cache.requests, 0);
    live.apply_ui_event(&UiEvent::EventAppended(EventEnvelope::new(
        Seq(0),
        Timestamp::UNIX_EPOCH,
        usage_with_cache(200, Some(150)),
    )));
    assert_eq!(
        live.projection.context.session_cache.cached_input_tokens,
        530
    );
    assert_eq!(
        live.projection
            .context
            .since_compaction_cache
            .cached_input_tokens,
        150
    );
    live.apply_ui_event(&UiEvent::CompactionProgress {
        status: CompactionStatus::Ok,
    });
    assert_eq!(live.projection.context.since_compaction_cache.requests, 0);
    assert_eq!(live.projection.context.session_cache.requests, 3);
}

#[test]
fn projection_refresh_preserves_provisional_until_committed() {
    let prefix = vec![env(0, turn_start()), env(1, user_message())];
    let mut live = SessionViewModel::from_events(session_id(), workspace(), &prefix);
    assert_eq!(live.status, SessionUiStatus::Running);
    live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
    live.apply_ui_event(&UiEvent::StreamDelta {
        turn_id: turn_id(),
        step_id: step_id(),
        channel: StreamChannel::Text,
        text: "par".to_owned(),
    });
    assert_eq!(live.status, SessionUiStatus::Streaming);
    live.apply_events(&prefix);
    assert_eq!(live.provisional_text(), "par");
    assert_eq!(live.status, SessionUiStatus::Streaming);

    let mut committed = prefix.clone();
    committed.push(env(2, assistant_message()));
    live.apply_events(&committed);
    assert!(live.provisional_text().is_empty());
    assert_eq!(live.status, SessionUiStatus::Running);

    let mut full = committed;
    full.push(env(3, turn_end(TurnEndReason::Complete)));
    live.apply_events(&full);
    assert!(live.provisional_text().is_empty());
    live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
    assert_eq!(live.status, SessionUiStatus::Idle);
}

#[test]
fn transient_notices_and_app_empty_error_states() {
    let mut app = AppViewModel::new();
    assert!(app.workspace.is_none());
    assert!(app.sessions.is_empty());
    assert!(app.active_session().is_none());
    assert!(!app.top_bar.provider_model_configured);
    assert!(!app.top_bar.danger_full_access());
    assert!(!app.top_bar.stateful_responses);
    assert_eq!(app.top_bar.status, SessionUiStatus::Idle);
    assert!(app.top_bar.context_percent().is_none());
    assert_eq!(app.top_bar.effective_input_tokens, 869_952);

    app.push_notice(Notice::error("workspace open failed"));
    assert_eq!(app.notices.len(), 1);
    assert_eq!(app.notices[0].level, NoticeLevel::Error);
    app.dismiss_notices();
    assert!(app.notices.is_empty());

    app.set_session_load_error(Some(SessionLoadError::new(
        Some(session_id()),
        "events.jsonl",
        "sequence gap",
        false,
    )));
    assert_eq!(
        app.session_load_error.as_ref().unwrap().filename,
        "events.jsonl"
    );
    app.select_session(session_id());
    assert!(app.session_load_error.is_none());

    let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
    assert!(view.is_empty());
    view.apply_ui_event(&UiEvent::Error("boom".to_owned()));
    view.apply_ui_event(&UiEvent::Warning("careful".to_owned()));
    assert_eq!(
        view.notices.len(),
        1,
        "live warning events never pin a bottom notice; durable warnings show on the turn header"
    );
    assert_eq!(view.notices[0].level, NoticeLevel::Error);
    assert_eq!(view.notices[0].message, "boom");
    view.dismiss_notices();
    assert!(view.notices.is_empty());
}

#[test]
fn session_list_from_summaries_and_running_markers() {
    let summary = SessionSummary {
        session_id: session_id(),
        workspace: workspace(),
        created_at: ts(),
        app_version: "0.0.0".to_owned(),
        updated_at: ts(),
        last_seq: Some(Seq(4)),
        last_message: Some(SessionSummaryMessage {
            seq: Seq(4),
            ts: ts(),
            role: SummaryMessageRole::Assistant,
            preview: "answer".to_owned(),
        }),
        title: Some("Custom title".to_owned()),
        running: true,
        lineage: None,
    };
    let item = SessionListItem::from(&summary);
    assert_eq!(item.preview.as_deref(), Some("answer"));
    assert_eq!(item.preview_role, Some(PreviewRole::Assistant));
    assert_eq!(item.title.as_deref(), Some("Custom title"));
    assert!(item.running);

    let mut app = AppViewModel::new();
    app.open_workspace(workspace());
    app.set_sessions(vec![
        list_item(session_id(), 10),
        list_item(session2_id(), 20),
    ]);
    assert_eq!(app.sessions[0].session_id, session2_id());
    app.set_session_running(session_id(), true);
    assert!(
        app.sessions
            .iter()
            .any(|item| item.session_id == session_id() && item.running)
    );
    app.apply_session_events(session_id(), workspace(), &[]);
    app.apply_ui_event(
        session_id(),
        &UiEvent::EventAppended(EventEnvelope::new(
            Seq(0),
            Timestamp::UNIX_EPOCH,
            turn_start(),
        )),
    );
    assert!(
        app.sessions
            .iter()
            .any(|item| item.session_id == session_id() && item.running)
    );
    app.apply_ui_event(
        session_id(),
        &UiEvent::EventAppended(EventEnvelope::new(
            Seq(0),
            Timestamp::UNIX_EPOCH,
            turn_end(TurnEndReason::Complete),
        )),
    );
    assert!(
        app.sessions
            .iter()
            .any(|item| item.session_id == session_id() && !item.running)
    );
}

#[test]
fn config_summary_top_bar_badges_and_exact_pressure() {
    let config = test_config(true);
    let capabilities = config.resolve_agent_capabilities(None).unwrap();
    let mut app = AppViewModel::new();
    app.apply_config(&config, &capabilities).unwrap();
    assert_eq!(
        app.config_summary().provider.as_ref().map(AsRef::as_ref),
        Some("deepseek")
    );
    assert_eq!(
        app.config_summary().model.as_ref().map(AsRef::as_ref),
        Some("deepseek-v4")
    );
    assert_eq!(
        app.config_summary().reasoning.as_ref().map(AsRef::as_ref),
        Some("high")
    );
    assert!(app.config_summary().provider_model_configured);
    assert!(app.config_summary().image_input);
    assert!(app.config_summary().stateful_responses);
    assert_eq!(
        app.top_bar.permission_mode,
        PermissionMode::DangerFullAccess
    );
    assert!(app.top_bar.danger_full_access());
    assert!(app.top_bar.stateful_responses);
    assert!(app.top_bar.provider_model_configured);
    assert_eq!(app.top_bar.context_window.get(), 1_000_000);
    assert_eq!(app.top_bar.effective_input_tokens, 869_952);

    let debug = format!("{app:?}");
    assert!(
        !debug.contains("canary"),
        "config credentials must not reach the view model"
    );

    let stateless = test_config(false);
    let capabilities = stateless.resolve_agent_capabilities(None).unwrap();
    let summary = ConfigSummary::from_config(&stateless, &capabilities).unwrap();
    assert!(!summary.stateful_responses);

    let mut autodetect = test_config(false);
    autodetect
        .providers
        .get_mut(&ProviderId::try_new("deepseek".to_owned()).unwrap())
        .unwrap()
        .response_state = ResponseState::Autodetect;
    let summary = ConfigSummary::from_config(&autodetect, &capabilities).unwrap();
    assert!(
        summary.stateful_responses,
        "autodetect keeps the provider-side state indicator until a detection exists"
    );

    app.open_workspace(workspace());
    let events = vec![
        env(0, turn_start()),
        env(1, usage_event(350_000)),
        env(2, reminder_event(ReminderTier::Soft)),
        env(3, turn_end(TurnEndReason::Complete)),
    ];
    app.apply_session_events(session_id(), workspace(), &events);
    app.select_session(session_id());
    assert_eq!(app.top_bar.last_input_tokens, Some(350_000));
    assert_eq!(app.top_bar.active_reminder_tier, Some(ReminderTier::Soft));
    let percent = app.top_bar.context_percent().unwrap();
    assert!(
        (percent - 35.0_f32).abs() < 0.05,
        "unexpected context percent {percent}"
    );
    assert_eq!(app.top_bar.status, SessionUiStatus::Idle);
    assert_eq!(app.top_bar.workspace, Some(workspace()));
}

#[test]
fn upsert_and_remove_session_views() {
    let mut app = AppViewModel::new();
    let view = SessionViewModel::from_events(session_id(), workspace(), &[]);
    app.upsert_session(view);
    assert_eq!(app.active_session_id, Some(session_id()));
    assert!(app.active_session().is_some());
    app.upsert_session(SessionViewModel::from_events(
        session_id(),
        workspace(),
        &[],
    ));
    app.upsert_session(SessionViewModel::from_events(
        session2_id(),
        workspace(),
        &[],
    ));
    assert_eq!(app.active_session_id, Some(session_id()));
    app.remove_session(session_id());
    assert!(app.active_session().is_none());
    assert_eq!(app.active_session_id, None);
    assert!(app.session(session2_id()).is_some());
}

#[test]
fn full_compaction_enabled_only_when_idle() {
    let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
    let budget = ContextBudget::default();
    assert!(view.context_meter(&budget).full_compaction_enabled);
    view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Compacting));
    let meter = view.context_meter(&budget);
    assert_eq!(meter.status, SessionUiStatus::Compacting);
    assert!(!meter.full_compaction_enabled);
    view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
    assert!(view.context_meter(&budget).full_compaction_enabled);
}

#[test]
fn source_candidates_navigate_from_block_to_shadowed_user_message_and_format_quote() {
    let events = vec![
        env(0, turn_start()),
        env(
            1,
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![UserContentPart::Text {
                    text: "use CRLF line endings".to_owned(),
                }],
            },
        ),
        env(2, assistant_message()),
        env(
            3,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(2),
                last_seq: Seq(2),
                chars: 5,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: "answer".to_owned(),
            },
        ),
        env(
            4,
            SessionEvent::CompactionStart {
                compaction_id: compaction_id(),
                trigger: CompactionTrigger::ModelBlocks,
            },
        ),
        env(
            5,
            SessionEvent::CompactionSummary {
                compaction_id: compaction_id(),
                block_range: harutal_core::ids::BlockRange::new(BlockId::new(0), BlockId::new(0))
                    .unwrap(),
                anchor_seq: Seq(1),
                shadowed_seqs: vec![Seq(1), Seq(2), Seq(3)],
                text: "summary".to_owned(),
                chars: 7,
                chars_freed: None,
                model: None,
            },
        ),
        env(
            6,
            SessionEvent::CompactionEnd {
                compaction_id: compaction_id(),
                status: CompactionStatus::Ok,
            },
        ),
        env(
            7,
            SessionEvent::TurnStart {
                turn_id: "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c24".parse().unwrap(),
            },
        ),
        env(
            8,
            SessionEvent::UserMessage {
                turn_id: "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c24".parse().unwrap(),
                content: vec![UserContentPart::Text {
                    text: "next request".to_owned(),
                }],
            },
        ),
    ];
    let view = SessionViewModel::from_events(session_id(), workspace(), &events);
    let candidates = view.source_candidates_for_block(BlockId::new(0));
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].source.seq(), Seq(1));
    assert_eq!(candidates[0].text.as_deref(), Some("use CRLF line endings"));
    assert!(matches!(
        candidates[0].state,
        SourceState::Summarized {
            summary_seq: Seq(5),
            ..
        }
    ));
    assert!(candidates[0].shadowed);
    assert_eq!(view.source_state_for(Seq(8)), Some(SourceState::Live));
    let block = format_reattached_source_block(
        candidates[0].source,
        candidates[0].state,
        "use CRLF line endings",
        0,
        false,
        false,
    );
    assert!(block.starts_with("Reattached user source (seq 1, summarized"));
    assert!(block.contains("> use CRLF line endings"));
    let truncated = format_reattached_source_block(
        candidates[0].source,
        candidates[0].state,
        "use CRLF",
        0,
        true,
        true,
    );
    assert!(truncated.contains("truncated to first page"));
    assert!(truncated.contains("redacted"));
    assert!(truncated.contains("context.source(seq=1)"));
}

#[test]
fn source_candidates_include_archived_summary_sources_missing_from_active_events() {
    let events = vec![
        env(
            0,
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![AssistantPart::Text {
                    text: "answer".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ),
        env(
            1,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(0),
                last_seq: Seq(0),
                chars: 6,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: "answer".to_owned(),
            },
        ),
        env(
            2,
            SessionEvent::CompactionStart {
                compaction_id: compaction_id(),
                trigger: CompactionTrigger::ModelBlocks,
            },
        ),
        env(
            3,
            SessionEvent::CompactionSummary {
                compaction_id: compaction_id(),
                block_range: harutal_core::ids::BlockRange::new(BlockId::new(0), BlockId::new(0))
                    .unwrap(),
                anchor_seq: Seq(9),
                shadowed_seqs: vec![Seq(0), Seq(9)],
                text: "summary".to_owned(),
                chars: 7,
                chars_freed: None,
                model: None,
            },
        ),
        env(
            4,
            SessionEvent::CompactionEnd {
                compaction_id: compaction_id(),
                status: CompactionStatus::Ok,
            },
        ),
    ];
    let view = SessionViewModel::from_events(session_id(), workspace(), &events);
    let candidates = view.source_candidates_for_block(BlockId::new(0));
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].source.seq(), Seq(9));
    assert_eq!(
        candidates[0].state,
        harutal_core::source::SourceState::Archived
    );
    assert!(candidates[0].text.is_none());
    assert!(candidates[0].preview(80).contains("archived source"));
}

#[test]
fn batch_source_candidates_match_single_block_lookup_and_keep_missing_blocks_empty() {
    let events = vec![
        env(0, turn_start()),
        env(
            1,
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![UserContentPart::Text {
                    text: "first prompt".to_owned(),
                }],
            },
        ),
        env(2, assistant_message()),
        env(
            3,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(2),
                last_seq: Seq(2),
                chars: 5,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: "answer".to_owned(),
            },
        ),
        env(
            4,
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![UserContentPart::Text {
                    text: "second prompt".to_owned(),
                }],
            },
        ),
        env(5, assistant_message()),
        env(
            6,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(1),
                first_seq: Seq(5),
                last_seq: Seq(5),
                chars: 5,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: "answer".to_owned(),
            },
        ),
    ];
    let view = SessionViewModel::from_events(session_id(), workspace(), &events);
    let mut ids = std::collections::BTreeSet::new();
    ids.insert(BlockId::new(0));
    ids.insert(BlockId::new(1));
    ids.insert(BlockId::new(9));
    let batch = view.source_candidates_for_blocks(&ids);
    assert_eq!(batch.len(), 3);
    assert!(batch[&BlockId::new(9)].is_empty());
    for block in [BlockId::new(0), BlockId::new(1)] {
        assert_eq!(
            batch[&block],
            view.source_candidates_for_block(block),
            "batch lookup must match single-block lookup for {block}"
        );
    }
    assert_eq!(batch[&BlockId::new(0)].len(), 2);
}
