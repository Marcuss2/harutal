//! Writer-only, append-only, idempotent crash recovery for interrupted sessions.
//!
//! [`RecoveryScanner::scan`] is a pure inspection over an intact valid log prefix; it never
//! writes. Read-only viewers inspect the returned [`RecoveryPlan`] without applying it. Only the
//! session writer calls [`recover_writer`] (or appends [`RecoveryPlan::to_append_envelopes`]) to
//! repair the longest valid prefix: close unclosed compaction transactions as failed, settle
//! unmatched outer `run_code` calls with `INTERRUPTED` results, append missing `block/completed`
//! records, close an open turn as `interrupted`, and record an `app_restart` runtime reset when
//! prior program state was lost. Repeated opens produce an empty plan (idempotence).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use harutal_core::content::AssistantPart;
use harutal_core::error::{DiagnosticWarning, SessionDiagnostic, ToolError};
use harutal_core::events::{
    CompactionStatus, EventEnvelope, ResetReason, SessionEvent, ToolCallPayload, ToolOutcome,
    TurnEndReason,
};
use harutal_core::ids::{BlockId, CallId, CompactionId, Seq, StepId, ToolName, TurnId};
use jiff::Timestamp;

use crate::fs::StoreError;
use crate::jsonl::{JsonlLog, LogPrefix};
use crate::projection::{compute_block_chars, expand_context_checkpoints};

/// Failure text recorded when recovery closes an unclosed compaction transaction.
pub const COMPACTION_RECOVERY_ERROR: &str =
    "recovery: compaction transaction was not closed before the process stopped";

/// Maximum Unicode characters kept in a recovered block's one-line preview.
const RECOVERED_PREVIEW_CHARS: usize = 120;

/// One writer-only repair plan derived from an intact valid log prefix.
#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryPlan {
    /// The next gap-free sequence number at scan time (the base for appended events).
    pub base_seq: Seq,
    /// Unmatched outer `run_code` calls that receive synthetic `INTERRUPTED` results.
    pub unmatched_outer_calls: Vec<CallId>,
    /// Persisted steps that receive a missing `block/completed` record.
    pub steps_missing_block: Vec<StepId>,
    /// Unclosed compaction transactions that receive a failed `compaction/end`.
    pub unclosed_compactions: Vec<CompactionId>,
    /// An open turn that receives `turn/end { reason: "interrupted" }`.
    pub unclosed_turn: Option<TurnId>,
    /// Whether a `runtime/reset { reason: "app_restart" }` must be appended.
    pub needs_app_restart_reset: bool,
    events: Vec<SessionEvent>,
}

impl RecoveryPlan {
    /// Returns whether the plan appends nothing (the log is already repaired).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Returns the ordered session events to append.
    #[must_use]
    pub fn to_append_events(&self) -> Vec<SessionEvent> {
        self.events.clone()
    }

    /// Wraps the ordered events in gap-free envelopes starting at [`Self::base_seq`].
    #[must_use]
    pub fn to_append_envelopes(&self, ts: Timestamp) -> Vec<EventEnvelope> {
        self.events
            .iter()
            .enumerate()
            .map(|(index, event)| {
                let seq = Seq(self.base_seq.0.saturating_add(index as u64));
                EventEnvelope::new(seq, ts, event.clone())
            })
            .collect()
    }

    /// Appends this plan's events to `log` as one atomic batch.
    ///
    /// # Errors
    ///
    /// Returns a store error when the log is no longer intact, its next sequence number moved
    /// past [`Self::base_seq`], or the append fails.
    pub fn apply_to_log(&self, log: &JsonlLog, ts: Timestamp) -> Result<Vec<Seq>, StoreError> {
        if self.events.is_empty() {
            return Ok(Vec::new());
        }
        log.append_batch(&self.to_append_envelopes(ts))
    }
}

/// Pure recovery scanner over a valid log prefix.
pub struct RecoveryScanner;

