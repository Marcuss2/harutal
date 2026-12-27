//! Unit tests for `reminders`.

use std::path::PathBuf;
use std::sync::Arc;

use harutal_core::content::{OriginIdentity, UserContentPart};
use harutal_core::events::{EventEnvelope, SessionHeader};
use harutal_core::ids::{
    ApiProtocol, BaseUrl, ChainId, ModelId, ProviderId, RequestId, ResponseId, Seq, SessionId,
    Sha256Digest, TurnId,
};
use harutal_core::llm::{RequestProtocol, ResponsesRequestState};
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::ProjectionEngine;
use jiff::Timestamp;

use super::*;
use crate::actor::SessionEventSink;
use crate::tools::pipeline::EventSink as _;

const W: u64 = 1_000_000;
const E: u64 = 869_952;
const SOFT: u64 = 400_000;
const HARD: u64 = 500_000;
const ENFORCED: u64 = 600_000;
const COMPLETE: u64 = 800_000;

fn session_id() -> SessionId {
    SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0))
}

fn turn_id() -> TurnId {
    TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 0))
}

fn step_id(value: u128) -> StepId {
    StepId::from_u128(value)
}

fn request_id() -> RequestId {
    RequestId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 3, 0))
}

fn chain_id(value: u128) -> ChainId {
    ChainId::from_u128(value)
}

fn origin() -> OriginIdentity {
    OriginIdentity {
        provider: ProviderId::try_new("mock".to_owned()).unwrap(),
        base_url: BaseUrl::parse("http://127.0.0.1:9/v1").unwrap(),
        model: ModelId::try_new("mock-model".to_owned()).unwrap(),
        api: ApiProtocol::Responses,
        prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
        sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
    }
}

struct LogFixture {
    _temp: tempfile::TempDir,
    log: JsonlLog,
    sink: Arc<SessionEventSink>,
}

impl LogFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let log = JsonlLog::new(temp.path().join("events.jsonl"));
        log.create(&SessionHeader::new(
            session_id(),
            Timestamp::now(),
            PathBuf::from("/workspace"),
            "0.0.0",
        ))
        .unwrap();
        let sink = Arc::new(SessionEventSink::new(log.clone()));
        Self {
            _temp: temp,
            log,
            sink,
        }
    }

    fn append(&self, events: &[SessionEvent]) -> Vec<Seq> {
        self.sink.append_batch(events).unwrap()
    }

    fn events(&self) -> Vec<EventEnvelope> {
        self.log.read_valid_prefix().unwrap().events
    }

    fn projection(&self, active_turn: Option<TurnId>) -> ProjectedHistory {
        ProjectionEngine::derive_model_history(&self.events(), &origin(), active_turn)
    }
}

fn usage(input_tokens: u64) -> SessionEvent {
    SessionEvent::Usage {
        request_id: request_id(),
        attempt: std::num::NonZeroU32::MIN,
        input_tokens,
        output_tokens: 1,
        reasoning_tokens: None,
        cached_input_tokens: None,
    }
}

fn user_message(text: &str) -> SessionEvent {
    SessionEvent::UserMessage {
        turn_id: turn_id(),
        content: vec![UserContentPart::Text {
            text: text.to_owned(),
        }],
    }
}

fn reminder_tiers(events: &[SessionEvent]) -> Vec<ReminderTier> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::CompactionReminder { tier, .. } => Some(*tier),
            _ => None,
        })
        .collect()
}

fn after_step<'a>(
    projected: &'a ProjectedHistory,
    policy: &'a CompactionPolicy,
    stateful: bool,
    final_text: bool,
    outcome: StepCompactionOutcome,
) -> AfterStepContext<'a> {
    AfterStepContext {
        projected,
        policy,
        context_window: W,
        effective_input_tokens: E,
        stateful,
        step_id: step_id(1),
        final_text,
        outcome,
    }
}
#[test]
fn reminder_text_reports_the_last_cached_input_tokens() {
    let fixture = LogFixture::new();
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn_id() },
        user_message("work"),
        SessionEvent::Usage {
            request_id: request_id(),
            attempt: std::num::NonZeroU32::MIN,
            input_tokens: SOFT,
            output_tokens: 1,
            reasoning_tokens: None,
            cached_input_tokens: Some(SOFT - 1_000),
        },
    ]);
    let projected = fixture.projection(Some(turn_id()));
    let policy = CompactionPolicy::default();
    let mut state = ReminderState::new();
    let result = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    let tail = result.tail.expect("soft reminder tail");
    let HistoryItem::RuntimeNotice { text } = &tail else {
        panic!("tail must be a runtime notice");
    };
    assert!(
        text.contains(&format!("cached {} of {SOFT} input tokens", SOFT - 1_000)),
        "{text}"
    );
}

