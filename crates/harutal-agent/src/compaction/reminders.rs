//! Exact-usage reminder tiers and Option A enforcement state.
//!
//! Reminders are driven solely by exact provider-reported `last_input_tokens` and are log-only
//! (`compaction/reminder`); they are never projected at historical positions. Enforcement never
//! withholds completed output: only a committed, effective `context.compact` satisfies it, and a
//! second consecutive non-final failing enforced step triggers complete compaction.

use harutal_core::compaction::{CompactionPolicy, CompactionTier};
use harutal_core::events::{CompactionTrigger, ReminderTier, SessionEvent, ViolationReason};
use harutal_core::ids::{ChainId, StepId};
use harutal_core::llm::HistoryItem;
use harutal_store::projection::ProjectedHistory;

/// Advisory coding `SelfCompact` rubric included in every reminder message.
const RUBRIC: &str = "Coding SelfCompact rubric (advisory): Compress (green light): (C1) a subtask, exploration, or bug fix reached a closed unit; (C2) bulky tool outputs or dead ends reduce cleanly to exact facts — paths, symbols, commands, decisions, errors fixed; (C3) the freed characters clearly exceed the characters that stay live (a compaction resets the provider prompt cache and the next request re-reads the retained prefix uncached; roughly 100k–200k freed characters is worthwhile). Suppress (red light): (N1) mid-edit or mid-debug when recent exact lines, diffs, or stack traces are actively needed; (N2) stuck or looping — diagnose first and never summarize away an undiagnosed failure. How to compact: compact the oldest blocks whose bulk you already distilled into facts, keep the newest blocks live, and list in the summary which block ids still hold what (tools.context.recall(block_id=...) returns any block's original text).";

/// Guidance to refresh state and compact with the context tools.
const CONTEXT_HINTS: &str = "Use tools.context.stats(...) for fresh exact block and summary state, tools.context.compact(...) to compact selected block ranges, and tools.context.recall(block_id=...) to read compacted originals.";

/// Tail notice sent after a non-final enforced step that committed no valid compaction.
const VIOLATION_NOTICE: &str = "The previous step did not commit a valid context.compact. The next step must commit a valid, effective context.compact or complete compaction will run automatically.";

/// What the just-completed step did for enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepCompactionOutcome {
    /// The step committed a valid, effective `compaction/end { status: "ok" }`.
    Committed,
    /// The step made no compaction attempt.
    NoAttempt,
    /// The step attempted a compaction that was rejected or had no effect.
    Rejected,
}

/// Per-step reminder and enforcement state carried across the steps of a session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReminderState {
    enforcement_pending: bool,
    consecutive_failures: u32,
    delivered_tier: Option<ReminderTier>,
    delivered_chain: Option<ChainId>,
    new_chain_delivered: bool,
    /// Provider-reported input tokens of the last delivered reminder (ADR 0034).
    last_delivered_input_tokens: Option<u64>,
}

impl ReminderState {
    /// Creates a fresh state with no pending enforcement and no delivered reminder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all enforcement and reminder-delivery state.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Returns whether the next step runs under enforcement.
    #[must_use]
    pub const fn is_enforcement_pending(&self) -> bool {
        self.enforcement_pending
    }

    /// Returns how many consecutive non-final enforced steps have failed to compact.
    #[must_use]
    pub const fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// Returns the highest reminder tier already delivered on the current chain.
    #[must_use]
    pub const fn delivered_tier(&self) -> Option<ReminderTier> {
        self.delivered_tier
    }
}

/// The reminder, enforcement, and complete-compaction decision after one completed step.
#[derive(Debug, Clone, PartialEq)]
pub struct ReminderDecision {
    /// Audit-only events to append after the step (`compaction/reminder`, `compaction/violation`).
    pub events: Vec<SessionEvent>,
    /// Ephemeral tail item for the next model request, when a reminder or notice is due.
    pub tail: Option<HistoryItem>,
    /// Complete compaction to run before the next model request, when triggered.
    pub complete: Option<CompactionTrigger>,
}

impl ReminderDecision {
    fn empty() -> Self {
        Self {
            events: Vec::new(),
            tail: None,
            complete: None,
        }
    }
}

/// Inputs for one after-step reminder and enforcement evaluation.
#[derive(Debug, Clone, Copy)]
pub struct AfterStepContext<'a> {
    /// Projection derived after the completed step and its `block/completed`.
    pub projected: &'a ProjectedHistory,
    /// Validated compaction policy, thresholds, and automatic flag.
    pub policy: &'a CompactionPolicy,
    /// Total model native context window `W`.
    pub context_window: u64,
    /// Effective live input budget `E = max(0, W - O - B)`.
    pub effective_input_tokens: u64,
    /// Whether the active provider uses stateful Responses chaining.
    pub stateful: bool,
    /// The step that just completed.
    pub step_id: StepId,
    /// Whether the step ended with a final-text answer that ends the turn.
    pub final_text: bool,
    /// What the step did for enforcement.
    pub outcome: StepCompactionOutcome,
}

