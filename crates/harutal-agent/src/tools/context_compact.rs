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
        }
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

    fn read_events(&self, session_id: SessionId) -> Result<Vec<EventEnvelope>, ToolError> {
        let dir = SessionDir::for_session(&self.sessions_root, &session_id);
        let log = JsonlLog::for_session(&dir);
        let prefix = log
            .read_context_prefix()
            .map_err(|error| ToolError::Io {
                message: format!("failed to read session log: {error}"),
            })?
            .prefix;
        Ok(expand_context_checkpoints(&prefix.events))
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
        let events = self.read_events(ctx.session_id)?;
        let before_chars = Self::projected_chars(&events);
        let compaction_id = next_compaction_id();
        let plan = validate_compaction(
            &events,
            &args,
            self.budget.policy.max_summary_chars,
            compaction_id,
        )?;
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
mod tests {
    use std::collections::BTreeMap;
    use std::num::NonZeroU32;
    use std::time::Duration;

    use harutal_config::credentials::CredentialRef;
    use harutal_config::schema::{ConfigV1, ModelConfig, ProviderConfig, ResponseState};
    use harutal_config::xdg::XdgRoots;
    use harutal_core::content::AssistantPart;
    use harutal_core::error::{CompactionError, DiagnosticWarning, SessionDiagnostic};
    use harutal_core::events::{
        CompactionStatus, EventEnvelope, SessionEvent, SessionHeader, ToolCallPayload, ToolOutcome,
        ToolResultPayload,
    };
    use harutal_core::ids::{
        ApiProtocol, BaseUrl, BlockId, BlockRange, CallId, ModelId, ProviderId, Seq, Sha256Digest,
        StepId, TurnId,
    };
    use harutal_core::policy::PermissionMode;
    use harutal_core::tools::{ContextCompactArgs, ContextCompactRange, RunCodeArgs};
    use harutal_store::fs::SessionDir;
    use harutal_store::jsonl::JsonlLog;
    use tempfile::TempDir;

    use super::*;
    use crate::actor::SessionEventSink;

    fn ts() -> jiff::Timestamp {
        "2026-01-02T03:04:05.006Z".parse().unwrap()
    }

    fn session_id() -> SessionId {
        "00000000-0000-7000-8000-0000000000a1".parse().unwrap()
    }

    fn turn_id() -> TurnId {
        "00000000-0000-7000-8000-000000000010".parse().unwrap()
    }

    fn step_id() -> StepId {
        "00000000-0000-7000-8000-000000000020".parse().unwrap()
    }

    fn request_id() -> harutal_core::ids::RequestId {
        "00000000-0000-7000-8000-000000000030".parse().unwrap()
    }

    fn test_config() -> ConfigV1 {
        let provider_id = ProviderId::try_new("mock").unwrap();
        let model_id = ModelId::try_new("mock-model").unwrap();
        let provider = ProviderConfig {
            display_name: "Offline Mock".to_owned(),
            base_url: BaseUrl::parse("https://example.test/v1/").unwrap(),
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
        config.agent.model = model_id;
        config.providers.insert(provider_id, provider);
        config
    }

    fn tool_context() -> ToolContext {
        ToolContext {
            session_id: session_id(),
            workspace_root: PathBuf::from("/workspace"),
            permission_mode: PermissionMode::ReadOnly,
        }
    }

    fn remove_range(from: u64, to: u64, summary: &str) -> ContextCompactRange {
        ContextCompactRange {
            from: BlockId::new(from),
            to: BlockId::new(to),
            drop_tool_results: None,
            remove_block: Some(true),
            summary: Some(summary.to_owned()),
        }
    }

    fn args(ranges: Vec<ContextCompactRange>) -> ContextCompactArgs {
        ContextCompactArgs {
            ranges: Some(ranges),
            drop_images_before: None,
        }
    }

    fn usage(input_tokens: u64) -> SessionEvent {
        SessionEvent::Usage {
            request_id: request_id(),
            attempt: NonZeroU32::new(1).unwrap(),
            input_tokens,
            output_tokens: 1,
            reasoning_tokens: None,
            cached_input_tokens: None,
        }
    }

    struct Fixture {
        _temp: TempDir,
        xdg: XdgRoots,
        workspace: PathBuf,
        log: JsonlLog,
        sink: Arc<dyn EventSink>,
        budget: ContextBudget,
        prompt: Arc<Mutex<PromptManager>>,
        prompt_sha: Sha256Digest,
    }

    impl Fixture {
        fn new(agents_md: Option<&str>) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let workspace = root.join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            if let Some(content) = agents_md {
                std::fs::write(workspace.join("AGENTS.md"), content).unwrap();
            }
            let xdg = XdgRoots::for_home(&root).unwrap();
            let session_id = session_id();
            let dir = SessionDir::for_session(&xdg.sessions_dir(), &session_id);
            dir.ensure_layout().unwrap();
            let log = JsonlLog::for_session(&dir);
            let header = SessionHeader::new(session_id, ts(), workspace.clone(), "0.0.0");
            log.create(&header).unwrap();
            let sink: Arc<dyn EventSink> = Arc::new(SessionEventSink::new(log.clone()));
            let mut prompt_manager =
                PromptManager::new(&xdg, &workspace, &test_config(), &[]).unwrap();
            let prompt_sha = prompt_manager.prompt_sha256();
            let initial_events = prompt_manager.initial_events();
            sink.append_batch(&initial_events).unwrap();
            Self {
                _temp: temp,
                xdg,
                workspace,
                log,
                sink,
                budget: ContextBudget::default(),
                prompt: Arc::new(Mutex::new(prompt_manager)),
                prompt_sha,
            }
        }

        fn handler(&self) -> ContextCompactHandler {
            ContextCompactHandler::new(
                session_id(),
                self.xdg.sessions_dir(),
                Arc::clone(&self.sink),
                self.budget,
                Arc::clone(&self.prompt),
            )
        }

        fn append(&self, events: &[SessionEvent]) {
            self.sink.append_batch(events).unwrap();
        }

        fn append_tool_block(
            &self,
            block_id: u64,
            call: &str,
            assistant_text: &str,
            code: &str,
            result_text: &str,
        ) -> (Seq, Seq) {
            let call_id = CallId::try_new(call.to_owned()).unwrap();
            let seqs = self
                .sink
                .append_batch(&[
                    SessionEvent::AssistantMessage {
                        turn_id: turn_id(),
                        step_id: step_id(),
                        content: vec![AssistantPart::Text {
                            text: assistant_text.to_owned(),
                        }],
                        provider_items: vec![],
                        finish_reason: None,
                    },
                    SessionEvent::ToolCall {
                        call_id: call_id.clone(),
                        turn_id: turn_id(),
                        step_id: step_id(),
                        payload: ToolCallPayload::RunCode(RunCodeArgs {
                            code: code.to_owned(),
                            timeout: None,
                        }),
                    },
                    SessionEvent::ToolResult {
                        call_id,
                        outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                            text: result_text.to_owned(),
                        }),
                        duration: Duration::ZERO,
                    },
                ])
                .unwrap();
            self.sink
                .append_batch(&[SessionEvent::BlockCompleted {
                    block_id: BlockId::new(block_id),
                    first_seq: seqs[0],
                    last_seq: seqs[2],
                    chars: 0,
                    tool_results: 1,
                    tools: BTreeMap::new(),
                    preview: assistant_text.to_owned(),
                }])
                .unwrap();
            (seqs[0], seqs[2])
        }

        fn append_final_block(&self, block_id: u64, text: &str) -> (Seq, Seq) {
            let seqs = self
                .sink
                .append_batch(&[SessionEvent::AssistantMessage {
                    turn_id: turn_id(),
                    step_id: step_id(),
                    content: vec![AssistantPart::Text {
                        text: text.to_owned(),
                    }],
                    provider_items: vec![],
                    finish_reason: None,
                }])
                .unwrap();
            self.sink
                .append_batch(&[SessionEvent::BlockCompleted {
                    block_id: BlockId::new(block_id),
                    first_seq: seqs[0],
                    last_seq: seqs[0],
                    chars: 0,
                    tool_results: 0,
                    tools: BTreeMap::new(),
                    preview: text.to_owned(),
                }])
                .unwrap();
            (seqs[0], seqs[0])
        }

        fn events(&self) -> Vec<EventEnvelope> {
            self.log.read_valid_prefix().unwrap().events
        }
    }

    #[test]
    fn handler_compacts_head_refreshes_instructions_and_invalidates_usage() {
        let fixture = Fixture::new(Some("PROJECT RULES v1\n"));
        fixture.append(&[
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![harutal_core::content::UserContentPart::Text {
                    text: "do the work".to_owned(),
                }],
            },
        ]);
        let (b0_first, b0_last) = fixture.append_tool_block(
            0,
            "call_1",
            "work",
            "print(0)",
            "result body with enough content to shrink",
        );
        let _ = fixture.append_tool_block(
            1,
            "call_2",
            "more",
            "print(1)",
            "second result body with enough content",
        );
        fixture.append(&[usage(500)]);
        std::fs::write(fixture.workspace.join("AGENTS.md"), "PROJECT RULES v2\n").unwrap();
        let handler = fixture.handler();
        assert_eq!(handler.session_id(), session_id());
        assert_eq!(handler.budget(), fixture.budget);
        let stats = handler
            .compact(
                &tool_context(),
                args(vec![remove_range(0, 0, "compact head")]),
            )
            .unwrap();
        assert_eq!(
            stats.last_input_tokens, None,
            "committed compaction invalidates usage"
        );
        assert_eq!(stats.compactable.count, 1);
        assert_eq!(stats.compactable.from(), Some(BlockId::new(1)));
        assert_eq!(stats.summaries.count, 1);
        assert_eq!(stats.summaries.chars, 12);
        assert_eq!(stats.images.count, 0);
        assert_eq!(stats.effective_input_tokens, 869_952);
        assert_eq!(stats.range, None);
        assert!(
            stats.chars_freed.is_some_and(|freed| freed > 0),
            "compaction reports the exact freed characters: {:?}",
            stats.chars_freed
        );
        let events = fixture.events();
        let compaction_end_seq = events
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::CompactionEnd {
                    status: CompactionStatus::Ok,
                    ..
                } => Some(env.seq),
                _ => None,
            })
            .unwrap();
        let summary = events
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::CompactionSummary {
                    block_range,
                    anchor_seq,
                    shadowed_seqs,
                    text,
                    chars,
                    ..
                } => Some((
                    *block_range,
                    *anchor_seq,
                    shadowed_seqs.clone(),
                    text.clone(),
                    *chars,
                )),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            summary.0,
            BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap()
        );
        assert_eq!(summary.1, b0_first);
        assert_eq!(summary.3, "compact head");
        assert_eq!(summary.4, 12);
        for value in b0_first.0..=b0_last.0 {
            assert!(summary.2.contains(&Seq(value)));
        }
        let refreshed = events
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::InstructionsSnapshot { text, .. }
                    if text.contains("PROJECT RULES v2") =>
                {
                    Some(env.seq)
                }
                _ => None,
            })
            .unwrap();
        assert!(
            refreshed.0 > compaction_end_seq.0,
            "instructions refresh is appended after compaction/end ok"
        );
        assert!(
            events.iter().any(|env| matches!(
                &env.event,
                SessionEvent::AssistantMessage { content, .. }
                    if content.iter().any(|part| matches!(part, AssistantPart::Text { text } if text == "work"))
            )),
            "original block events remain in the log"
        );
        assert_eq!(
            fixture.prompt.lock().unwrap().prompt_sha256(),
            fixture.prompt_sha,
            "refresh never changes prompt_sha256"
        );
    }

    #[test]
    fn handler_rejects_invalid_calls_without_appending_or_refreshing() {
        let fixture = Fixture::new(Some("PROJECT RULES v1\n"));
        fixture.append(&[
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![harutal_core::content::UserContentPart::Text {
                    text: "do the work".to_owned(),
                }],
            },
        ]);
        let _ = fixture.append_final_block(0, "final answer");
        let _ = fixture.append_tool_block(
            1,
            "call_1",
            "work",
            "print(0)",
            "result body with enough content to shrink",
        );
        std::fs::write(fixture.workspace.join("AGENTS.md"), "PROJECT RULES v2\n").unwrap();
        let handler = fixture.handler();
        let before = fixture.events().len();
        let noop = handler
            .compact(
                &tool_context(),
                args(vec![ContextCompactRange {
                    from: BlockId::new(0),
                    to: BlockId::new(0),
                    drop_tool_results: Some(true),
                    remove_block: None,
                    summary: None,
                }]),
            )
            .unwrap_err();
        assert!(matches!(
            noop,
            ToolError::Compaction(CompactionError::Noop { .. })
        ));
        assert_eq!(
            fixture.events().len(),
            before,
            "rejected call appends nothing"
        );
        let oversized = "x".repeat(128_001);
        let too_large = handler
            .compact(&tool_context(), args(vec![remove_range(1, 1, &oversized)]))
            .unwrap_err();
        assert!(matches!(
            too_large,
            ToolError::Compaction(CompactionError::SummaryTooLarge { .. })
        ));
        assert_eq!(fixture.events().len(), before);
        let after_rejections = fixture.events();
        assert!(
            !after_rejections
                .iter()
                .any(|env| matches!(env.event, SessionEvent::CompactionStart { .. }))
        );
        assert!(!after_rejections.iter().any(|env| matches!(
            &env.event,
            SessionEvent::InstructionsSnapshot { text, .. }
                if text.contains("PROJECT RULES v2")
        )));
        let stats = handler
            .compact(&tool_context(), args(vec![remove_range(0, 0, "ok")]))
            .unwrap();
        assert_eq!(stats.summaries.count, 1);
        assert_eq!(stats.summaries.chars, 2);
        assert_eq!(stats.compactable.count, 1);
        assert_eq!(stats.last_input_tokens, None);
        let events = fixture.events();
        assert!(events.len() > before);
        assert!(events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::InstructionsSnapshot { text, .. }
                if text.contains("PROJECT RULES v2")
        )));
    }

    #[test]
    fn handler_merges_summary_with_newer_blocks_and_returns_exact_stats() {
        let fixture = Fixture::new(None);
        fixture.append(&[
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![harutal_core::content::UserContentPart::Text {
                    text: "do the work".to_owned(),
                }],
            },
        ]);
        let _ = fixture.append_tool_block(
            0,
            "call_1",
            "work",
            "print(0)",
            "result body with enough content to shrink",
        );
        let _ = fixture.append_tool_block(
            1,
            "call_2",
            "more",
            "print(1)",
            "second result body with enough content",
        );
        let _ = fixture.append_tool_block(
            2,
            "call_3",
            "even more",
            "print(2)",
            "third result body with enough content",
        );
        let handler = fixture.handler();
        let first = handler
            .compact(
                &tool_context(),
                args(vec![remove_range(0, 0, "first summary")]),
            )
            .unwrap();
        assert_eq!(first.summaries.count, 1);
        assert_eq!(first.summaries.chars, 13);
        assert_eq!(first.compactable.count, 2);
        let second = handler
            .compact(&tool_context(), args(vec![remove_range(0, 2, "merged")]))
            .unwrap();
        assert_eq!(second.summaries.count, 1);
        assert_eq!(second.summaries.chars, 6);
        assert_eq!(second.compactable.count, 0);
        assert_eq!(second.compactable.from(), None);
        assert_eq!(second.last_input_tokens, None);
        let events = fixture.events();
        let first_summary_seq = events
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::CompactionSummary { text, .. } if text == "first summary" => {
                    Some(env.seq)
                }
                _ => None,
            })
            .unwrap();
        let merged = events
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::CompactionSummary {
                    block_range,
                    shadowed_seqs,
                    text,
                    ..
                } if text == "merged" => Some((*block_range, shadowed_seqs.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            merged.0,
            BlockRange::new(BlockId::new(0), BlockId::new(2)).unwrap()
        );
        assert!(merged.1.contains(&first_summary_seq));
        assert_eq!(
            events
                .iter()
                .filter(|env| matches!(env.event, SessionEvent::CompactionEnd { .. }))
                .count(),
            2
        );
    }

    #[test]
    fn handler_appends_diagnostics_after_snapshot() {
        let fixture = Fixture::new(Some("PROJECT RULES v1\n"));
        fixture.append(&[
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![harutal_core::content::UserContentPart::Text {
                    text: "do the work".to_owned(),
                }],
            },
        ]);
        let _ = fixture.append_tool_block(
            0,
            "call_1",
            "work",
            "print(0)",
            "result body with enough content to shrink",
        );
        let _ = fixture.append_tool_block(
            1,
            "call_2",
            "more",
            "print(1)",
            "second result body with enough content",
        );
        let project_path = fixture.workspace.join("AGENTS.md");
        let truncated = format!("PROJECT RULES v2\n{}", "line\n".repeat(20_000));
        std::fs::write(&project_path, &truncated).unwrap();
        let handler = fixture.handler();
        handler
            .compact(
                &tool_context(),
                args(vec![remove_range(0, 0, "compact head")]),
            )
            .unwrap();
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
                        if text.contains("PROJECT RULES v2")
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
        assert!(
            end_seq.0 < events[snapshot_index].seq.0,
            "snapshot is appended after compaction/end ok"
        );
        assert!(
            events[snapshot_index].seq.0 < events[diagnostic_index].seq.0,
            "diagnostics are appended after the instructions snapshot"
        );
        assert_eq!(
            diagnostic_index,
            events.len() - 1,
            "the warning is the final appended event"
        );
    }

    #[test]
    fn handler_appends_warning_when_refresh_snapshot_is_unchanged() {
        let fixture = Fixture::new(Some("PROJECT RULES v1\n"));
        fixture.append(&[
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![harutal_core::content::UserContentPart::Text {
                    text: "do the work".to_owned(),
                }],
            },
        ]);
        let _ = fixture.append_tool_block(
            0,
            "call_1",
            "work",
            "print(0)",
            "result body with enough content to shrink",
        );
        let _ = fixture.append_tool_block(
            1,
            "call_2",
            "more",
            "print(1)",
            "second result body with enough content",
        );
        // The invalid overlay is skipped, so the refreshed snapshot is unchanged while the
        // loader still reports a typed warning.
        let local_path = fixture.workspace.join("AGENTS.local.md");
        std::fs::write(&local_path, [0xff, 0xfe, b'\n']).unwrap();
        let snapshot_before = fixture
            .events()
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::InstructionsSnapshot { .. }))
            .count();
        let handler = fixture.handler();
        handler
            .compact(
                &tool_context(),
                args(vec![remove_range(0, 0, "compact head")]),
            )
            .unwrap();
        let events = fixture.events();
        assert_eq!(
            events
                .iter()
                .filter(|env| matches!(env.event, SessionEvent::InstructionsSnapshot { .. }))
                .count(),
            snapshot_before,
            "an unchanged snapshot is not re-appended"
        );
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
        let diagnostic = events
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    DiagnosticWarning::AgentsMdInvalidUtf8 { file },
                )) => Some((env.seq, file.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(diagnostic.1, local_path);
        assert!(
            diagnostic.0.0 > end_seq.0,
            "warning is appended after compaction/end ok"
        );
    }

    #[test]
    fn failed_compaction_does_not_refresh_or_append_warnings() {
        let fixture = Fixture::new(Some("PROJECT RULES v1\n"));
        fixture.append(&[
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![harutal_core::content::UserContentPart::Text {
                    text: "do the work".to_owned(),
                }],
            },
        ]);
        let _ = fixture.append_final_block(0, "final answer");
        let _ = fixture.append_tool_block(
            1,
            "call_1",
            "work",
            "print(0)",
            "result body with enough content to shrink",
        );
        let local_path = fixture.workspace.join("AGENTS.local.md");
        std::fs::write(&local_path, [0xff, 0xfe, b'\n']).unwrap();
        let handler = fixture.handler();
        let before = fixture.events().len();
        let rejected = handler
            .compact(
                &tool_context(),
                args(vec![ContextCompactRange {
                    from: BlockId::new(0),
                    to: BlockId::new(0),
                    drop_tool_results: Some(true),
                    remove_block: None,
                    summary: None,
                }]),
            )
            .unwrap_err();
        assert!(matches!(
            rejected,
            ToolError::Compaction(CompactionError::Noop { .. })
        ));
        assert_eq!(
            fixture.events().len(),
            before,
            "rejected call appends nothing"
        );
        assert!(
            !fixture
                .events()
                .iter()
                .any(|env| matches!(env.event, SessionEvent::Diagnostic(_))),
            "failed compaction must not refresh or deliver warnings"
        );
        assert!(
            fixture
                .prompt
                .lock()
                .unwrap()
                .take_pending_warnings()
                .is_empty(),
            "no loader load ran on the failed compaction"
        );

        // The same warning is delivered only after a committed head replacement refreshes.
        handler
            .compact(&tool_context(), args(vec![remove_range(0, 0, "ok")]))
            .unwrap();
        let events = fixture.events();
        assert!(events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::AgentsMdInvalidUtf8 { file }
            )) if *file == local_path
        )));
    }
}