#[test]
fn stateless_reminder_repeats_only_after_the_token_interval() {
    let fixture = LogFixture::new();
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn_id() },
        user_message("work"),
        usage(SOFT),
    ]);
    let projected = fixture.projection(Some(turn_id()));
    let policy = CompactionPolicy::default();
    assert_eq!(policy.reminder_interval_tokens, 50_000);
    let mut state = ReminderState::new();

    let first = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert_eq!(reminder_tiers(&first.events), vec![ReminderTier::Soft]);
    let tail = first.tail.expect("soft reminder tail");
    let HistoryItem::RuntimeNotice { text } = &tail else {
        panic!("tail must be a runtime notice");
    };
    assert!(text.contains("Coding SelfCompact rubric"));
    assert!(text.contains("tools.context.compact"));
    assert!(text.contains("tools.context.stats"));
    assert!(text.contains("tools.context.recall"));
    assert!(text.contains("400000 of 1000000 context tokens"));
    assert!(text.contains("live input budget 869952"));
    assert!(first.complete.is_none());
    let SessionEvent::CompactionReminder {
        input_tokens,
        effective_input_tokens,
        compactable,
        summaries,
        images,
        ..
    } = &first.events[0]
    else {
        panic!("expected compaction/reminder");
    };
    assert_eq!(*input_tokens, SOFT);
    assert_eq!(*effective_input_tokens, E);
    assert_eq!(compactable.count, 0);
    assert_eq!(summaries.count, 0);
    assert_eq!(images.count, 0);

    // Same input tokens: the reminder is not repeated on the next step.
    let second = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(second.events.is_empty(), "{:?}", second.events);
    assert!(second.tail.is_none());
    assert!(!state.is_enforcement_pending());

    // Below the interval: still silent.
    fixture.append(&[usage(SOFT + 49_999)]);
    let projected = fixture.projection(Some(turn_id()));
    let third = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(third.events.is_empty(), "{:?}", third.events);
    assert!(third.tail.is_none());

    // At the interval: delivered again.
    fixture.append(&[usage(SOFT + 50_000)]);
    let projected = fixture.projection(Some(turn_id()));
    let fourth = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert_eq!(reminder_tiers(&fourth.events), vec![ReminderTier::Soft]);
    assert!(fourth.tail.is_some());

    // A tier rise repeats immediately, even inside the interval.
    fixture.append(&[usage(HARD)]);
    let projected = fixture.projection(Some(turn_id()));
    let fifth = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert_eq!(reminder_tiers(&fifth.events), vec![ReminderTier::Hard]);
    assert!(fifth.tail.is_some());

    // An interval of zero restores per-request repetition.
    let mut eager = ReminderState::new();
    let eager_policy = CompactionPolicy {
        reminder_interval_tokens: 0,
        ..policy
    };
    let projected = fixture.projection(Some(turn_id()));
    let first = evaluate_after_step(
        after_step(
            &projected,
            &eager_policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut eager,
    );
    let second = evaluate_after_step(
        after_step(
            &projected,
            &eager_policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut eager,
    );
    assert_eq!(reminder_tiers(&first.events), vec![ReminderTier::Hard]);
    assert_eq!(reminder_tiers(&second.events), vec![ReminderTier::Hard]);
    assert!(second.tail.is_some());
}

#[test]
fn stateful_reminder_is_transition_only_and_skips_to_highest_tier() {
    let fixture = LogFixture::new();
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn_id() },
        user_message("work"),
        usage(SOFT),
    ]);
    let policy = CompactionPolicy::default();
    let mut state = ReminderState::new();

    let soft = fixture.projection(Some(turn_id()));
    let first = evaluate_after_step(
        after_step(
            &soft,
            &policy,
            true,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert_eq!(reminder_tiers(&first.events), vec![ReminderTier::Soft]);
    assert_eq!(state.delivered_tier(), Some(ReminderTier::Soft));

    // Unchanged tier on the same chain is not repeated.
    let repeat = evaluate_after_step(
        after_step(
            &soft,
            &policy,
            true,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(repeat.events.is_empty());
    assert!(repeat.tail.is_none());

    // A skipped tier jumps straight to the highest applicable tier.
    fixture.append(&[usage(ENFORCED)]);
    let enforced = fixture.projection(Some(turn_id()));
    let jumped = evaluate_after_step(
        after_step(
            &enforced,
            &policy,
            true,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert_eq!(reminder_tiers(&jumped.events), vec![ReminderTier::Enforced]);
    assert!(state.is_enforcement_pending());
    assert_eq!(state.delivered_tier(), Some(ReminderTier::Enforced));
}

#[test]
fn stateful_reminder_is_delivered_once_on_a_new_chain_when_still_due() {
    let fixture = LogFixture::new();
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn_id() },
        user_message("work"),
        usage(SOFT),
    ]);
    let policy = CompactionPolicy::default();
    let mut state = ReminderState::new();

    let fresh = fixture.projection(Some(turn_id()));
    assert!(fresh.chain_tip.is_none());
    let delivered = evaluate_after_step(
        after_step(
            &fresh,
            &policy,
            true,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert_eq!(reminder_tiers(&delivered.events), vec![ReminderTier::Soft]);

    // A chain id is recorded for the pending new chain; it is adopted without resending.
    let req = request_id();
    fixture.append(&[
        SessionEvent::RequestHeader {
            request_id: req,
            turn_id: turn_id(),
            step_id: step_id(9),
            origin: origin(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateless,
            },
            reasoning: None,
            prompt_cache_key: None,
        },
        SessionEvent::ResponseChain {
            chain_id: chain_id(1),
            response_id: ResponseId::try_new("resp_1".to_owned()).unwrap(),
            provider: origin().provider,
            model: origin().model,
            api: ApiProtocol::Responses,
            request_id: req,
        },
    ]);
    let chained = fixture.projection(Some(turn_id()));
    assert!(chained.chain_tip.is_some());
    let adopted = evaluate_after_step(
        after_step(
            &chained,
            &policy,
            true,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(adopted.events.is_empty());
    assert!(adopted.tail.is_none());

    // A reset starts a new chain, so the still-due tier is delivered once more.
    fixture.append(&[SessionEvent::ResponseChainReset {
        reason: harutal_core::events::ChainResetReason::ManualReset,
        previous_response_id: Some(ResponseId::try_new("resp_1".to_owned()).unwrap()),
    }]);
    let reset = fixture.projection(Some(turn_id()));
    assert!(reset.chain_tip.is_none());
    let redelivered = evaluate_after_step(
        after_step(
            &reset,
            &policy,
            true,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert_eq!(
        reminder_tiers(&redelivered.events),
        vec![ReminderTier::Soft]
    );
}

#[test]
fn enforcement_escalates_after_two_consecutive_non_final_failing_steps() {
    let fixture = LogFixture::new();
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn_id() },
        user_message("work"),
        usage(ENFORCED),
    ]);
    let projected = fixture.projection(Some(turn_id()));
    let policy = CompactionPolicy::default();
    let mut state = ReminderState::new();

    // The enforced reminder arms enforcement for the next step.
    let armed = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert_eq!(reminder_tiers(&armed.events), vec![ReminderTier::Enforced]);
    assert!(armed.tail.is_some());
    assert!(armed.complete.is_none());
    assert!(state.is_enforcement_pending());

    // First failing non-final enforced step: violation + one enforced tail notice.
    let first_failure = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert_eq!(first_failure.events.len(), 1);
    assert!(matches!(
        &first_failure.events[0],
        SessionEvent::CompactionViolation {
            reason: ViolationReason::NoCompaction,
            ..
        }
    ));
    assert!(first_failure.complete.is_none());
    let notice = first_failure.tail.expect("enforced tail notice");
    let HistoryItem::RuntimeNotice { text } = &notice else {
        panic!("tail must be a runtime notice");
    };
    assert!(text.contains("did not commit a valid context.compact"));
    assert_eq!(state.consecutive_failures(), 1);

    // A rejected or no-op compaction on the next step is still a violation and escalates.
    let second_failure = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::Rejected,
        ),
        &mut state,
    );
    assert_eq!(second_failure.events.len(), 1);
    assert!(matches!(
        &second_failure.events[0],
        SessionEvent::CompactionViolation {
            reason: ViolationReason::InvalidCompaction,
            ..
        }
    ));
    assert_eq!(second_failure.complete, Some(CompactionTrigger::Threshold));
    assert!(second_failure.tail.is_none());
    assert!(!state.is_enforcement_pending());
}

#[test]
fn committed_compaction_satisfies_enforcement_and_final_text_is_exempt() {
    let fixture = LogFixture::new();
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn_id() },
        user_message("work"),
        usage(ENFORCED),
    ]);
    let projected = fixture.projection(Some(turn_id()));
    let policy = CompactionPolicy::default();
    let mut state = ReminderState::new();

    let armed = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(armed.complete.is_none());
    assert!(state.is_enforcement_pending());

    // A committed effective compaction clears violation state and emits nothing.
    let committed = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::Committed,
        ),
        &mut state,
    );
    assert!(committed.events.is_empty());
    assert!(committed.tail.is_none());
    assert!(committed.complete.is_none());
    assert!(!state.is_enforcement_pending());
    assert_eq!(state.consecutive_failures(), 0);

    // A final-text answer while enforcement is pending ends the turn cleanly.
    let _ignored = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(state.is_enforcement_pending());
    let final_text = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            true,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(final_text.complete.is_none());
    assert!(
        !final_text
            .events
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionViolation { .. }))
    );
}

