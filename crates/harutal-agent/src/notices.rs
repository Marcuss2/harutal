//! Universal pre-request turn notice pipeline and permission mode notices (ADR 0055).
//!
//! `TurnNoticePipeline` collects ephemeral tail nudges in deterministic
//! `PermissionMode` → `Compaction` → `SessionMemory` order into at most one
//! `HistoryItem::RuntimeNotice` per model request and gathers their strongly typed
//! durable audit events (`SessionRoute`, `CompactionReminder`, `MemoryReminder`).
//!
//! Ephemeral tail notices are never logged as `SessionEvent::RuntimeNotice` and never
//! re-projected at historical positions or rendered as UI timeline cards. Existing
//! compaction and session-memory reminder cadence, enforcement, and reset semantics
//! are preserved unchanged, and `permission_mode` never enters `PromptManager`.

use std::sync::Mutex;

use harutal_core::compaction::CompactionPolicy;
use harutal_core::events::{EventEnvelope, SessionEvent};
use harutal_core::ids::{ModelId, ProviderId, ReasoningLevel, Seq};
use harutal_core::llm::HistoryItem;
use harutal_core::memory::MemoryLimits;
use harutal_core::policy::PermissionMode;
use harutal_core::skills::SkillAuthoringMode;
use harutal_store::projection::{ProjectedHistory, latest_session_route};

use crate::compaction::reminders::{ReminderState, evaluate_request_reminder};
use crate::memory::MemoryReminderState;
use crate::turn_loop::lock;

/// Closed set of ephemeral pre-request notice sources in deterministic delivery order.
///
/// Declaration order defines `Ord`: `PermissionMode` → `Compaction` → `SessionMemory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TurnNoticeKind {
    /// Active `PermissionMode` rules or mode-transition notice.
    PermissionMode,
    /// Compaction tier reminder or enforcement tail notice.
    Compaction,
    /// Session `memory.session` size reminder notice.
    SessionMemory,
}

/// One due ephemeral tail notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnNotice {
    pub(crate) kind: TurnNoticeKind,
    pub(crate) text: String,
}

/// Ordered ephemeral notices and durable typed audit events collected for one request.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TurnNoticeBatch {
    pub(crate) notices: Vec<TurnNotice>,
    pub(crate) events: Vec<SessionEvent>,
}

impl TurnNoticeBatch {
    /// Coalesces all due notices into one tail `HistoryItem::RuntimeNotice` separated by `"\n\n"`.
    ///
    /// `wire_mapper` wraps this single item once in `<harutal-runtime>...</harutal-runtime>`
    /// right after the trailing `ToolResult` content and `[block N]` footer.
    pub(crate) fn into_history_item(self) -> Option<HistoryItem> {
        if self.notices.is_empty() {
            return None;
        }
        let text = self
            .notices
            .into_iter()
            .map(|notice| notice.text)
            .collect::<Vec<_>>()
            .join("\n\n");
        Some(HistoryItem::RuntimeNotice { text })
    }
}

/// Per-session permission-mode announcement state (ADR 0055).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PermissionNoticeState {
    announced: Option<PermissionMode>,
}

impl PermissionNoticeState {
    /// Clears the announced mode so a new chain re-announces the active mode once.
    pub(crate) fn reset(&mut self) {
        self.announced = None;
    }

    /// Returns the permission-mode notice due for the upcoming request, if any.
    ///
    /// Stateless mode emits on every request. Stateful Responses emits on a new chain
    /// (`starts_new_chain || announced.is_none()`) or a mode transition, and nothing on
    /// unchanged steps in the same chain. `announced` updates whenever a notice is delivered.
    pub(crate) fn evaluate(
        &mut self,
        current: PermissionMode,
        stateful: bool,
        starts_new_chain: bool,
    ) -> Option<String> {
        let deliver = !stateful || starts_new_chain || self.announced != Some(current);
        if !deliver {
            return None;
        }
        let text = format_permission_mode_notice(self.announced, current);
        self.announced = Some(current);
        Some(text)
    }
}

/// Concise practical rules suffix for each permission mode.
fn permission_mode_rules(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => {
            "workspace writes and shell.exec are denied; fs.read/list/glob/grep and git.{status,diff,log,show} (in git repos) are allowed."
        }
        PermissionMode::WorkspaceWrite => {
            "workspace fs.write/edit run directly; shell.exec and outside-workspace access wait for user approval; git.{status,diff,log,show} (in git repos) run without approval."
        }
        PermissionMode::DangerFullAccess => {
            "file tools, shell.exec, and git.{status,diff,log,show} (in git repos) run without approval prompts."
        }
    }
}