/// Evaluates reminders, Option A enforcement, and the complete-compaction trigger after a step.
///
/// The returned `tail` is the ephemeral request-tail reminder or enforced notice for the next
/// request; `events` are audit-only and must be appended after the completed step. A committed
/// effective compaction clears all enforcement state. A final-text answer never logs a violation
/// or triggers complete compaction.
#[must_use]
pub fn evaluate_after_step(
    context: AfterStepContext<'_>,
    state: &mut ReminderState,
) -> ReminderDecision {
    if context.outcome == StepCompactionOutcome::Committed {
        state.reset();
        return ReminderDecision::empty();
    }
    if !context.policy.auto {
        return ReminderDecision::empty();
    }
    if context.final_text {
        // A final-text answer ends the turn: no violation, no extra summarization request, and no
        // reminder tail is logged or marked delivered because the turn discards any tail. The
        // next turn's first request evaluates `evaluate_request_reminder` and still delivers the
        // currently due tier.
        state.enforcement_pending = false;
        state.consecutive_failures = 0;
        return ReminderDecision::empty();
    }
    if state.enforcement_pending {
        let reason = match context.outcome {
            StepCompactionOutcome::Rejected => ViolationReason::InvalidCompaction,
            StepCompactionOutcome::Committed | StepCompactionOutcome::NoAttempt => {
                ViolationReason::NoCompaction
            }
        };
        let violation = SessionEvent::CompactionViolation {
            step_id: context.step_id,
            reason,
        };
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        if state.consecutive_failures >= 2 {
            state.reset();
            return ReminderDecision {
                events: vec![violation],
                tail: None,
                complete: Some(CompactionTrigger::Threshold),
            };
        }
        return ReminderDecision {
            events: vec![violation],
            tail: Some(HistoryItem::RuntimeNotice {
                text: VIOLATION_NOTICE.to_owned(),
            }),
            complete: None,
        };
    }
    reminder_decision(context, state, false)
}

/// Computes the reminder decision for an upcoming request when no after-step decision exists.
///
/// Call this for the first request of a turn and whenever a new stateful chain starts (chain
/// reset, expiry recovery, settings reset, or complete compaction). It never logs violations and
/// never triggers complete compaction, but it does arm enforcement when the fresh usage is at or
/// above the enforce threshold.
#[must_use]
pub fn evaluate_request_reminder(
    projected: &ProjectedHistory,
    policy: &CompactionPolicy,
    context_window: u64,
    effective_input_tokens: u64,
    stateful: bool,
    state: &mut ReminderState,
) -> ReminderDecision {
    let context = AfterStepContext {
        projected,
        policy,
        context_window,
        effective_input_tokens,
        stateful,
        step_id: StepId::nil(),
        final_text: true,
        outcome: StepCompactionOutcome::NoAttempt,
    };
    reminder_decision(context, state, true)
}

/// Shared reminder delivery for fresh exact provider usage.
fn reminder_decision(
    context: AfterStepContext<'_>,
    state: &mut ReminderState,
    suppress_complete: bool,
) -> ReminderDecision {
    if !context.policy.auto {
        return ReminderDecision::empty();
    }
    let Some(input_tokens) = context.projected.last_input_tokens else {
        return ReminderDecision::empty();
    };
    let Some(tier) = context.policy.tier_for(
        Some(input_tokens),
        context.context_window,
        context.effective_input_tokens,
    ) else {
        return ReminderDecision::empty();
    };
    match tier {
        CompactionTier::Complete => {
            if suppress_complete {
                return ReminderDecision::empty();
            }
            ReminderDecision {
                events: Vec::new(),
                tail: None,
                complete: Some(CompactionTrigger::Threshold),
            }
        }
        CompactionTier::Soft | CompactionTier::Hard | CompactionTier::Enforced => {
            let reminder_tier = reminder_tier_for(tier);
            let deliver = should_deliver(
                context.stateful,
                context.projected,
                reminder_tier,
                input_tokens,
                context.policy.reminder_interval_tokens,
                state,
            );
            if reminder_tier == ReminderTier::Enforced && !state.enforcement_pending {
                state.enforcement_pending = true;
                state.consecutive_failures = 0;
            }
            if !deliver {
                return ReminderDecision::empty();
            }
            let message = reminder_message(
                reminder_tier,
                input_tokens,
                context.context_window,
                context.effective_input_tokens,
                context.projected,
            );
            let event = SessionEvent::CompactionReminder {
                tier: reminder_tier,
                message: message.clone(),
                input_tokens,
                effective_input_tokens: context.effective_input_tokens,
                images: context.projected.images,
                compactable: context.projected.compactable_aggregate(),
                summaries: context.projected.summary_aggregate(),
            };
            ReminderDecision {
                events: vec![event],
                tail: Some(HistoryItem::RuntimeNotice { text: message }),
                complete: None,
            }
        }
    }
}

