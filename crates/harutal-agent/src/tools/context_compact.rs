//! `context.compact` host handler bridging the pipeline to the compaction engine.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use harutal_core::compaction::ContextStats;
use harutal_core::error::{SessionDiagnostic, ToolError};
use harutal_core::events::{EventEnvelope, SessionEvent};
use harutal_core::ids::SessionId;
use harutal_core::policy::ToolContext;
use harutal_core::tools::ContextCompactArgs;
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::{ProjectionEngine, expand_context_checkpoints};

use crate::compaction::apply::{apply_plan, next_compaction_id};
use crate::compaction::pending::{PendingCompaction, append_pending, view_events};
use crate::compaction::validate::{projection_origin, validate_compaction};
use crate::prompt::PromptManager;
use crate::tools::context_read::ContextBudget;
use crate::tools::pipeline::{CompactionHandler, EventSink};

/// Model `context.compact` handler backed by the append-only session log.
///
/// Validation completes before any event is appended; accepted batches commit atomically as
/// `compaction/start` -> prunes/summaries -> `compaction/end { status: ok }`. After a committed
/// transaction that replaces the first compactable unit, the pinned `AGENTS.md` snapshot is
/// refreshed outside the shrink check and any pending typed warnings are appended as
/// `diagnostic/warning` events after the snapshot. The returned statistics are re-derived from
/// the log, so `last_input_tokens` is `None` until the next provider usage event.
pub struct ContextCompactHandler {
    session_id: SessionId,
    sessions_root: PathBuf,
    sink: Arc<dyn EventSink>,
    budget: ContextBudget,
    prompt: Arc<Mutex<PromptManager>>,
    pending: Option<PendingCompaction>,
}

impl ContextCompactHandler {
    /// Creates a handler bound to one session, durable sink, context budget, and prompt.
    #[must_use]
    pub fn new(
        session_id: SessionId,
        sessions_root: PathBuf,
        sink: Arc<dyn EventSink>,
        budget: ContextBudget,
        prompt: Arc<Mutex<PromptManager>>,
    ) -> Self {
        Self {
            session_id,
            sessions_root,
            sink,
            budget,
            prompt,
            pending: None,
        }
    }

    /// Defers compaction events to the current program's end through the shared queue.
    #[must_use]
    pub fn with_pending(mut self, pending: PendingCompaction) -> Self {
        self.pending = Some(pending);
        self
    }

    /// Returns the configured context budget exposed by the handler.
    #[must_use]
    pub fn budget(&self) -> ContextBudget {
        self.budget
    }

    /// Returns the session id bound to this handler.
    #[must_use]
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    fn read_log_events(&self, session_id: SessionId) -> Result<Vec<EventEnvelope>, ToolError> {
        let dir = SessionDir::for_session(&self.sessions_root, &session_id);
        let log = JsonlLog::for_session(&dir);
        let prefix = log.read_active_prefix().map_err(|error| ToolError::Io {
            message: format!("failed to read session log: {error}"),
        })?;
        Ok(expand_context_checkpoints(&prefix.events))
    }

    fn read_events(&self, session_id: SessionId) -> Result<Vec<EventEnvelope>, ToolError> {
        let log_events = self.read_log_events(session_id)?;
        Ok(match &self.pending {
            Some(pending) => view_events(&log_events, pending),
            None => log_events,
        })
    }

    /// Exact projected character count of the current model-visible history.
    fn projected_chars(events: &[EventEnvelope]) -> u64 {
        let origin = projection_origin();
        ProjectionEngine::derive_model_history(events, &origin, None).current_projected_chars
    }

    fn stats_from_events(&self, events: &[EventEnvelope]) -> ContextStats {
        let origin = projection_origin();
        let history = ProjectionEngine::derive_model_history(events, &origin, None);
        let effective_input_tokens = self
            .budget
            .policy
            .effective_input_budget(self.budget.context_window, self.budget.output_limit_tokens);
        let w = self.budget.context_window.get();
        ContextStats {
            last_input_tokens: history.last_input_tokens,
            last_cached_input_tokens: history.last_cached_input_tokens,
            session_cache: history.session_cache,
            since_compaction_cache: history.since_compaction_cache,
            protected_user_seq: history.protected_user_seq,
            context_window: self.budget.context_window,
            output_limit_tokens: self.budget.output_limit_tokens,
            effective_input_tokens,
            reminder_ratio: self.budget.policy.thresholds.reminder.as_ratio_of(w),
            hard_push_ratio: self.budget.policy.thresholds.hard_push.as_ratio_of(w),
            enforce_ratio: self.budget.policy.thresholds.enforce.as_ratio_of(w),
            complete_ratio: self.budget.policy.thresholds.complete.as_ratio_of(w),
            tier_thresholds: Some(
                self.budget
                    .policy
                    .thresholds
                    .tier_thresholds(w, effective_input_tokens),
            ),
            images: history.images,
            compactable: history.compactable_aggregate(),
            summaries: history.summary_aggregate(),
            memory: history.memory_manifest(),
            user_sources: None,
            range: None,
            chars_freed: None,
        }
    }
}

impl CompactionHandler for ContextCompactHandler {
    fn compact(
        &self,
        ctx: &ToolContext,
        args: ContextCompactArgs,
    ) -> Result<ContextStats, ToolError> {
        let log_events = self.read_log_events(ctx.session_id)?;
        let events = match &self.pending {
            Some(pending) => view_events(&log_events, pending),
            None => log_events.clone(),
        };
        let before_chars = Self::projected_chars(&events);
        let compaction_id = next_compaction_id();
        let plan = validate_compaction(
            &events,
            &args,
            self.budget.policy.max_summary_chars,
            compaction_id,
        )?;
        if let Some(pending) = &self.pending {
            let combined = append_pending(&log_events, pending, plan.events);
            let mut stats = self.stats_from_events(&combined);
            stats.chars_freed = Some(before_chars.saturating_sub(Self::projected_chars(&combined)));
            return Ok(stats);
        }
        apply_plan(self.sink.as_ref(), &plan)?;
        if plan.replaced_head {
            let (snapshot, warnings) = {
                let mut prompt = self
                    .prompt
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let snapshot =
                    prompt
                        .refresh_instructions_if_changed()
                        .map_err(|error| ToolError::Io {
                            message: format!(
                                "failed to refresh AGENTS.md instructions after compaction: {error}"
                            ),
                        })?;
                let warnings = prompt.take_pending_warnings();
                (snapshot, warnings)
            };
            let mut events = Vec::with_capacity(1 + warnings.len());
            if let Some(snapshot) = snapshot {
                events.push(snapshot);
            }
            events.extend(
                warnings
                    .into_iter()
                    .map(|warning| SessionEvent::Diagnostic(SessionDiagnostic::Warning(warning))),
            );
            if !events.is_empty() {
                self.sink.append_batch(&events)?;
            }
        }
        let events = self.read_events(ctx.session_id)?;
        let mut stats = self.stats_from_events(&events);
        stats.chars_freed = Some(before_chars.saturating_sub(Self::projected_chars(&events)));
        Ok(stats)
    }
}

#[cfg(test)]
mod tests;