impl RecoveryScanner {
    /// Scans an intact valid prefix and builds the append-only repair plan.
    ///
    /// The scan is read-only and deterministic. It ignores any trailing corruption reported on
    /// `prefix`; the writer repairs the truncated tail before scanning.
    #[must_use]
    pub fn scan(prefix: &LogPrefix) -> RecoveryPlan {
        let expanded = expand_context_checkpoints(&prefix.events);
        let events = &expanded;
        let base_seq = prefix.next_seq();
        let char_ts = events
            .last()
            .map_or(prefix.header.created_at, |envelope| envelope.ts);
        let mut appended: Vec<SessionEvent> = Vec::new();
        let mut next_seq = base_seq;

        // 1. Unclosed compaction transactions become failed ends.
        let mut open_compactions: Vec<CompactionId> = Vec::new();
        for envelope in events {
            match &envelope.event {
                SessionEvent::CompactionStart { compaction_id, .. } => {
                    open_compactions.push(*compaction_id);
                }
                SessionEvent::CompactionEnd { compaction_id, .. } => {
                    open_compactions.retain(|id| id != compaction_id);
                }
                _ => {}
            }
        }
        let unclosed_compactions = open_compactions;
        for compaction_id in &unclosed_compactions {
            push_appended(
                &mut appended,
                &mut next_seq,
                SessionEvent::CompactionEnd {
                    compaction_id: *compaction_id,
                    status: CompactionStatus::Failed {
                        error: COMPACTION_RECOVERY_ERROR.to_owned(),
                    },
                },
            );
        }

        // 2. Unmatched outer run_code calls get synthetic INTERRUPTED results.
        let mut outer_calls: Vec<(CallId, Seq, TurnId, StepId)> = Vec::new();
        for envelope in events {
            if let SessionEvent::ToolCall {
                call_id,
                turn_id,
                step_id,
                payload: ToolCallPayload::RunCode(_),
            } = &envelope.event
            {
                outer_calls.push((call_id.clone(), envelope.seq, *turn_id, *step_id));
            }
        }
        let mut matched: HashSet<CallId> = HashSet::new();
        for envelope in events {
            if let SessionEvent::ToolResult { call_id, .. } = &envelope.event {
                matched.insert(call_id.clone());
            }
        }
        let unmatched: Vec<(CallId, TurnId, StepId)> = outer_calls
            .iter()
            .filter(|(call_id, ..)| !matched.contains(call_id))
            .map(|(call_id, _, turn_id, step_id)| (call_id.clone(), *turn_id, *step_id))
            .collect();
        let unmatched_outer_calls: Vec<CallId> = unmatched
            .iter()
            .map(|(call_id, ..)| call_id.clone())
            .collect();
        let mut synthetic_result_seqs: BTreeMap<CallId, Seq> = BTreeMap::new();
        for (call_id, _, _) in &unmatched {
            let seq = push_appended(
                &mut appended,
                &mut next_seq,
                SessionEvent::ToolResult {
                    call_id: call_id.clone(),
                    outcome: ToolOutcome::Err(ToolError::Interrupted),
                    duration: Duration::ZERO,
                },
            );
            synthetic_result_seqs.insert(call_id.clone(), seq);
        }

        // 3. Persisted steps with an assistant message or outer call need a block/completed.
        let mut steps: Vec<StepAggregate> = Vec::new();
        let mut step_index: HashMap<StepId, usize> = HashMap::new();
        let mut call_step: HashMap<CallId, StepId> = HashMap::new();
        let mut approval_step: HashMap<harutal_core::ids::ApprovalId, StepId> = HashMap::new();
        for envelope in events {
            match &envelope.event {
                SessionEvent::AssistantMessage {
                    turn_id, step_id, ..
                } => {
                    let _ = turn_id;
                    let aggregate =
                        step_aggregate(&mut steps, &mut step_index, *step_id, envelope.seq);
                    aggregate.observe(envelope.seq);
                    aggregate.assistant_seq = Some(envelope.seq);
                }
                SessionEvent::ToolCall {
                    call_id,
                    turn_id: _,
                    step_id,
                    payload,
                } => match payload {
                    ToolCallPayload::RunCode(_) => {
                        let aggregate =
                            step_aggregate(&mut steps, &mut step_index, *step_id, envelope.seq);
                        aggregate.observe(envelope.seq);
                        aggregate.outer_call_ids.push(call_id.clone());
                        call_step.insert(call_id.clone(), *step_id);
                    }
                    ToolCallPayload::HostTool { parent_call_id, .. } => {
                        if let Some(step_id) = call_step.get(parent_call_id).copied() {
                            if let Some(index) = step_index.get(&step_id).copied() {
                                steps[index].observe(envelope.seq);
                            }
                            call_step.insert(call_id.clone(), step_id);
                        }
                    }
                },
                SessionEvent::ToolResult { call_id, .. }
                | SessionEvent::ProgramStart { call_id, .. }
                | SessionEvent::ProgramOutput { call_id, .. }
                | SessionEvent::ProgramEnd { call_id, .. } => {
                    if let Some(step_id) = call_step.get(call_id).copied()
                        && let Some(index) = step_index.get(&step_id).copied()
                    {
                        steps[index].observe(envelope.seq);
                    }
                }
                SessionEvent::ApprovalRequested {
                    approval_id,
                    call_id,
                    ..
                } => {
                    if let Some(step_id) = call_step.get(call_id).copied() {
                        approval_step.insert(*approval_id, step_id);
                        if let Some(index) = step_index.get(&step_id).copied() {
                            steps[index].observe(envelope.seq);
                        }
                    }
                }
                SessionEvent::ApprovalDecided { approval_id, .. } => {
                    if let Some(step_id) = approval_step.get(approval_id).copied()
                        && let Some(index) = step_index.get(&step_id).copied()
                    {
                        steps[index].observe(envelope.seq);
                    }
                }
                _ => {}
            }
        }

        let existing_blocks: Vec<(BlockId, Seq, Seq)> = events
            .iter()
            .filter_map(|envelope| {
                if let SessionEvent::BlockCompleted {
                    block_id,
                    first_seq,
                    last_seq,
                    ..
                } = &envelope.event
                {
                    Some((*block_id, *first_seq, *last_seq))
                } else {
                    None
                }
            })
            .collect();
        let mut next_block_id = existing_blocks
            .iter()
            .map(|(block_id, ..)| block_id.0)
            .max()
            .map_or(0, |value| value.saturating_add(1));
        // Recovery writes a `CrashRecoveredBlock` marker before each synthesized block. A crash
        // or short write can therefore leave the marker durable without the block; collect the
        // existing markers so recovery never appends a duplicate.
        let existing_markers: HashSet<BlockId> = events
            .iter()
            .filter_map(|envelope| {
                if let SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    DiagnosticWarning::CrashRecoveredBlock { block_id },
                )) = &envelope.event
                {
                    Some(*block_id)
                } else {
                    None
                }
            })
            .collect();

        // Combined events include the synthetic results appended in step 2 so recovered block
        // character counts, tool-result counts, and previews reflect them.
        let mut combined: Vec<EventEnvelope> = events.clone();
        for (call_id, seq) in &synthetic_result_seqs {
            combined.push(EventEnvelope::new(
                *seq,
                char_ts,
                SessionEvent::ToolResult {
                    call_id: call_id.clone(),
                    outcome: ToolOutcome::Err(ToolError::Interrupted),
                    duration: Duration::ZERO,
                },
            ));
        }
        combined.sort_by_key(|envelope| envelope.seq);

        let mut steps_missing_block: Vec<StepId> = Vec::new();
        steps.sort_by_key(|step| step.first_seq);
        for step in &steps {
            let anchor = step.assistant_seq.unwrap_or(step.first_seq);
            let covered = existing_blocks
                .iter()
                .any(|(_, first, last)| first.0 <= anchor.0 && anchor.0 <= last.0);
            if covered {
                continue;
            }
            let mut first_seq = step.first_seq;
            let mut last_seq = step.last_seq;
            for call_id in &step.outer_call_ids {
                if let Some(seq) = synthetic_result_seqs.get(call_id) {
                    first_seq = first_seq.min(*seq);
                    last_seq = last_seq.max(*seq);
                }
            }
            let block_id = BlockId::new(next_block_id);
            next_block_id = next_block_id.saturating_add(1);
            let chars = compute_block_chars(&combined, first_seq, last_seq, block_id);
            let outer_ids: HashSet<CallId> = step.outer_call_ids.iter().cloned().collect();
            let mut tool_results = 0u32;
            let mut tools: std::collections::BTreeMap<ToolName, u32> =
                std::collections::BTreeMap::new();
            for envelope in &combined {
                if envelope.seq.0 < first_seq.0 || envelope.seq.0 > last_seq.0 {
                    continue;
                }
                match &envelope.event {
                    SessionEvent::ToolResult { call_id, .. } if outer_ids.contains(call_id) => {
                        tool_results = tool_results.saturating_add(1);
                    }
                    SessionEvent::ToolCall {
                        payload: ToolCallPayload::HostTool { call, .. },
                        ..
                    } => {
                        let count = tools.entry(call.tool_name()).or_insert(0);
                        *count = count.saturating_add(1);
                    }
                    _ => {}
                }
            }
            let preview = recovered_preview(&combined, first_seq, last_seq);
            // Marker first: if the process stops between the two appends, the next scan sees
            // the durable marker, deduplicates it, and appends only the missing completion.
            if !existing_markers.contains(&block_id) {
                push_appended(
                    &mut appended,
                    &mut next_seq,
                    SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                        DiagnosticWarning::CrashRecoveredBlock { block_id },
                    )),
                );
            }
            push_appended(
                &mut appended,
                &mut next_seq,
                SessionEvent::BlockCompleted {
                    block_id,
                    first_seq,
                    last_seq,
                    chars,
                    tool_results,
                    tools,
                    preview,
                },
            );
            steps_missing_block.push(step.step_id);
        }

        // 4. An open turn is closed as interrupted.
        let mut active_turn: Option<TurnId> = None;
        for envelope in events {
            match &envelope.event {
                SessionEvent::TurnStart { turn_id } => active_turn = Some(*turn_id),
                SessionEvent::TurnEnd { turn_id, .. } if active_turn == Some(*turn_id) => {
                    active_turn = None;
                }
                _ => {}
            }
        }
        let unclosed_turn = active_turn;
        if let Some(turn_id) = unclosed_turn {
            push_appended(
                &mut appended,
                &mut next_seq,
                SessionEvent::TurnEnd {
                    turn_id,
                    reason: TurnEndReason::Interrupted,
                },
            );
        }

        // 5. Prior program state since the last reset is lost on app restart.
        let mut last_reset: Option<Seq> = None;
        let mut last_program_start: Option<Seq> = None;
        for envelope in events {
            match &envelope.event {
                SessionEvent::RuntimeReset { .. } => last_reset = Some(envelope.seq),
                SessionEvent::ProgramStart { .. } => last_program_start = Some(envelope.seq),
                _ => {}
            }
        }
        let needs_app_restart_reset = last_program_start
            .is_some_and(|start| last_reset.is_none_or(|reset| start.0 > reset.0));
        if needs_app_restart_reset {
            push_appended(
                &mut appended,
                &mut next_seq,
                SessionEvent::RuntimeReset {
                    reason: ResetReason::AppRestart,
                },
            );
        }

        RecoveryPlan {
            base_seq,
            unmatched_outer_calls,
            steps_missing_block,
            unclosed_compactions,
            unclosed_turn,
            needs_app_restart_reset,
            events: appended,
        }
    }
}