/// Maps a reminder tier from the compaction tier selected by exact provider usage.
const fn reminder_tier_for(tier: CompactionTier) -> ReminderTier {
    match tier {
        CompactionTier::Soft => ReminderTier::Soft,
        CompactionTier::Hard => ReminderTier::Hard,
        CompactionTier::Enforced | CompactionTier::Complete => ReminderTier::Enforced,
    }
}

/// Returns whether the reminder should be delivered on the upcoming request.
fn should_deliver(
    stateful: bool,
    projected: &ProjectedHistory,
    tier: ReminderTier,
    input_tokens: u64,
    interval_tokens: u64,
    state: &mut ReminderState,
) -> bool {
    if !stateful {
        // Stateless requests resend the whole history, so the reminder is repeated only when the
        // tier rises or the context grew by the configured token interval (ADR 0034).
        let repeat = match (state.delivered_tier, state.last_delivered_input_tokens) {
            (Some(delivered), Some(last)) => {
                reminder_rank(tier) > reminder_rank(delivered)
                    || input_tokens >= last.saturating_add(interval_tokens)
            }
            _ => true,
        };
        if repeat {
            state.delivered_tier = Some(tier);
            state.last_delivered_input_tokens = Some(input_tokens);
        }
        return repeat;
    }
    let continuation = projected
        .chain_tip
        .as_ref()
        .filter(|_| projected.chain_reset_needed.is_none())
        .map(|tip| tip.chain_id);
    if let Some(chain_id) = continuation {
        if state.delivered_chain != Some(chain_id) {
            if state.new_chain_delivered {
                state.delivered_chain = Some(chain_id);
                state.new_chain_delivered = false;
            } else {
                state.delivered_chain = Some(chain_id);
                state.delivered_tier = None;
            }
        }
        let deliver = state
            .delivered_tier
            .is_none_or(|delivered| reminder_rank(tier) > reminder_rank(delivered));
        if deliver {
            state.delivered_tier = Some(tier);
        }
        deliver
    } else {
        let deliver = if state.new_chain_delivered {
            state
                .delivered_tier
                .is_none_or(|delivered| reminder_rank(tier) > reminder_rank(delivered))
        } else {
            true
        };
        if deliver {
            state.new_chain_delivered = true;
            state.delivered_chain = None;
            state.delivered_tier = Some(tier);
        }
        deliver
    }
}

/// Orders the three reminder tiers from least to most urgent.
const fn reminder_rank(tier: ReminderTier) -> u8 {
    match tier {
        ReminderTier::Soft => 1,
        ReminderTier::Hard => 2,
        ReminderTier::Enforced => 3,
    }
}

/// Builds the deterministic reminder text for a tier and the current projected aggregates.
fn reminder_message(
    tier: ReminderTier,
    input_tokens: u64,
    context_window: u64,
    effective_input_tokens: u64,
    projected: &ProjectedHistory,
) -> String {
    let percent = input_tokens
        .saturating_mul(100)
        .checked_div(context_window)
        .unwrap_or(100);
    let remaining_live = effective_input_tokens.saturating_sub(input_tokens);
    let compactable = projected.compactable_aggregate();
    let blocks = match (compactable.from(), compactable.to()) {
        (Some(from), Some(to)) => format!(
            "blocks {}..{} ({} blocks, {} chars, {} tool results)",
            from.as_u64(),
            to.as_u64(),
            compactable.count,
            compactable.chars,
            compactable.tool_results
        ),
        _ => format!(
            "no live blocks ({} chars, {} tool results)",
            compactable.chars, compactable.tool_results
        ),
    };
    let summaries = projected.summary_aggregate();
    let images = projected.images;
    let header = match tier {
        ReminderTier::Soft => format!(
            "Context usage is {input_tokens} of {context_window} context tokens ({percent}%; live input budget {effective_input_tokens}, {remaining_live} remaining). You may compact closed work with tools.context.compact(...) when the rubric allows."
        ),
        ReminderTier::Hard => format!(
            "Context usage is {input_tokens} of {context_window} context tokens ({percent}%; live input budget {effective_input_tokens}, {remaining_live} remaining). Hard push: compact closed work now with tools.context.compact(...) before the window tightens further."
        ),
        ReminderTier::Enforced => format!(
            "Context usage is {input_tokens} of {context_window} context tokens ({percent}%; live input budget {effective_input_tokens}, {remaining_live} remaining). Compaction enforcement is active for the next step: you must commit a valid, effective tools.context.compact(...) in that step. Rejected or no-op calls do not count. If the step ends without a committed compaction, a compaction violation is logged and complete compaction will run automatically after one more failing step."
        ),
    };
    let cache = match projected.last_cached_input_tokens {
        Some(cached) => format!(
            "; last request cached {cached} of {input_tokens} input tokens (a compaction resets the cached prefix, so the next request re-reads the retained context uncached)"
        ),
        None => String::new(),
    };
    format!(
        "{header}\nCurrent context: {blocks}; summaries: {} ({} chars); images: {} ({} bytes){cache}.\n{CONTEXT_HINTS}\n{RUBRIC}",
        summaries.count, summaries.chars, images.count, images.bytes
    )
}

#[cfg(test)]
mod tests {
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
}