/// Formats the concise steady or transition permission-mode notice text.
pub(crate) fn format_permission_mode_notice(
    previous: Option<PermissionMode>,
    current: PermissionMode,
) -> String {
    let rules = permission_mode_rules(current);
    match previous {
        Some(prev) if prev != current => format!(
            "Permission mode changed: {} -> {} — {rules}",
            prev.as_str(),
            current.as_str()
        ),
        _ => format!("Active permission mode: {} — {rules}", current.as_str()),
    }
}

/// Mutex-protected delivery states borrowed from `SessionActor` / `TurnContext`.
pub(crate) struct TurnNoticeStates<'a> {
    pub(crate) permission_notices: &'a Mutex<PermissionNoticeState>,
    pub(crate) reminders: &'a Mutex<ReminderState>,
    pub(crate) memory_reminders: &'a Mutex<MemoryReminderState>,
}

/// Per-request inputs for one deterministic turn-notice evaluation.
pub(crate) struct TurnNoticeInputs<'a> {
    pub(crate) events: &'a [EventEnvelope],
    pub(crate) provider: &'a ProviderId,
    pub(crate) model: &'a ModelId,
    pub(crate) reasoning: Option<ReasoningLevel>,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) projected: &'a ProjectedHistory,
    pub(crate) policy: &'a CompactionPolicy,
    pub(crate) memory_limits: &'a MemoryLimits,
    pub(crate) current_usage_seq: Option<Seq>,
    pub(crate) context_window: u64,
    pub(crate) effective_input_tokens: u64,
    pub(crate) stateful: bool,
    pub(crate) first_request_of_turn: bool,
    pub(crate) starts_new_chain: bool,
    pub(crate) agent_authoring: SkillAuthoringMode,
}

/// Closed pre-request notice evaluator and coalescer (ADR 0055).
pub(crate) struct TurnNoticePipeline;