#[test]
fn last_input_none_emits_no_reminder_and_complete_usage_triggers_complete() {
    let fixture = LogFixture::new();
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn_id() },
        user_message("work"),
    ]);
    let policy = CompactionPolicy::default();
    let mut state = ReminderState::new();
    let no_usage = fixture.projection(Some(turn_id()));
    assert_eq!(no_usage.last_input_tokens, None);
    let empty = evaluate_after_step(
        after_step(
            &no_usage,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(empty.events.is_empty());
    assert!(empty.tail.is_none());
    assert!(empty.complete.is_none());

    fixture.append(&[usage(COMPLETE)]);
    let complete = fixture.projection(Some(turn_id()));
    let triggered = evaluate_after_step(
        after_step(
            &complete,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert_eq!(triggered.complete, Some(CompactionTrigger::Threshold));
    assert!(triggered.events.is_empty());
    assert!(triggered.tail.is_none());

    // A final-text step at the complete threshold never triggers an extra summarization.
    let final_text = evaluate_after_step(
        after_step(
            &complete,
            &policy,
            false,
            true,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(final_text.complete.is_none());
}

#[test]
fn hard_tier_uses_harsher_wording_and_auto_false_suppresses_everything() {
    let fixture = LogFixture::new();
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn_id() },
        user_message("work"),
        usage(HARD),
    ]);
    let projected = fixture.projection(Some(turn_id()));
    let mut state = ReminderState::new();
    let policy = CompactionPolicy::default();
    let hard = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert_eq!(reminder_tiers(&hard.events), vec![ReminderTier::Hard]);
    let HistoryItem::RuntimeNotice { text } = hard.tail.expect("hard reminder tail") else {
        panic!("tail must be a runtime notice");
    };
    assert!(text.contains("Hard push"));

    let disabled = CompactionPolicy {
        auto: false,
        ..CompactionPolicy::default()
    };
    let mut fresh_state = ReminderState::new();
    let suppressed = evaluate_after_step(
        after_step(
            &projected,
            &disabled,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut fresh_state,
    );
    assert!(suppressed.events.is_empty());
    assert!(suppressed.tail.is_none());
    assert!(suppressed.complete.is_none());
}

#[test]
fn final_text_step_logs_no_discarded_tail_and_request_reminder_still_delivers() {
    let fixture = LogFixture::new();
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn_id() },
        user_message("work"),
        usage(ENFORCED),
    ]);
    let projected = fixture.projection(Some(turn_id()));
    let policy = CompactionPolicy::default();
    let mut state = ReminderState::new();
    let final_text = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            true,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(final_text.events.is_empty());
    assert!(final_text.tail.is_none());
    assert!(final_text.complete.is_none());
    assert!(!state.is_enforcement_pending());
    assert_eq!(state.delivered_tier(), None);
    let request = evaluate_request_reminder(&projected, &policy, W, E, false, &mut state);
    assert_eq!(
        reminder_tiers(&request.events),
        vec![ReminderTier::Enforced]
    );
    assert!(request.tail.is_some());
}

