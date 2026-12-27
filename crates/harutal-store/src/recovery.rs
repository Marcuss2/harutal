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
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use harutal_core::content::{
        AssistantPart, OpaqueProviderPayload, OriginIdentity, ProviderItem, UserContentPart,
    };
    use harutal_core::events::{
        CompactionStatus, CompactionTrigger, EventEnvelope, SessionEvent, SessionHeader,
        ToolCallPayload, ToolOutcome, ToolResultPayload, TurnEndReason,
    };
    use harutal_core::ids::{
        ApiProtocol, BaseUrl, BlockId, BlockRange, CallId, CompactionId, ModelId, ProviderId, Seq,
        StepId, TurnId,
    };
    use harutal_core::llm::HistoryItem;
    use harutal_core::tools::{FsListArgs, HostToolCall, RunCodeArgs};
    use serde_json::json;

    use super::*;
    use crate::fs::SessionDir;
    use crate::jsonl::JsonlLog;
    use crate::projection::ProjectionEngine;

    const TS: &str = "2026-01-02T03:04:05.006Z";
    const SESSION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11";
    const TURN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12";
    const STEP_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c13";
    const COMPACTION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c16";

    fn ts() -> Timestamp {
        TS.parse().unwrap()
    }

    fn session_id() -> harutal_core::ids::SessionId {
        SESSION_ID.parse().unwrap()
    }

    fn turn_id() -> TurnId {
        TURN_ID.parse().unwrap()
    }

    fn step_id() -> StepId {
        STEP_ID.parse().unwrap()
    }

    fn compaction_id() -> CompactionId {
        COMPACTION_ID.parse().unwrap()
    }

    fn call_id(value: &str) -> CallId {
        CallId::try_new(value.to_owned()).unwrap()
    }

    fn header() -> SessionHeader {
        SessionHeader::new(
            session_id(),
            ts(),
            std::path::PathBuf::from("/workspace"),
            "0.0.0",
        )
    }

    fn origin() -> OriginIdentity {
        OriginIdentity {
            provider: ProviderId::try_new("deepseek".to_owned()).unwrap(),
            base_url: BaseUrl::parse("https://api.deepseek.com/v1").unwrap(),
            model: ModelId::try_new("deepseek-v4".to_owned()).unwrap(),
            api: ApiProtocol::Responses,
            prompt_sha256: harutal_core::ids::Sha256Digest::from_array([0xab; 32]),
            sdk_sha256: harutal_core::ids::Sha256Digest::from_array([0xcd; 32]),
        }
    }

    fn provider_item() -> ProviderItem {
        ProviderItem {
            origin: origin(),
            payload: OpaqueProviderPayload::from(json!({"type": "reasoning"})),
        }
    }

    struct LogBuilder {
        events: Vec<SessionEvent>,
    }

    impl LogBuilder {
        fn new() -> Self {
            Self { events: Vec::new() }
        }

        fn push(&mut self, event: SessionEvent) -> Seq {
            let seq = Seq(self.events.len() as u64);
            self.events.push(event);
            seq
        }

        fn envelopes(&self) -> Vec<EventEnvelope> {
            self.events
                .iter()
                .enumerate()
                .map(|(index, event)| EventEnvelope::new(Seq(index as u64), ts(), event.clone()))
                .collect()
        }
    }

    fn prefix_of(events: Vec<EventEnvelope>) -> LogPrefix {
        LogPrefix {
            header: header(),
            events,
            valid_bytes: 0,
            total_bytes: 0,
            trailing: None,
        }
    }

    fn apply_plan(prefix: &LogPrefix, plan: &RecoveryPlan) -> LogPrefix {
        let mut events = prefix.events.clone();
        events.extend(plan.to_append_envelopes(ts()));
        prefix_of(events)
    }

    fn user_message(text: &str) -> SessionEvent {
        SessionEvent::UserMessage {
            turn_id: turn_id(),
            content: vec![UserContentPart::Text {
                text: text.to_owned(),
            }],
        }
    }

    fn assistant_message(text: &str, items: Vec<ProviderItem>) -> SessionEvent {
        SessionEvent::AssistantMessage {
            turn_id: turn_id(),
            step_id: step_id(),
            content: vec![AssistantPart::Text {
                text: text.to_owned(),
            }],
            provider_items: items,
            finish_reason: None,
        }
    }

    fn run_code_call(call: &str, code: &str) -> SessionEvent {
        SessionEvent::ToolCall {
            call_id: call_id(call),
            turn_id: turn_id(),
            step_id: step_id(),
            payload: ToolCallPayload::RunCode(RunCodeArgs {
                code: code.to_owned(),
                timeout: None,
            }),
        }
    }

    fn nested_call(parent: &str, call: &str) -> SessionEvent {
        SessionEvent::ToolCall {
            call_id: call_id(call),
            turn_id: turn_id(),
            step_id: step_id(),
            payload: ToolCallPayload::HostTool {
                parent_call_id: call_id(parent),
                call: HostToolCall::FsList(FsListArgs { path: None }),
            },
        }
    }

    fn tool_result_ok(call: &str, text: &str) -> SessionEvent {
        SessionEvent::ToolResult {
            call_id: call_id(call),
            outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                text: text.to_owned(),
            }),
            duration: Duration::ZERO,
        }
    }

    fn block_completed(block_id: u64, first: Seq, last: Seq, tool_results: u32) -> SessionEvent {
        SessionEvent::BlockCompleted {
            block_id: BlockId::new(block_id),
            first_seq: first,
            last_seq: last,
            chars: 0,
            tool_results,
            tools: BTreeMap::new(),
            preview: "preview".to_owned(),
        }
    }

    #[test]
    fn unclosed_compaction_is_failed_and_ignored_by_projection() {
        let mut log = LogBuilder::new();
        log.push(user_message("hi"));
        log.push(SessionEvent::CompactionStart {
            compaction_id: compaction_id(),
            trigger: CompactionTrigger::ModelBlocks,
        });
        log.push(SessionEvent::CompactionSummary {
            compaction_id: compaction_id(),
            block_range: BlockRange {
                from: BlockId::new(0),
                to: BlockId::new(0),
            },
            anchor_seq: Seq(0),
            shadowed_seqs: vec![Seq(0)],
            text: "partial summary".to_owned(),
            chars: 15,
            chars_freed: None,
            model: None,
        });
        let events = log.envelopes();
        let prefix = prefix_of(events.clone());
        let plan = RecoveryScanner::scan(&prefix);
        assert_eq!(plan.unclosed_compactions, vec![compaction_id()]);
        assert_eq!(plan.unmatched_outer_calls, Vec::<CallId>::new());
        assert!(plan.steps_missing_block.is_empty());
        assert_eq!(plan.unclosed_turn, None);
        assert!(!plan.needs_app_restart_reset);
        assert_eq!(plan.to_append_events().len(), 1);
        assert!(matches!(
            &plan.to_append_events()[0],
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Failed { .. },
                ..
            }
        ));
        // Before recovery the partial summary is inactive and history is readable.
        let history = ProjectionEngine::derive_model_history(&events, &origin(), None);
        assert_eq!(history.items.len(), 1);
        assert!(history.live_summaries.is_empty());
        let after = apply_plan(&prefix, &plan);
        let second = RecoveryScanner::scan(&after);
        assert!(second.is_empty());
        let history = ProjectionEngine::derive_model_history(&after.events, &origin(), None);
        assert!(history.live_summaries.is_empty());
        assert!(matches!(
            after.events.last().unwrap().event,
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Failed { .. },
                ..
            }
        ));
    }

    #[test]
    fn recovery_settles_unmatched_outer_calls_not_nested_calls() {
        let mut log = LogBuilder::new();
        log.push(SessionEvent::TurnStart { turn_id: turn_id() });
        log.push(user_message("crash"));
        let assistant_seq = log.push(assistant_message("recovering", vec![provider_item()]));
        log.push(run_code_call("call_outer", "print(1)"));
        log.push(nested_call("call_outer", "call_nested"));
        log.push(SessionEvent::ProgramStart {
            call_id: call_id("call_outer"),
            code: "print(1)".to_owned(),
            timeout: Duration::from_secs(30),
        });
        let prefix = prefix_of(log.envelopes());
        let plan = RecoveryScanner::scan(&prefix);
        assert_eq!(plan.base_seq, Seq(6));
        assert_eq!(plan.unmatched_outer_calls, vec![call_id("call_outer")]);
        assert_eq!(plan.steps_missing_block, vec![step_id()]);
        assert_eq!(plan.unclosed_turn, Some(turn_id()));
        assert!(plan.needs_app_restart_reset);
        let appended = plan.to_append_events();
        assert_eq!(appended.len(), 5);
        let outer_call = call_id("call_outer");
        assert!(matches!(
            &appended[0],
            SessionEvent::ToolResult {
                call_id,
                outcome: ToolOutcome::Err(ToolError::Interrupted),
                ..
            } if *call_id == outer_call
        ));
        let SessionEvent::BlockCompleted {
            block_id,
            first_seq,
            last_seq,
            chars,
            tool_results,
            tools,
            preview,
        } = &appended[2]
        else {
            panic!("expected block completion");
        };
        assert_eq!(*block_id, BlockId::new(0));
        assert_eq!(*first_seq, assistant_seq);
        assert_eq!(*last_seq, Seq(6));
        assert!(*chars > 0);
        assert_eq!(*tool_results, 1);
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools.get(&harutal_core::ids::ToolName::try_new("fs.list".to_owned()).unwrap()),
            Some(&1)
        );
        assert_eq!(preview, "recovering");
        assert!(matches!(
            &appended[1],
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::CrashRecoveredBlock { block_id }
            )) if *block_id == BlockId::new(0)
        ));
        assert!(matches!(
            &appended[3],
            SessionEvent::TurnEnd {
                reason: TurnEndReason::Interrupted,
                ..
            }
        ));
        assert!(matches!(
            &appended[4],
            SessionEvent::RuntimeReset {
                reason: ResetReason::AppRestart
            }
        ));
        let after = apply_plan(&prefix, &plan);
        assert!(RecoveryScanner::scan(&after).is_empty());
        // Nested calls never receive synthetic results.
        let nested_call_id = call_id("call_nested");
        let nested_results = after
            .events
            .iter()
            .filter(|env| {
                matches!(
                    &env.event,
                    SessionEvent::ToolResult { call_id, .. } if *call_id == nested_call_id
                )
            })
            .count();
        assert_eq!(nested_results, 0);
        let history = ProjectionEngine::derive_model_history(&after.events, &origin(), None);
        assert_eq!(history.live_blocks.len(), 1);
        assert_eq!(history.live_blocks[0].block_id, BlockId::new(0));
        assert_eq!(history.live_blocks[0].tool_results, 1);
        let result = history
            .items
            .iter()
            .find_map(|item| match item {
                HistoryItem::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .unwrap();
        assert!(result.contains("INTERRUPTED"));
        assert!(result.ends_with("[block 0]"));
        let provider_items = history
            .items
            .iter()
            .find_map(|item| match item {
                HistoryItem::Assistant { provider_items, .. } => Some(provider_items.len()),
                _ => None,
            })
            .unwrap();
        assert_eq!(provider_items, 0);
    }

    #[test]
    fn recovery_handles_every_crash_window_idempotently() {
        // (a) final-text assistant message committed, no block, no turn end.
        let mut final_text = LogBuilder::new();
        final_text.push(SessionEvent::TurnStart { turn_id: turn_id() });
        final_text.push(user_message("question"));
        let assistant_seq = final_text.push(assistant_message("final answer", Vec::new()));
        let prefix = prefix_of(final_text.envelopes());
        let plan = RecoveryScanner::scan(&prefix);
        assert!(plan.unmatched_outer_calls.is_empty());
        assert_eq!(plan.steps_missing_block, vec![step_id()]);
        assert_eq!(plan.unclosed_turn, Some(turn_id()));
        assert!(!plan.needs_app_restart_reset);
        let appended = plan.to_append_events();
        assert_eq!(appended.len(), 3);
        let SessionEvent::BlockCompleted {
            first_seq,
            last_seq,
            chars,
            tool_results,
            preview,
            ..
        } = &appended[1]
        else {
            panic!("expected block completion");
        };
        assert_eq!(*first_seq, assistant_seq);
        assert_eq!(*last_seq, assistant_seq);
        assert_eq!(*chars, "final answer".chars().count() as u64);
        assert_eq!(*tool_results, 0);
        assert_eq!(preview, "final answer");
        assert!(matches!(
            &appended[0],
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::CrashRecoveredBlock { block_id }
            )) if *block_id == BlockId::new(0)
        ));
        assert!(matches!(appended[2], SessionEvent::TurnEnd { .. }));
        let after = apply_plan(&prefix, &plan);
        assert!(RecoveryScanner::scan(&after).is_empty());

        // (b) tool result committed, block and turn end missing.
        let mut tool_done = LogBuilder::new();
        tool_done.push(SessionEvent::TurnStart { turn_id: turn_id() });
        tool_done.push(user_message("run"));
        let assistant_seq = tool_done.push(assistant_message("working", Vec::new()));
        tool_done.push(run_code_call("call_1", "print(1)"));
        let result_seq = tool_done.push(tool_result_ok("call_1", "done"));
        let prefix = prefix_of(tool_done.envelopes());
        let plan = RecoveryScanner::scan(&prefix);
        assert!(plan.unmatched_outer_calls.is_empty());
        assert_eq!(plan.steps_missing_block, vec![step_id()]);
        assert_eq!(plan.unclosed_turn, Some(turn_id()));
        let appended = plan.to_append_events();
        assert_eq!(appended.len(), 3);
        let SessionEvent::BlockCompleted {
            first_seq,
            last_seq,
            chars,
            tool_results,
            ..
        } = &appended[1]
        else {
            panic!("expected block completion");
        };
        assert_eq!(*first_seq, assistant_seq);
        assert_eq!(*last_seq, result_seq);
        assert_eq!(*tool_results, 1);
        assert_eq!(
            *chars,
            ("working".chars().count()
                + "print(1)".chars().count()
                + "done\n[block 0]".chars().count()) as u64
        );
        assert!(matches!(
            &appended[0],
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::CrashRecoveredBlock { block_id }
            )) if *block_id == BlockId::new(0)
        ));
        assert!(matches!(appended[2], SessionEvent::TurnEnd { .. }));
        let after = apply_plan(&prefix, &plan);
        assert!(RecoveryScanner::scan(&after).is_empty());

        // (c) block completed, turn end missing.
        let mut block_done = LogBuilder::new();
        block_done.push(SessionEvent::TurnStart { turn_id: turn_id() });
        block_done.push(user_message("run"));
        let assistant_seq = block_done.push(assistant_message("working", Vec::new()));
        block_done.push(run_code_call("call_1", "print(1)"));
        let result_seq = block_done.push(tool_result_ok("call_1", "done"));
        block_done.push(block_completed(0, assistant_seq, result_seq, 1));
        let prefix = prefix_of(block_done.envelopes());
        let plan = RecoveryScanner::scan(&prefix);
        assert!(plan.steps_missing_block.is_empty());
        assert_eq!(plan.unclosed_turn, Some(turn_id()));
        assert_eq!(plan.to_append_events().len(), 1);
        assert!(matches!(
            plan.to_append_events()[0],
            SessionEvent::TurnEnd {
                reason: TurnEndReason::Interrupted,
                ..
            }
        ));
        let after = apply_plan(&prefix, &plan);
        assert!(RecoveryScanner::scan(&after).is_empty());

        // (d) open turn with only a user message: turn end only.
        let mut empty_turn = LogBuilder::new();
        empty_turn.push(SessionEvent::TurnStart { turn_id: turn_id() });
        empty_turn.push(user_message("hello"));
        let prefix = prefix_of(empty_turn.envelopes());
        let plan = RecoveryScanner::scan(&prefix);
        assert!(plan.steps_missing_block.is_empty());
        assert!(plan.unmatched_outer_calls.is_empty());
        assert_eq!(plan.to_append_events().len(), 1);
        let after = apply_plan(&prefix, &plan);
        assert!(RecoveryScanner::scan(&after).is_empty());
    }

    #[test]
    fn recovery_order_covers_compaction_calls_blocks_turn_and_reset() {
        let mut log = LogBuilder::new();
        log.push(SessionEvent::TurnStart { turn_id: turn_id() });
        log.push(user_message("crash"));
        log.push(assistant_message("working", Vec::new()));
        log.push(run_code_call("call_1", "print(1)"));
        log.push(SessionEvent::ProgramStart {
            call_id: call_id("call_1"),
            code: "print(1)".to_owned(),
            timeout: Duration::from_secs(10),
        });
        log.push(SessionEvent::CompactionStart {
            compaction_id: compaction_id(),
            trigger: CompactionTrigger::Threshold,
        });
        let prefix = prefix_of(log.envelopes());
        let plan = RecoveryScanner::scan(&prefix);
        assert_eq!(plan.unclosed_compactions, vec![compaction_id()]);
        assert_eq!(plan.unmatched_outer_calls, vec![call_id("call_1")]);
        assert_eq!(plan.steps_missing_block, vec![step_id()]);
        assert_eq!(plan.unclosed_turn, Some(turn_id()));
        assert!(plan.needs_app_restart_reset);
        let appended = plan.to_append_events();
        assert_eq!(appended.len(), 6);
        assert!(matches!(appended[0], SessionEvent::CompactionEnd { .. }));
        assert!(matches!(appended[1], SessionEvent::ToolResult { .. }));
        assert!(matches!(
            &appended[2],
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::CrashRecoveredBlock { block_id }
            )) if *block_id == BlockId::new(0)
        ));
        assert!(matches!(appended[3], SessionEvent::BlockCompleted { .. }));
        assert!(matches!(appended[4], SessionEvent::TurnEnd { .. }));
        assert!(matches!(appended[5], SessionEvent::RuntimeReset { .. }));
        let after = apply_plan(&prefix, &plan);
        assert!(RecoveryScanner::scan(&after).is_empty());
    }

    #[test]
    fn recovery_requires_prior_program_state_for_app_restart_reset() {
        let mut none = LogBuilder::new();
        none.push(SessionEvent::TurnStart { turn_id: turn_id() });
        none.push(user_message("hello"));
        assert!(!RecoveryScanner::scan(&prefix_of(none.envelopes())).needs_app_restart_reset);

        let mut reset_after = LogBuilder::new();
        reset_after.push(SessionEvent::ProgramStart {
            call_id: call_id("call_1"),
            code: "x = 1".to_owned(),
            timeout: Duration::from_secs(10),
        });
        reset_after.push(SessionEvent::RuntimeReset {
            reason: ResetReason::Stop,
        });
        assert!(
            !RecoveryScanner::scan(&prefix_of(reset_after.envelopes())).needs_app_restart_reset
        );

        let mut started_again = LogBuilder::new();
        started_again.events = reset_after.events.clone();
        started_again.push(SessionEvent::ProgramStart {
            call_id: call_id("call_2"),
            code: "y = 2".to_owned(),
            timeout: Duration::from_secs(10),
        });
        assert!(
            RecoveryScanner::scan(&prefix_of(started_again.envelopes())).needs_app_restart_reset
        );
    }

    #[test]
    fn writer_recovery_is_append_only_read_only_scan_and_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        let log = JsonlLog::for_session(&dir);
        log.create(&header()).unwrap();
        let mut events = LogBuilder::new();
        events.push(SessionEvent::TurnStart { turn_id: turn_id() });
        events.push(user_message("crash"));
        events.push(assistant_message("working", Vec::new()));
        events.push(run_code_call("call_1", "print(1)"));
        log.append_batch(&events.envelopes()).unwrap();

        let before = std::fs::read(log.path()).unwrap();
        let prefix = log.read_valid_prefix().unwrap();
        let plan = RecoveryScanner::scan(&prefix);
        assert_eq!(plan.unmatched_outer_calls, vec![call_id("call_1")]);
        // Scanning and inspecting are read-only: the file bytes are untouched.
        assert_eq!(std::fs::read(log.path()).unwrap(), before);

        let outcome = recover_writer(&log, ts()).unwrap();
        assert_eq!(outcome.appended, vec![Seq(4), Seq(5), Seq(6), Seq(7)]);
        let after_first = std::fs::read(log.path()).unwrap();
        assert_ne!(after_first, before);
        assert!(after_first.starts_with(&before));

        let outcome = recover_writer(&log, ts()).unwrap();
        assert!(outcome.plan.is_empty());
        assert!(outcome.appended.is_empty());
        assert_eq!(std::fs::read(log.path()).unwrap(), after_first);
        assert_eq!(log.read_valid_prefix().unwrap().events.len(), 8);
    }

    #[test]
    fn plan_apply_to_log_appends_once_and_rejects_stale_base() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        let log = JsonlLog::for_session(&dir);
        log.create(&header()).unwrap();
        let mut events = LogBuilder::new();
        events.push(SessionEvent::TurnStart { turn_id: turn_id() });
        events.push(user_message("hello"));
        log.append_batch(&events.envelopes()).unwrap();
        let prefix = log.read_valid_prefix().unwrap();
        let plan = RecoveryScanner::scan(&prefix);
        assert_eq!(plan.unclosed_turn, Some(turn_id()));
        let appended = plan.apply_to_log(&log, ts()).unwrap();
        assert_eq!(appended, vec![Seq(2)]);
        assert!(plan.apply_to_log(&log, ts()).is_err());
        assert!(RecoveryScanner::scan(&log.read_valid_prefix().unwrap()).is_empty());
    }

    #[test]
    fn recovery_scan_expands_context_checkpoint_live_events() {
        let live = vec![
            EventEnvelope::new(Seq(0), ts(), SessionEvent::TurnStart { turn_id: turn_id() }),
            EventEnvelope::new(Seq(1), ts(), user_message("open turn")),
        ];
        let checkpoint = EventEnvelope::new(
            Seq(5),
            ts(),
            SessionEvent::ContextCheckpoint {
                source_seq: Seq(4),
                events: live,
            },
        );
        let plan = RecoveryScanner::scan(&prefix_of(vec![checkpoint]));
        assert_eq!(plan.base_seq, Seq(6));
        assert_eq!(plan.unclosed_turn, Some(turn_id()));
    }

    #[test]
    fn recovered_missing_block_marker_drops_provider_items_in_projection() {
        let mut log = LogBuilder::new();
        log.push(SessionEvent::TurnStart { turn_id: turn_id() });
        log.push(user_message("question"));
        log.push(assistant_message("answer", vec![provider_item()]));
        let prefix = prefix_of(log.envelopes());
        let plan = RecoveryScanner::scan(&prefix);
        assert_eq!(plan.steps_missing_block, vec![step_id()]);
        let appended = plan.to_append_events();
        assert!(matches!(
            &appended[0],
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::CrashRecoveredBlock { block_id }
            )) if *block_id == BlockId::new(0)
        ));
        assert!(matches!(appended[1], SessionEvent::BlockCompleted { .. }));
        let after = apply_plan(&prefix, &plan);
        assert!(RecoveryScanner::scan(&after).is_empty());
        let history = ProjectionEngine::derive_model_history(&after.events, &origin(), None);
        let provider_items = history
            .items
            .iter()
            .find_map(|item| match item {
                HistoryItem::Assistant { provider_items, .. } => Some(provider_items.len()),
                _ => None,
            })
            .unwrap();
        assert_eq!(provider_items, 0);
    }

    #[test]
    fn durable_marker_without_block_restores_block_once_and_keeps_items_dropped() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        let log = JsonlLog::for_session(&dir);
        log.create(&header()).unwrap();
        let mut events = LogBuilder::new();
        events.push(SessionEvent::TurnStart { turn_id: turn_id() });
        events.push(user_message("question"));
        events.push(assistant_message("final answer", vec![provider_item()]));
        // Simulate a crash after the marker was written but before its block completion.
        events.push(SessionEvent::Diagnostic(SessionDiagnostic::Warning(
            DiagnosticWarning::CrashRecoveredBlock {
                block_id: BlockId::new(0),
            },
        )));
        log.append_batch(&events.envelopes()).unwrap();

        let outcome = recover_writer(&log, ts()).unwrap();
        let appended = outcome.plan.to_append_events();
        assert_eq!(appended.len(), 2);
        assert!(matches!(
            &appended[0],
            SessionEvent::BlockCompleted { block_id, .. } if *block_id == BlockId::new(0)
        ));
        assert!(matches!(appended[1], SessionEvent::TurnEnd { .. }));

        let prefix = log.read_valid_prefix().unwrap();
        let marker_count = prefix
            .events
            .iter()
            .filter(|env| {
                matches!(
                    &env.event,
                    SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                        DiagnosticWarning::CrashRecoveredBlock { block_id }
                    )) if *block_id == BlockId::new(0)
                )
            })
            .count();
        assert_eq!(marker_count, 1);
        let block_count = prefix
            .events
            .iter()
            .filter(|env| {
                matches!(
                    &env.event,
                    SessionEvent::BlockCompleted { block_id, .. } if *block_id == BlockId::new(0)
                )
            })
            .count();
        assert_eq!(block_count, 1);
        let history = ProjectionEngine::derive_model_history(&prefix.events, &origin(), None);
        let provider_items = history
            .items
            .iter()
            .find_map(|item| match item {
                HistoryItem::Assistant { provider_items, .. } => Some(provider_items.len()),
                _ => None,
            })
            .unwrap();
        assert_eq!(provider_items, 0);
        let second = recover_writer(&log, ts()).unwrap();
        assert!(second.plan.is_empty());
        assert!(second.appended.is_empty());
    }

    #[test]
    fn normally_completed_block_retains_provider_items_after_interrupted_turn_end() {
        let mut log = LogBuilder::new();
        log.push(SessionEvent::TurnStart { turn_id: turn_id() });
        log.push(user_message("question"));
        let assistant = log.push(assistant_message("done", vec![provider_item()]));
        log.push(run_code_call("call_1", "print(1)"));
        let result = log.push(tool_result_ok("call_1", "ok"));
        log.push(block_completed(0, assistant, result, 1));
        let prefix = prefix_of(log.envelopes());
        let plan = RecoveryScanner::scan(&prefix);
        assert!(plan.steps_missing_block.is_empty());
        let appended = plan.to_append_events();
        assert_eq!(appended.len(), 1);
        assert!(matches!(
            &appended[0],
            SessionEvent::TurnEnd {
                reason: TurnEndReason::Interrupted,
                ..
            }
        ));
        let after = apply_plan(&prefix, &plan);
        let history = ProjectionEngine::derive_model_history(&after.events, &origin(), None);
        let provider_items = history
            .items
            .iter()
            .find_map(|item| match item {
                HistoryItem::Assistant { provider_items, .. } => Some(provider_items.len()),
                _ => None,
            })
            .unwrap();
        assert_eq!(provider_items, 1);
    }
}