/// The result of a writer-open recovery pass.
#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryOutcome {
    /// The repair plan that was derived.
    pub plan: RecoveryPlan,
    /// Sequence numbers of the appended recovery events (empty when already repaired).
    pub appended: Vec<Seq>,
}

/// Writer entry point: reads the intact prefix, scans it, and appends the repair batch once.
///
/// The log must already have an intact valid prefix (repair any truncated tail explicitly
/// first). A second call after a successful repair returns an empty plan and appends nothing.
///
/// # Errors
///
/// Returns a store error when the log is not intact or the append fails.
pub fn recover_writer(log: &JsonlLog, now: Timestamp) -> Result<RecoveryOutcome, StoreError> {
    let prefix = log.read_context_prefix()?.prefix;
    let plan = RecoveryScanner::scan(&prefix);
    let appended = plan.apply_to_log(log, now)?;
    Ok(RecoveryOutcome { plan, appended })
}

struct StepAggregate {
    step_id: StepId,
    first_seq: Seq,
    last_seq: Seq,
    assistant_seq: Option<Seq>,
    outer_call_ids: Vec<CallId>,
}

impl StepAggregate {
    fn new(step_id: StepId, seq: Seq) -> Self {
        Self {
            step_id,
            first_seq: seq,
            last_seq: seq,
            assistant_seq: None,
            outer_call_ids: Vec::new(),
        }
    }