#[test]
fn request_reminder_keeps_pending_failures_and_second_violation_triggers_complete() {
    let fixture = LogFixture::new();
    fixture.append(&[
        SessionEvent::TurnStart { turn_id: turn_id() },
        user_message("work"),
        usage(ENFORCED),
    ]);
    let projected = fixture.projection(Some(turn_id()));
    let policy = CompactionPolicy::default();
    let mut state = ReminderState::new();
    let armed = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(armed.complete.is_none());
    assert!(state.is_enforcement_pending());
    assert_eq!(state.consecutive_failures(), 0);
    let first_violation = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(
        first_violation
            .events
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionViolation { .. }))
    );
    assert!(first_violation.complete.is_none());
    assert_eq!(state.consecutive_failures(), 1);
    let request = evaluate_request_reminder(&projected, &policy, W, E, true, &mut state);
    assert_eq!(
        reminder_tiers(&request.events),
        vec![ReminderTier::Enforced]
    );
    assert_eq!(state.consecutive_failures(), 1);
    let second_violation = evaluate_after_step(
        after_step(
            &projected,
            &policy,
            false,
            false,
            StepCompactionOutcome::NoAttempt,
        ),
        &mut state,
    );
    assert!(
        second_violation
            .events
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionViolation { .. }))
    );
    assert_eq!(
        second_violation.complete,
        Some(CompactionTrigger::Threshold)
    );
}