impl TurnNoticePipeline {
    /// Evaluates all due sources in `PermissionMode` → `Compaction` → `SessionMemory` order.
    ///
    /// Appends no events itself: callers append `batch.events` before `request/header` and
    /// push `batch.into_history_item()` at the tail of the outgoing history. Consumes
    /// `pending_tail` just like the previous inline `pending_tail.take()` logic.
    pub(crate) fn collect(
        inputs: &TurnNoticeInputs<'_>,
        states: &TurnNoticeStates<'_>,
        pending_tail: &mut Option<HistoryItem>,
    ) -> TurnNoticeBatch {
        let mut events = Vec::new();
        let mut notices = Vec::new();

        // Durable route audit (root and child sessions alike; never duplicated when unchanged).
        let route_changed = latest_session_route(inputs.events).is_none_or(|prev| {
            prev.provider != *inputs.provider
                || prev.model != *inputs.model
                || prev.reasoning != inputs.reasoning
                || prev.permission_mode != inputs.permission_mode
        });
        if route_changed {
            events.push(SessionEvent::SessionRoute {
                provider: inputs.provider.clone(),
                model: inputs.model.clone(),
                reasoning: inputs.reasoning.clone(),
                permission_mode: inputs.permission_mode,
            });
        }

        // 1. PermissionMode.
        let permission_text = {
            let mut state = lock(states.permission_notices);
            state.evaluate(
                inputs.permission_mode,
                inputs.stateful,
                inputs.starts_new_chain,
            )
        };
        if let Some(text) = permission_text {
            notices.push(TurnNotice {
                kind: TurnNoticeKind::PermissionMode,
                text,
            });
        }

        // 2. Compaction: request-start evaluation overrides pending_tail; otherwise the
        // after-step decision tail (violation notice or interval-due reminder) is used.
        if inputs.first_request_of_turn || inputs.starts_new_chain {
            let decision = {
                let mut state = lock(states.reminders);
                evaluate_request_reminder(
                    inputs.projected,
                    inputs.policy,
                    inputs.context_window,
                    inputs.effective_input_tokens,
                    inputs.stateful,
                    &mut state,
                )
            };
            events.extend(decision.events);
            if let Some(HistoryItem::RuntimeNotice { mut text }) = decision.tail {
                if inputs.agent_authoring == SkillAuthoringMode::Suggest {
                    text.push_str(
                        "\n\nIf the completed blocks capture a reusable workflow, you may call tools.skills.suggest(name=..., description=..., blocks=[...]) citing their block ids; suggestions never defer compaction.",
                    );
                }
                notices.push(TurnNotice {
                    kind: TurnNoticeKind::Compaction,
                    text,
                });
            }
            *pending_tail = None;
        } else if let Some(HistoryItem::RuntimeNotice { mut text }) = pending_tail.take() {
            if inputs.agent_authoring == SkillAuthoringMode::Suggest
                && text.contains("Context usage is")
            {
                text.push_str(
                    "\n\nIf the completed blocks capture a reusable workflow, you may call tools.skills.suggest(name=..., description=..., blocks=[...]) citing their block ids; suggestions never defer compaction.",
                );
            }
            notices.push(TurnNotice {
                kind: TurnNoticeKind::Compaction,
                text,
            });
        }

        // 3. SessionMemory.
        let memory_reminder = {
            let mut state = lock(states.memory_reminders);
            state.evaluate(
                inputs.projected,
                inputs.memory_limits,
                inputs.stateful,
                inputs.policy.reminder_interval_tokens,
                inputs.current_usage_seq,
            )
        };
        if let Some(reminder) = memory_reminder {
            notices.push(TurnNotice {
                kind: TurnNoticeKind::SessionMemory,
                text: reminder.message.clone(),
            });
            events.push(SessionEvent::MemoryReminder(reminder));
        }

        TurnNoticeBatch { notices, events }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::num::NonZeroU64;
    use std::path::PathBuf;
    use std::sync::Arc;

    use harutal_config::credentials::CredentialRef;
    use harutal_config::schema::{ModelConfig, ProviderConfig, ResponseState};
    use harutal_config::xdg::XdgRoots;
    use harutal_core::content::{OriginIdentity, UserContentPart};
    use harutal_core::events::SessionHeader;
    use harutal_core::ids::{ApiProtocol, BaseUrl, CallId, Sha256Digest, StepId, TurnId};
    use harutal_core::memory::{MemoryKey, MemoryOp, MemorySessionCommit};
    use harutal_store::jsonl::JsonlLog;
    use harutal_store::projection::ProjectionEngine;
    use jiff::Timestamp;

    use super::*;
    use crate::actor::SessionEventSink;
    use crate::prompt::PromptManager;
    use crate::tools::pipeline::EventSink as _;

    const W: u64 = 1_000_000;
    const E: u64 = 869_952;
    const SOFT_TOKENS: u64 = 400_000;

    fn session_id() -> harutal_core::ids::SessionId {
        harutal_core::ids::SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0))
    }

    fn turn_id() -> TurnId {
        TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 0))
    }

    fn provider_id() -> ProviderId {
        ProviderId::try_new("mock").expect("valid provider id")
    }

    fn model_id() -> ModelId {
        ModelId::try_new("mock-model").expect("valid model id")
    }

    fn origin() -> OriginIdentity {
        OriginIdentity {
            provider: provider_id(),
            base_url: BaseUrl::parse("http://127.0.0.1:9/v1").expect("valid base url"),
            model: model_id(),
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
            let temp = tempfile::tempdir().expect("tempdir");
            let log = JsonlLog::new(temp.path().join("events.jsonl"));
            log.create(&SessionHeader::new(
                session_id(),
                Timestamp::now(),
                PathBuf::from("/workspace"),
                "0.0.0",
            ))
            .expect("create log");
            let sink = Arc::new(SessionEventSink::new(log.clone()));
            Self {
                _temp: temp,
                log,
                sink,
            }
        }

        fn append(&self, events: &[SessionEvent]) {
            self.sink.append_batch(events).expect("append events");
        }

        fn projected(&self) -> ProjectedHistory {
            let events = self.log.read_valid_prefix().expect("read prefix").events;
            ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()))
        }
    }

    fn usage(input_tokens: u64) -> SessionEvent {
        SessionEvent::Usage {
            request_id: harutal_core::ids::RequestId::new_v7(uuid::Timestamp::from_unix(
                uuid::NoContext,
                3,
                0,
            )),
            attempt: std::num::NonZeroU32::MIN,
            input_tokens,
            output_tokens: 10,
            reasoning_tokens: None,
            cached_input_tokens: None,
        }
    }

    fn memory_commit() -> SessionEvent {
        let key = MemoryKey::try_new("scratch".to_owned()).expect("valid memory key");
        let value = serde_json::json!("x".repeat(150));
        SessionEvent::MemorySessionCommit(MemorySessionCommit {
            call_id: CallId::try_new("call_1").expect("valid call id"),
            step_id: StepId::from_u128(1),
            ops: vec![MemoryOp::Set { key, value }],
            keys: 1,
            bytes: 165,
        })
    }

    fn small_memory_limits() -> MemoryLimits {
        let mut limits = harutal_config::schema::ConfigV1::default()
            .session_memory
            .limits()
            .expect("default memory limits");
        limits.max_total_bytes = NonZeroU64::new(200).expect("non-zero bytes");
        limits
    }

    fn base_inputs<'a>(
        origin: &'a OriginIdentity,
        events: &'a [EventEnvelope],
        projected: &'a ProjectedHistory,
        policy: &'a CompactionPolicy,
        memory_limits: &'a MemoryLimits,
    ) -> TurnNoticeInputs<'a> {
        TurnNoticeInputs {
            events,
            provider: &origin.provider,
            model: &origin.model,
            reasoning: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            projected,
            policy,
            memory_limits,
            current_usage_seq: None,
            context_window: W,
            effective_input_tokens: E,
            stateful: false,
            first_request_of_turn: false,
            starts_new_chain: false,
            agent_authoring: SkillAuthoringMode::Suggest,
        }
    }

    #[test]
    fn kind_order_is_deterministic() {
        assert!(TurnNoticeKind::PermissionMode < TurnNoticeKind::Compaction);
        assert!(TurnNoticeKind::Compaction < TurnNoticeKind::SessionMemory);
    }

    #[test]
    fn coalesces_multiple_notices_into_one_history_item_and_none_when_empty() {
        let empty = TurnNoticeBatch::default();
        assert_eq!(empty.into_history_item(), None);

        let batch = TurnNoticeBatch {
            notices: vec![
                TurnNotice {
                    kind: TurnNoticeKind::PermissionMode,
                    text: "perm".to_owned(),
                },
                TurnNotice {
                    kind: TurnNoticeKind::Compaction,
                    text: "comp".to_owned(),
                },
                TurnNotice {
                    kind: TurnNoticeKind::SessionMemory,
                    text: "mem".to_owned(),
                },
            ],
            events: Vec::new(),
        };
        assert_eq!(
            batch.into_history_item(),
            Some(HistoryItem::RuntimeNotice {
                text: "perm\n\ncomp\n\nmem".to_owned(),
            })
        );
    }

    #[test]
    fn format_permission_mode_notice_steady_and_transition_wording() {
        assert_eq!(
            format_permission_mode_notice(None, PermissionMode::ReadOnly),
            "Active permission mode: read-only — workspace writes and shell.exec are denied; fs.read/list/glob/grep and git.{status,diff,log,show} (in git repos) are allowed."
        );
        assert_eq!(
            format_permission_mode_notice(
                Some(PermissionMode::WorkspaceWrite),
                PermissionMode::WorkspaceWrite,
            ),
            "Active permission mode: workspace-write — workspace fs.write/edit run directly; shell.exec and outside-workspace access wait for user approval; git.{status,diff,log,show} (in git repos) run without approval."
        );
        assert_eq!(
            format_permission_mode_notice(
                Some(PermissionMode::ReadOnly),
                PermissionMode::DangerFullAccess
            ),
            "Permission mode changed: read-only -> danger-full-access — file tools, shell.exec, and git.{status,diff,log,show} (in git repos) run without approval prompts."
        );
    }

    #[test]
    fn stateless_permission_notice_repeats_every_request_with_transition_wording() {
        let mut state = PermissionNoticeState::default();
        let initial = state
            .evaluate(PermissionMode::ReadOnly, false, false)
            .expect("initial notice");
        assert_eq!(
            initial,
            format_permission_mode_notice(None, PermissionMode::ReadOnly)
        );
        let steady = state
            .evaluate(PermissionMode::ReadOnly, false, false)
            .expect("steady stateless notice");
        assert_eq!(steady, initial);
        let changed = state
            .evaluate(PermissionMode::WorkspaceWrite, false, false)
            .expect("transition notice");
        assert_eq!(
            changed,
            format_permission_mode_notice(
                Some(PermissionMode::ReadOnly),
                PermissionMode::WorkspaceWrite
            )
        );
        assert!(changed.starts_with("Permission mode changed: read-only -> workspace-write — "));
    }

    #[test]
    fn stateful_permission_notice_chain_lifecycle_and_reset() {
        let mut state = PermissionNoticeState::default();
        // Initial chain start emits steady once.
        let first = state.evaluate(PermissionMode::WorkspaceWrite, true, true);
        assert_eq!(
            first.as_deref(),
            Some(
                "Active permission mode: workspace-write — workspace fs.write/edit run directly; shell.exec and outside-workspace access wait for user approval; git.{status,diff,log,show} (in git repos) run without approval."
            )
        );
        // Unchanged subsequent steps in the same chain emit nothing.
        assert_eq!(
            state.evaluate(PermissionMode::WorkspaceWrite, true, false),
            None
        );
        assert_eq!(
            state.evaluate(PermissionMode::WorkspaceWrite, true, false),
            None
        );
        // Mid-chain transition emits transition wording once.
        let transition = state.evaluate(PermissionMode::DangerFullAccess, true, false);
        assert_eq!(
            transition.as_deref(),
            Some(
                "Permission mode changed: workspace-write -> danger-full-access — file tools, shell.exec, and git.{status,diff,log,show} (in git repos) run without approval prompts."
            )
        );
        assert_eq!(
            state.evaluate(PermissionMode::DangerFullAccess, true, false),
            None
        );
        // A new chain with unchanged mode still re-announces once via starts_new_chain.
        let new_chain = state.evaluate(PermissionMode::DangerFullAccess, true, true);
        assert_eq!(
            new_chain,
            Some(format_permission_mode_notice(
                None,
                PermissionMode::DangerFullAccess
            ))
        );
        // Reset (overflow / complete compaction) forces re-announcement on the next chain start.
        state.reset();
        assert_eq!(
            state.evaluate(PermissionMode::DangerFullAccess, true, false),
            Some(format_permission_mode_notice(
                None,
                PermissionMode::DangerFullAccess
            ))
        );
    }

    #[test]
    fn collect_orders_permission_compaction_memory_and_keeps_typed_events() {
        let fixture = LogFixture::new();
        fixture.append(&[
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![UserContentPart::Text {
                    text: "work".to_owned(),
                }],
            },
            usage(SOFT_TOKENS),
            memory_commit(),
        ]);
        let projected = fixture.projected();
        assert_eq!(projected.last_input_tokens, Some(SOFT_TOKENS));
        assert!(
            projected.memory.bytes() > 120,
            "memory exceeds soft ratio of 200"
        );

        let policy = CompactionPolicy::default();
        let memory_limits = small_memory_limits();
        let perm_mutex = Mutex::new(PermissionNoticeState::default());
        let rem_mutex = Mutex::new(ReminderState::new());
        let mem_mutex = Mutex::new(MemoryReminderState::default());
        let states = TurnNoticeStates {
            permission_notices: &perm_mutex,
            reminders: &rem_mutex,
            memory_reminders: &mem_mutex,
        };
        let log_events = fixture.log.read_valid_prefix().expect("events").events;
        let origin = origin();
        let batch = TurnNoticePipeline::collect(
            &TurnNoticeInputs {
                permission_mode: PermissionMode::ReadOnly,
                first_request_of_turn: true,
                ..base_inputs(&origin, &log_events, &projected, &policy, &memory_limits)
            },
            &states,
            &mut None,
        );

        let kinds: Vec<TurnNoticeKind> = batch.notices.iter().map(|n| n.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TurnNoticeKind::PermissionMode,
                TurnNoticeKind::Compaction,
                TurnNoticeKind::SessionMemory,
            ]
        );
        assert!(batch.events.iter().any(|e| matches!(
            e,
            SessionEvent::SessionRoute {
                permission_mode: PermissionMode::ReadOnly,
                ..
            }
        )));
        assert!(
            batch
                .events
                .iter()
                .any(|e| matches!(e, SessionEvent::CompactionReminder { .. }))
        );
        assert!(
            batch
                .events
                .iter()
                .any(|e| matches!(e, SessionEvent::MemoryReminder(_)))
        );

        let expected_joined = batch
            .notices
            .iter()
            .map(|n| n.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        assert_eq!(
            batch.into_history_item(),
            Some(HistoryItem::RuntimeNotice {
                text: expected_joined
            })
        );
    }

    #[test]
    fn collect_uses_pending_tail_between_turn_boundaries_and_session_route_only_on_change() {
        let fixture = LogFixture::new();
        fixture.append(&[SessionEvent::UserMessage {
            turn_id: turn_id(),
            content: vec![UserContentPart::Text {
                text: "hi".to_owned(),
            }],
        }]);
        let projected = fixture.projected();
        let policy = CompactionPolicy::default();
        let memory_limits = small_memory_limits();
        let perm_mutex = Mutex::new(PermissionNoticeState::default());
        let rem_mutex = Mutex::new(ReminderState::new());
        let mem_mutex = Mutex::new(MemoryReminderState::default());
        let states = TurnNoticeStates {
            permission_notices: &perm_mutex,
            reminders: &rem_mutex,
            memory_reminders: &mem_mutex,
        };
        let log_events = fixture.log.read_valid_prefix().expect("events").events;
        let origin = origin();

        let mut pending = Some(HistoryItem::RuntimeNotice {
            text: "violation tail".to_owned(),
        });
        let first = TurnNoticePipeline::collect(
            &TurnNoticeInputs {
                stateful: true,
                ..base_inputs(&origin, &log_events, &projected, &policy, &memory_limits)
            },
            &states,
            &mut pending,
        );
        assert!(pending.is_none(), "collect consumes pending_tail");
        assert_eq!(first.notices.len(), 2);
        assert_eq!(first.notices[0].kind, TurnNoticeKind::PermissionMode);
        assert_eq!(first.notices[1].kind, TurnNoticeKind::Compaction);
        assert_eq!(first.notices[1].text, "violation tail");

        // Simulate the session log now containing the first route event; unchanged route emits none.
        let mut events_with_route = log_events.clone();
        if let Some(route) = first
            .events
            .iter()
            .find(|e| matches!(e, SessionEvent::SessionRoute { .. }))
        {
            events_with_route.push(EventEnvelope::new(
                Seq(999),
                Timestamp::now(),
                route.clone(),
            ));
        }
        let second = TurnNoticePipeline::collect(
            &TurnNoticeInputs {
                stateful: true,
                ..base_inputs(
                    &origin,
                    &events_with_route,
                    &projected,
                    &policy,
                    &memory_limits,
                )
            },
            &states,
            &mut None,
        );
        assert!(
            second.notices.is_empty(),
            "stateful unchanged step emits no notices"
        );
        assert!(
            second.events.is_empty(),
            "unchanged route emits no SessionRoute"
        );
    }

    #[test]
    fn prompt_manager_sha256_is_invariant_across_permission_modes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical tempdir");
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).expect("create workspace");
        let xdg = XdgRoots::for_home(&root).expect("xdg roots");

        let mut base_config = harutal_config::schema::ConfigV1::default();
        base_config.agent.provider = provider_id();
        base_config.agent.model = Some(model_id());
        base_config.providers.insert(
            provider_id(),
            ProviderConfig {
                display_name: "Offline Mock".to_owned(),
                base_url: BaseUrl::parse("https://example.test/v1/").expect("base url"),
                api: ApiProtocol::Responses,
                response_state: ResponseState::Stateless,
                credential: CredentialRef::parse("credential:offline").expect("credential"),
                timeout_ms: 5_000,
                max_retries: 0,
                prompt_cache_key: false,
                models: BTreeMap::from([(model_id(), ModelConfig::default())]),
            },
        );

        let descriptors = crate::tools::fs::descriptors();
        let mut baseline: Option<(String, Sha256Digest, OriginIdentity)> = None;
        for mode in [
            PermissionMode::ReadOnly,
            PermissionMode::WorkspaceWrite,
            PermissionMode::DangerFullAccess,
        ] {
            let mut config = base_config.clone();
            config.permissions.mode = mode;
            let prompt = PromptManager::new(&xdg, &workspace, &config, &descriptors)
                .expect("prompt manager");
            let snapshot = (
                prompt.system_prompt().to_owned(),
                prompt.prompt_sha256(),
                prompt.origin().clone(),
            );
            if let Some(expected) = &baseline {
                assert_eq!(
                    &snapshot, expected,
                    "permission mode must not affect system prompt"
                );
            } else {
                baseline = Some(snapshot);
            }
        }
    }
}
