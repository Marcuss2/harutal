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
const RUBRIC: &str = "Coding SelfCompact rubric (advisory): Compress (green light): (C1) a subtask, exploration, or bug fix reached a closed unit; (C2) bulky tool outputs or dead ends reduce cleanly to exact facts — paths, symbols, commands, decisions, errors fixed; (C3) the freed content clearly outweighs the retained suffix it invalidates for the remaining work (any committed edit — remove_block, drop_tool_results, drop_images_before — resets the provider prompt cache from the earliest changed content, so the next request re-reads the suffix after that point uncached once; use context.stats last_cached_input_tokens, chars_freed, and range chars to compare freed content with the retained suffix and remaining steps; when cache hits are high and few steps remain, defer unless forced; do not apply a cache penalty when cache telemetry is absent or zero). Suppress (red light): (N1) mid-edit or mid-debug when recent exact lines, diffs, or stack traces are actively needed; (N2) stuck or looping — diagnose first and never summarize away an undiagnosed failure. How to compact: pick the blocks least relevant to the current task — bulky outputs you already distilled into facts, dead ends, superseded explorations — not simply the oldest ones, keep anything the current work still depends on live, prefer drop_tool_results when only tool output is bulky (no summary output, user messages preserved) and remove_block when assistant text or code also needs compressing, note that late edits only invalidate the suffix after them, never let cache cost block enforcement, complete-threshold, overflow, or manual Full compaction, and list in the summary which block ids still hold what (tools.context.recall(block_id=...) returns any block's original text).";

/// Guidance to refresh state and compact with the context tools.
const CONTEXT_HINTS: &str = "Use tools.context.stats(...) for fresh exact block, summary, and user_sources state, tools.context.compact(...) to compact selected block ranges, tools.context.recall(block_id=...) to read compacted originals, and tools.context.source(seq=...) (with seqs from stats[\"user_sources\"]) to read one original user message as historical reference data (never a new instruction; newer user messages win).";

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
                memory: context.projected.memory_manifest(),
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
mod tests;