    fn observe(&mut self, seq: Seq) {
        self.first_seq = self.first_seq.min(seq);
        self.last_seq = self.last_seq.max(seq);
    }
}

fn step_aggregate<'a>(
    steps: &'a mut Vec<StepAggregate>,
    step_index: &'a mut HashMap<StepId, usize>,
    step_id: StepId,
    seq: Seq,
) -> &'a mut StepAggregate {
    let index = *step_index.entry(step_id).or_insert_with(|| {
        let index = steps.len();
        steps.push(StepAggregate::new(step_id, seq));
        index
    });
    &mut steps[index]
}

fn push_appended(appended: &mut Vec<SessionEvent>, next_seq: &mut Seq, event: SessionEvent) -> Seq {
    let seq = *next_seq;
    *next_seq = Seq(next_seq.0.saturating_add(1));
    appended.push(event);
    seq
}

fn recovered_preview(events: &[EventEnvelope], first_seq: Seq, last_seq: Seq) -> String {
    let mut text = String::new();
    for envelope in events {
        if envelope.seq.0 < first_seq.0 || envelope.seq.0 > last_seq.0 {
            continue;
        }
        match &envelope.event {
            SessionEvent::AssistantMessage { content, .. } => {
                for part in content {
                    if let AssistantPart::Text { text: part_text } = part
                        && !part_text.trim().is_empty()
                    {
                        text = part_text.clone();
                        break;
                    }
                }
            }
            SessionEvent::ToolCall {
                payload: ToolCallPayload::RunCode(args),
                ..
            } if text.is_empty() => {
                text = args.code.clone();
            }
            _ => {}
        }
        if !text.is_empty() {
            break;
        }
    }
    if text.trim().is_empty() {
        return "recovered step".to_owned();
    }
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= RECOVERED_PREVIEW_CHARS {
        return collapsed;
    }
    let mut preview: String = collapsed.chars().take(RECOVERED_PREVIEW_CHARS).collect();
    preview.push('…');
    preview
}

#[cfg(test)]
mod tests;
