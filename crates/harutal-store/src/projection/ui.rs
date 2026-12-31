//! UI projection and session summary derivation.

use std::io::{BufRead as _, BufReader};

use harutal_core::ids::{ModelId, ProviderId, ReasoningLevel, SessionId, SwarmPostId};
use harutal_core::llm::UsageStats;
use harutal_core::subagent::{
    DataPayloadRef, SubagentLineage, SubagentSeed, SubagentStatus, SwarmAuthor, SwarmMention,
    WorktreeDiffSummary,
};

use super::*;

// ---------------------------------------------------------------------------
// UI projection
// ---------------------------------------------------------------------------

/// One recorded program output chunk for a UI program card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiProgramOutput {
    /// Event sequence number of the chunk.
    pub seq: Seq,
    /// The standard stream that produced the chunk.
    pub stream: OutputStream,
    /// The coalesced chunk text.
    pub text: String,
}

/// One recorded outer or nested tool result for the UI timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiToolResult {
    /// Event sequence number of the result.
    pub seq: Seq,
    /// The typed success or failure outcome.
    pub outcome: ToolOutcome,
    /// How long the call took.
    pub duration: Duration,
}

/// One approval decision attached to a UI approval card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiApprovalDecision {
    /// The decision reached.
    pub decision: ApprovalDecision,
    /// Who made the decision.
    pub decided_by: ApprovalActor,
}

/// Provenance record for one explicit user reattachment (`source/reattach`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiSourceReattach {
    /// Typed reference to the original `user/message` event.
    pub source: UserMessageRef,
    /// Source visibility/storage state at attach time.
    pub state: SourceState,
    /// SHA-256 digest of the exact attached quote text.
    pub sha256: Sha256Digest,
    /// Exact Unicode character count of the attached quote text.
    pub chars: u64,
    /// Whether the attached quote was truncated to a bounded page.
    pub truncated: bool,
    /// Whether secret redaction changed the attached quote text.
    pub redacted: bool,
}

/// A pending approval card shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiApprovalCard {
    /// The host-generated approval identifier.
    pub approval_id: ApprovalId,
    /// The nested host tool call identifier awaiting approval.
    pub call_id: CallId,
    /// The typed host tool invocation awaiting approval.
    pub call: HostToolCall,
    /// The exact session grant key this approval would create.
    pub grant_key: SessionGrantKey,
    /// An optional human-readable reason for the approval request.
    pub reason: Option<String>,
    /// Event sequence number of the approval request.
    pub requested_seq: Seq,
}

/// One compaction prune action recorded in a UI compaction card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiCompactionPrune {
    /// Event sequence number of the prune event.
    pub seq: Seq,
    /// The targeted event sequence number.
    pub target_seq: Seq,
    /// The replacement action.
    pub action: PruneAction,
}

/// One compaction summary recorded in a UI compaction card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiCompactionSummary {
    /// Event sequence number of the summary event.
    pub seq: Seq,
    /// Original block range folded into the summary.
    pub block_range: BlockRange,
    /// Event sequence at which the summary is projected.
    pub anchor_seq: Seq,
    /// The closure of shadowed event sequence numbers.
    pub shadowed_seqs: Vec<Seq>,
    /// The summary text.
    pub text: String,
    /// Exact Unicode character count of the summary text.
    pub chars: u64,
    /// Exact characters freed when recorded.
    pub chars_freed: Option<u64>,
    /// The model that wrote the summary, when model-written.
    pub model: Option<ModelId>,
    /// Whether this summary is live in the model projection.
    pub active: bool,
    /// The immutable bare summary tag.
    pub tag: String,
}

/// The transaction status shown on a UI compaction marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCompactionStatus {
    /// The transaction committed (`status: "ok"`).
    Committed,
    /// The transaction failed with a recorded error.
    Failed {
        /// The failure message.
        error: String,
    },
    /// Stop cancelled the transaction before it committed.
    Cancelled,
    /// The transaction has no `compaction/end` (interrupted; recovery closes it as failed).
    Unclosed,
}

/// A compaction marker card shown in the UI timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiCompactionCard {
    /// The host-generated compaction identifier.
    pub compaction_id: CompactionId,
    /// What started the transaction.
    pub trigger: CompactionTrigger,
    /// The transaction status.
    pub status: UiCompactionStatus,
    /// Event sequence of the compaction start.
    pub start_seq: Seq,
    /// Event sequence of the compaction end, when present.
    pub end_seq: Option<Seq>,
    /// Prune actions recorded in this transaction.
    pub prunes: Vec<UiCompactionPrune>,
    /// Summaries recorded in this transaction.
    pub summaries: Vec<UiCompactionSummary>,
}

/// One conversation/activity timeline item in the UI projection.
#[derive(Debug, Clone, PartialEq)]
pub enum UiTimelineItem {
    /// A user message.
    UserMessage {
        /// Event sequence number.
        seq: Seq,
        /// The turn that owns the message.
        turn_id: TurnId,
        /// Ordered text and image parts (original content, including shadowed images).
        content: Vec<UserContentPart>,
        /// Whether a committed summary shadows the message from the model projection.
        shadowed: bool,
        /// Whether this is the protected current user message.
        protected: bool,
        /// Explicit user source reattachments attached to this message, in order.
        reattached_sources: Vec<UiSourceReattach>,
    },
    /// A completed assistant message.
    AssistantMessage {
        /// Event sequence number.
        seq: Seq,
        /// The turn that owns the message.
        turn_id: TurnId,
        /// The step that produced the message.
        step_id: StepId,
        /// Ordered text and reasoning parts.
        content: Vec<AssistantPart>,
        /// The containing block id, when the step is completed.
        block_id: Option<BlockId>,
        /// Whether a committed summary shadows the containing block.
        shadowed: bool,
        /// The provider finish reason when reported.
        finish_reason: Option<FinishReason>,
    },
    /// A `run_code` program card.
    Program {
        /// The outer call identifier.
        call_id: CallId,
        /// The containing block id, when completed.
        block_id: Option<BlockId>,
        /// The Python source code.
        code: String,
        /// The effective timeout.
        timeout: Duration,
        /// Coalesced stdout/stderr chunks in order.
        output: Vec<UiProgramOutput>,
        /// The program outcome, when it ended.
        outcome: Option<ProgramOutcome>,
        /// How long the program ran, when it ended.
        duration: Option<Duration>,
        /// The model-visible outer `tool/result`, when committed.
        result: Option<UiToolResult>,
    },
    /// A nested host tool card.
    HostTool {
        /// Event sequence number of the tool call.
        seq: Seq,
        /// The nested call identifier.
        call_id: CallId,
        /// The outer `run_code` call that owns this nested call.
        parent_call_id: CallId,
        /// The typed host tool invocation.
        call: HostToolCall,
        /// The nested result, when committed.
        result: Option<UiToolResult>,
        /// The containing block id, when completed.
        block_id: Option<BlockId>,
    },
    /// An approval request and its decision, when recorded.
    Approval {
        /// Event sequence number of the approval request.
        seq: Seq,
        /// The host-generated approval identifier.
        approval_id: ApprovalId,
        /// The nested host tool call identifier awaiting approval.
        call_id: CallId,
        /// The typed host tool invocation.
        call: HostToolCall,
        /// The exact session grant key this approval would create.
        grant_key: SessionGrantKey,
        /// An optional human-readable reason.
        reason: Option<String>,
        /// The decision, when decided.
        decision: Option<UiApprovalDecision>,
    },
    /// A compaction marker (including failed and unclosed transactions).
    Compaction(UiCompactionCard),
    /// A host runtime reset notice.
    RuntimeReset {
        /// Event sequence number.
        seq: Seq,
        /// Why program state was lost.
        reason: ResetReason,
        /// Whether a committed summary shadows the reset.
        shadowed: bool,
    },
    /// An inline retry entry.
    Retry {
        /// Event sequence number.
        seq: Seq,
        /// The request identifier.
        request_id: RequestId,
        /// The attempt that failed.
        attempt: NonZeroU32,
        /// The configured maximum attempts.
        max_attempts: NonZeroU32,
        /// The backoff delay before the next attempt.
        delay: Duration,
        /// The sanitized provider error summary.
        error: ProviderErrorSummary,
    },
    /// An inline final request failure entry.
    RequestFailure {
        /// Event sequence number.
        seq: Seq,
        /// The request identifier.
        request_id: RequestId,
        /// The turn that owns the request.
        turn_id: TurnId,
        /// The step that owns the request.
        step_id: StepId,
        /// The number of attempts made.
        attempts: NonZeroU32,
        /// The sanitized provider error summary.
        error: ProviderErrorSummary,
    },
    /// A log-only compaction reminder audit entry.
    Reminder {
        /// Event sequence number.
        seq: Seq,
        /// The reminder tier that was due.
        tier: ReminderTier,
        /// Exact provider-reported input tokens that triggered the reminder.
        input_tokens: u64,
        /// The effective input budget used to evaluate thresholds.
        effective_input_tokens: u64,
        /// Aggregate compactable blocks recorded at reminder time.
        compactable: CompactableAggregate,
        /// Aggregate live summaries recorded at reminder time.
        summaries: SummaryAggregate,
    },
    /// One durable Swarm Board post (`swarm/post`, ADR 0049).
    SwarmPost {
        /// Event sequence number in the root log.
        seq: Seq,
        /// Host-generated post identifier.
        post_id: SwarmPostId,
        /// Session that authored the post.
        author_session_id: SessionId,
        /// Typed author identity.
        author: SwarmAuthor,
        /// Post body text.
        body: String,
        /// Parsed mention targets.
        mentions: Vec<SwarmMention>,
        /// Post id this post replies to, when threaded.
        reply_to: Option<SwarmPostId>,
    },
    /// A reactive runtime notice injected into the model conversation (`runtime/notice`).
    RuntimeNotice {
        /// Event sequence number.
        seq: Seq,
        /// Notice text.
        text: String,
    },
    /// A child RLM subagent invocation (`subagent/spawned` paired with `subagent/settled`).
    Subagent {
        /// Event sequence number of the spawn event.
        seq: Seq,
        /// Durable child session identifier.
        child_session_id: SessionId,
        /// Full child lineage metadata (name, depth, workspace, board).
        lineage: SubagentLineage,
        /// Provider serving the child.
        provider: ProviderId,
        /// Model serving the child.
        model: ModelId,
        /// Optional reasoning level.
        reasoning: Option<ReasoningLevel>,
        /// How the child was seeded (`Fresh`, `Fork`, or `Resume`).
        seed: SubagentSeed,
        /// Optional structured context reference passed into the child.
        context_ref: Option<DataPayloadRef>,
        /// Terminal outcome once settled (`None` while running).
        status: Option<SubagentStatus>,
        /// Aggregated provider usage once settled.
        usage: Option<UsageStats>,
        /// Wall-clock duration once settled.
        duration: Option<Duration>,
        /// Typed worktree diff summary once settled.
        diff_summary: Option<WorktreeDiffSummary>,
        /// Optional structured result payload reference returned by the child.
        data_ref: Option<DataPayloadRef>,
    },
    /// A typed diagnostic entry.
    Diagnostic {
        /// Event sequence number.
        seq: Seq,
        /// The typed diagnostic record.
        diagnostic: SessionDiagnostic,
    },
}

/// Context-meter values shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiContextMeter {
    /// Exact provider-reported input tokens, or `None` before usage or after compaction.
    pub last_input_tokens: Option<u64>,
    /// Exact provider-reported cached input tokens of that same usage.
    pub last_cached_input_tokens: Option<u64>,
    /// Token-weighted prompt-cache usage over every recorded `usage` event.
    pub session_cache: CacheUsage,
    /// Token-weighted prompt-cache usage since the latest committed compaction.
    pub since_compaction_cache: CacheUsage,
    /// The protected current user message sequence number, when one is protected.
    pub protected_user_seq: Option<Seq>,
    /// Aggregate live compactable blocks.
    pub compactable: CompactableAggregate,
    /// Aggregate live summaries.
    pub summaries: SummaryAggregate,
    /// Authoritative reduced `memory.session` state.
    pub memory: harutal_core::memory::MemoryState,
    /// Projected user-message images.
    pub images: ImageAggregate,
    /// The active tail reminder tier, if any.
    pub active_reminder_tier: Option<ReminderTier>,
    /// The latest recorded stateful Responses chain link.
    pub chain_tip: Option<ChainTip>,
    /// Why the chain must be reset before the next request.
    pub chain_reset_needed: Option<ChainResetReason>,
}

/// The high-level UI activity state derived from the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiStatus {
    /// No open turn, compaction, or retry.
    Idle,
    /// A turn is open.
    TurnActive {
        /// The open turn identifier.
        turn_id: TurnId,
    },
    /// A compaction transaction is open.
    Compacting {
        /// The open compaction identifier.
        compaction_id: CompactionId,
    },
    /// The last request event is a scheduled retry.
    Retrying {
        /// The request identifier.
        request_id: RequestId,
        /// The attempt that failed.
        attempt: NonZeroU32,
        /// The configured maximum attempts.
        max_attempts: NonZeroU32,
        /// The backoff delay before the next attempt.
        delay: Duration,
    },
}

/// Complete UI projection rebuilt from a session log.
#[derive(Debug, Clone, PartialEq)]
pub struct UiProjection {
    /// The newest rendered system prompt.
    pub system_prompt: Option<String>,
    /// The newest `AGENTS.md` instructions snapshot.
    pub instructions: Option<InstructionsData>,
    /// Timeline items in event order (including shadowed and failed/unclosed events).
    pub timeline: Vec<UiTimelineItem>,
    /// Approval cards that are still pending a decision.
    pub pending_approvals: Vec<UiApprovalCard>,
    /// Context-meter values.
    pub context: UiContextMeter,
    /// High-level activity state.
    pub status: UiStatus,
    /// The currently open turn, if any.
    pub active_turn: Option<TurnId>,
    /// Compaction transactions without a closing `compaction/end`.
    pub open_compactions: Vec<CompactionId>,
    /// Failed and unclosed compaction transactions visible in the UI.
    pub failed_compactions: Vec<CompactionId>,
    /// The protected current user message sequence number, if any.
    pub protected_user_seq: Option<Seq>,
    /// Most recent durable session route and permission ceiling recorded in the log (ADR 0049).
    pub route: Option<SessionRouteState>,
}

pub(super) fn derive_ui_projection(events: &[EventEnvelope]) -> UiProjection {
    let committed = CommittedTxSet::from_events(events);
    let compaction = ActiveCompactionMap::apply_chronological(events, &committed);
    let blocks = collect_blocks(events);
    let seq_to_block = build_seq_to_block(&blocks);
    let block_aux = build_block_aux(events, &blocks, &compaction);
    let open_turn = derive_open_turn(events);
    let protected = protected_user_seq(events, open_turn);
    let active_summary_by_event: BTreeMap<Seq, &ActiveSummary> = compaction
        .active_summaries
        .values()
        .map(|summary| (summary.event_seq, summary))
        .collect();
    let history = project(events, None, open_turn, None);

    let mut system_prompt = None;
    let mut instructions = None;
    let mut timeline: Vec<UiTimelineItem> = Vec::new();
    let mut pending_approvals: Vec<UiApprovalCard> = Vec::new();
    let mut call_index: HashMap<CallId, usize> = HashMap::new();
    let mut approval_index: HashMap<ApprovalId, usize> = HashMap::new();
    let mut compaction_index: HashMap<CompactionId, usize> = HashMap::new();
    let mut open_compactions: Vec<CompactionId> = Vec::new();
    let mut retry_status: Option<UiStatus> = None;

    for env in events {
        let seq = env.seq;
        match &env.event {
            SessionEvent::SystemMessage { text, .. } => system_prompt = Some(text.clone()),
            SessionEvent::InstructionsSnapshot {
                sha256,
                files,
                text,
                ..
            } => {
                instructions = Some(InstructionsData {
                    sha256: *sha256,
                    files: files.clone(),
                    text: text.clone(),
                });
            }
            SessionEvent::UserMessage { turn_id, content } => {
                timeline.push(UiTimelineItem::UserMessage {
                    seq,
                    turn_id: *turn_id,
                    content: content.clone(),
                    shadowed: compaction.shadowed_seqs.contains(&seq),
                    protected: protected == Some(seq),
                    reattached_sources: Vec::new(),
                });
            }
            SessionEvent::SourceReattach {
                source,
                state,
                sha256,
                chars,
                truncated,
                redacted,
            } => {
                let record = UiSourceReattach {
                    source: *source,
                    state: *state,
                    sha256: *sha256,
                    chars: *chars,
                    truncated: *truncated,
                    redacted: *redacted,
                };
                if let Some(UiTimelineItem::UserMessage {
                    reattached_sources, ..
                }) = timeline
                    .iter_mut()
                    .rev()
                    .find(|item| matches!(item, UiTimelineItem::UserMessage { .. }))
                {
                    reattached_sources.push(record);
                }
            }
            SessionEvent::AssistantMessage {
                turn_id,
                step_id,
                content,
                finish_reason,
                ..
            } => {
                let block_id = seq_to_block.get(&seq).copied();
                let shadowed = compaction.shadowed_seqs.contains(&seq)
                    || block_id
                        .is_some_and(|id| block_aux.get(&id).is_some_and(|aux| aux.shadowed));
                timeline.push(UiTimelineItem::AssistantMessage {
                    seq,
                    turn_id: *turn_id,
                    step_id: *step_id,
                    content: content.clone(),
                    block_id,
                    shadowed,
                    finish_reason: *finish_reason,
                });
            }
            SessionEvent::ToolCall {
                call_id, payload, ..
            } => {
                let block_id = seq_to_block.get(&seq).copied();
                match payload {
                    ToolCallPayload::RunCode(args) => {
                        let index = timeline.len();
                        timeline.push(UiTimelineItem::Program {
                            call_id: call_id.clone(),
                            block_id,
                            code: args.code.clone(),
                            timeout: args.timeout.unwrap_or_default(),
                            output: Vec::new(),
                            outcome: None,
                            duration: None,
                            result: None,
                        });
                        call_index.insert(call_id.clone(), index);
                    }
                    ToolCallPayload::HostTool {
                        parent_call_id,
                        call,
                    } => {
                        let index = timeline.len();
                        timeline.push(UiTimelineItem::HostTool {
                            seq,
                            call_id: call_id.clone(),
                            parent_call_id: parent_call_id.clone(),
                            call: call.clone(),
                            result: None,
                            block_id,
                        });
                        call_index.insert(call_id.clone(), index);
                    }
                }
            }
            SessionEvent::ProgramStart {
                call_id,
                code,
                timeout,
            } => {
                if let Some(&index) = call_index.get(call_id)
                    && let UiTimelineItem::Program {
                        code: program_code,
                        timeout: program_timeout,
                        ..
                    } = &mut timeline[index]
                {
                    *program_code = code.clone();
                    *program_timeout = *timeout;
                }
            }
            SessionEvent::ProgramOutput {
                call_id,
                stream,
                text,
            } => {
                if let Some(&index) = call_index.get(call_id)
                    && let UiTimelineItem::Program { output, .. } = &mut timeline[index]
                {
                    output.push(UiProgramOutput {
                        seq,
                        stream: *stream,
                        text: text.clone(),
                    });
                }
            }
            SessionEvent::ProgramEnd {
                call_id,
                outcome,
                duration,
            } => {
                if let Some(&index) = call_index.get(call_id)
                    && let UiTimelineItem::Program {
                        outcome: program_outcome,
                        duration: program_duration,
                        ..
                    } = &mut timeline[index]
                {
                    *program_outcome = Some(outcome.clone());
                    *program_duration = Some(*duration);
                }
            }
            SessionEvent::ToolResult {
                call_id,
                outcome,
                duration,
            } => {
                if let Some(&index) = call_index.get(call_id) {
                    let result = UiToolResult {
                        seq,
                        outcome: outcome.clone(),
                        duration: *duration,
                    };
                    match &mut timeline[index] {
                        UiTimelineItem::Program { result: slot, .. }
                        | UiTimelineItem::HostTool { result: slot, .. } => {
                            *slot = Some(result);
                        }
                        _ => {}
                    }
                }
            }
            SessionEvent::ApprovalRequested {
                approval_id,
                call_id,
                call,
                grant_key,
                reason,
            } => {
                let index = timeline.len();
                timeline.push(UiTimelineItem::Approval {
                    seq,
                    approval_id: *approval_id,
                    call_id: call_id.clone(),
                    call: call.clone(),
                    grant_key: grant_key.clone(),
                    reason: reason.clone(),
                    decision: None,
                });
                approval_index.insert(*approval_id, index);
                pending_approvals.push(UiApprovalCard {
                    approval_id: *approval_id,
                    call_id: call_id.clone(),
                    call: call.clone(),
                    grant_key: grant_key.clone(),
                    reason: reason.clone(),
                    requested_seq: seq,
                });
            }
            SessionEvent::ApprovalDecided {
                approval_id,
                decision,
                decided_by,
            } => {
                if let Some(&index) = approval_index.get(approval_id)
                    && let UiTimelineItem::Approval { decision: slot, .. } = &mut timeline[index]
                {
                    *slot = Some(UiApprovalDecision {
                        decision: *decision,
                        decided_by: *decided_by,
                    });
                }
                pending_approvals.retain(|card| card.approval_id != *approval_id);
            }
            SessionEvent::CompactionStart {
                compaction_id,
                trigger,
            } => {
                let index = timeline.len();
                timeline.push(UiTimelineItem::Compaction(UiCompactionCard {
                    compaction_id: *compaction_id,
                    trigger: *trigger,
                    status: UiCompactionStatus::Unclosed,
                    start_seq: seq,
                    end_seq: None,
                    prunes: Vec::new(),
                    summaries: Vec::new(),
                }));
                compaction_index.insert(*compaction_id, index);
                open_compactions.push(*compaction_id);
            }
            SessionEvent::CompactionPrune {
                compaction_id,
                target_seq,
                action,
            } => {
                if let Some(&index) = compaction_index.get(compaction_id)
                    && let UiTimelineItem::Compaction(card) = &mut timeline[index]
                {
                    card.prunes.push(UiCompactionPrune {
                        seq,
                        target_seq: *target_seq,
                        action: action.clone(),
                    });
                }
            }
            SessionEvent::CompactionSummary {
                compaction_id,
                block_range,
                anchor_seq,
                shadowed_seqs,
                text,
                chars,
                chars_freed,
                model,
            } => {
                if let Some(&index) = compaction_index.get(compaction_id)
                    && let UiTimelineItem::Compaction(card) = &mut timeline[index]
                {
                    let resolved_shadowed = active_summary_by_event.get(&seq).map_or_else(
                        || shadowed_seqs.clone(),
                        |active| active.shadowed_seqs.iter().copied().collect(),
                    );
                    card.summaries.push(UiCompactionSummary {
                        seq,
                        block_range: *block_range,
                        anchor_seq: *anchor_seq,
                        shadowed_seqs: resolved_shadowed,
                        text: text.clone(),
                        chars: *chars,
                        chars_freed: *chars_freed,
                        model: model.clone(),
                        active: active_summary_by_event.contains_key(&seq),
                        tag: summary_tag(*block_range),
                    });
                }
            }
            SessionEvent::CompactionEnd {
                compaction_id,
                status,
            } => {
                if let Some(&index) = compaction_index.get(compaction_id)
                    && let UiTimelineItem::Compaction(card) = &mut timeline[index]
                {
                    card.status = match status {
                        CompactionStatus::Ok => UiCompactionStatus::Committed,
                        CompactionStatus::Failed { error } => UiCompactionStatus::Failed {
                            error: error.clone(),
                        },
                        CompactionStatus::Cancelled => UiCompactionStatus::Cancelled,
                    };
                    card.end_seq = Some(seq);
                }
                open_compactions.retain(|id| id != compaction_id);
            }
            SessionEvent::CompactionReminder {
                tier,
                input_tokens,
                effective_input_tokens,
                compactable,
                summaries,
                ..
            } => {
                timeline.push(UiTimelineItem::Reminder {
                    seq,
                    tier: *tier,
                    input_tokens: *input_tokens,
                    effective_input_tokens: *effective_input_tokens,
                    compactable: *compactable,
                    summaries: *summaries,
                });
            }
            SessionEvent::RuntimeReset { reason } => {
                timeline.push(UiTimelineItem::RuntimeReset {
                    seq,
                    reason: *reason,
                    shadowed: compaction.shadowed_seqs.contains(&seq),
                });
            }
            SessionEvent::RequestRetry {
                request_id,
                attempt,
                max_attempts,
                delay,
                error,
            } => {
                timeline.push(UiTimelineItem::Retry {
                    seq,
                    request_id: *request_id,
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                    delay: *delay,
                    error: error.clone(),
                });
                retry_status = Some(UiStatus::Retrying {
                    request_id: *request_id,
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                    delay: *delay,
                });
            }
            SessionEvent::RequestAttempt { .. }
            | SessionEvent::RequestFailed { .. }
            | SessionEvent::Usage { .. }
            | SessionEvent::RequestHeader { .. }
            | SessionEvent::ResponseChain { .. } => {
                retry_status = None;
                if let SessionEvent::RequestFailed {
                    request_id,
                    turn_id,
                    step_id,
                    attempts,
                    error,
                    ..
                } = &env.event
                {
                    timeline.push(UiTimelineItem::RequestFailure {
                        seq,
                        request_id: *request_id,
                        turn_id: *turn_id,
                        step_id: *step_id,
                        attempts: *attempts,
                        error: error.clone(),
                    });
                }
            }
            SessionEvent::SwarmPost {
                post_id,
                author_session_id,
                author,
                body,
                mentions,
                reply_to,
            } => {
                timeline.push(UiTimelineItem::SwarmPost {
                    seq,
                    post_id: *post_id,
                    author_session_id: *author_session_id,
                    author: author.clone(),
                    body: body.clone(),
                    mentions: mentions.clone(),
                    reply_to: *reply_to,
                });
            }
            SessionEvent::RuntimeNotice { text } => {
                timeline.push(UiTimelineItem::RuntimeNotice {
                    seq,
                    text: text.clone(),
                });
            }
            SessionEvent::SubagentSpawned {
                child_session_id,
                lineage,
                provider,
                model,
                reasoning,
                seed,
                context_ref,
                ..
            } => {
                timeline.push(UiTimelineItem::Subagent {
                    seq,
                    child_session_id: *child_session_id,
                    lineage: lineage.clone(),
                    provider: provider.clone(),
                    model: model.clone(),
                    reasoning: reasoning.clone(),
                    seed: *seed,
                    context_ref: context_ref.clone(),
                    status: None,
                    usage: None,
                    duration: None,
                    diff_summary: None,
                    data_ref: None,
                });
            }
            SessionEvent::SubagentSettled {
                child_session_id,
                status,
                usage,
                duration,
                diff_summary,
                data_ref,
                ..
            } => {
                if let Some(UiTimelineItem::Subagent {
                    status: slot_status,
                    usage: slot_usage,
                    duration: slot_duration,
                    diff_summary: slot_diff,
                    data_ref: slot_data,
                    ..
                }) = timeline.iter_mut().rev().find(|item| {
                    matches!(
                        item,
                        UiTimelineItem::Subagent {
                            child_session_id: id,
                            status: None,
                            ..
                        } if id == child_session_id
                    )
                }) {
                    *slot_status = Some(*status);
                    *slot_usage = Some(*usage);
                    *slot_duration = Some(*duration);
                    *slot_diff = diff_summary.clone();
                    *slot_data = data_ref.clone();
                }
            }
            SessionEvent::Diagnostic(diagnostic) => {
                timeline.push(UiTimelineItem::Diagnostic {
                    seq,
                    diagnostic: diagnostic.clone(),
                });
            }
            _ => {}
        }
    }

    let mut failed_compactions: Vec<CompactionId> = Vec::new();
    for item in &timeline {
        if let UiTimelineItem::Compaction(card) = item {
            match card.status {
                UiCompactionStatus::Failed { .. } | UiCompactionStatus::Unclosed => {
                    failed_compactions.push(card.compaction_id);
                }
                UiCompactionStatus::Committed | UiCompactionStatus::Cancelled => {}
            }
        }
    }

    let status = if let Some(compaction_id) = open_compactions.last() {
        UiStatus::Compacting {
            compaction_id: *compaction_id,
        }
    } else if let Some(retrying) = retry_status {
        retrying
    } else if let Some(turn_id) = open_turn {
        UiStatus::TurnActive { turn_id }
    } else {
        UiStatus::Idle
    };

    let context = UiContextMeter {
        last_input_tokens: history.last_input_tokens,
        last_cached_input_tokens: history.last_cached_input_tokens,
        session_cache: history.session_cache,
        since_compaction_cache: history.since_compaction_cache,
        protected_user_seq: history.protected_user_seq,
        compactable: history.compactable_aggregate(),
        summaries: history.summary_aggregate(),
        memory: history.memory.clone(),
        images: history.images,
        active_reminder_tier: history.active_reminder_tier,
        chain_tip: history.chain_tip.clone(),
        chain_reset_needed: history.chain_reset_needed,
    };

    let route = latest_session_route(events);
    UiProjection {
        system_prompt,
        instructions,
        timeline,
        pending_approvals,
        context,
        status,
        active_turn: open_turn,
        open_compactions,
        failed_compactions,
        protected_user_seq: protected,
        route,
    }
}

// ---------------------------------------------------------------------------
// Sidebar session summary (line-1 header + tail scan)
// ---------------------------------------------------------------------------

/// Which participant produced the last visible message preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryMessageRole {
    /// A user message.
    User,
    /// An assistant message.
    Assistant,
}

/// Bounded preview of the last user or assistant message in a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummaryMessage {
    /// Event sequence number of the message.
    pub seq: Seq,
    /// Timestamp of the message event.
    pub ts: jiff::Timestamp,
    /// Which participant produced the message.
    pub role: SummaryMessageRole,
    /// One-line, bounded preview text.
    pub preview: String,
}

/// Sidebar metadata derived from the line-1 header and a tail scan of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// The host-generated session identifier from the header.
    pub session_id: harutal_core::ids::SessionId,
    /// The session workspace root from the header.
    pub workspace: PathBuf,
    /// The session creation timestamp from the header.
    pub created_at: jiff::Timestamp,
    /// The app version that created the session.
    pub app_version: String,
    /// Timestamp of the last valid event, or the creation timestamp when there are no events.
    pub updated_at: jiff::Timestamp,
    /// Sequence number of the last valid event, if any.
    pub last_seq: Option<Seq>,
    /// The automatic sidebar title seed: the first user message, falling back to the first
    /// assistant message when the session has no user message.
    pub last_message: Option<SessionSummaryMessage>,
    /// The latest user-supplied session title, when one is set.
    pub title: Option<String>,
    /// Whether the log has an open turn without `turn/end`.
    pub running: bool,
    /// Subagent lineage metadata when this session is a child of a root tree (ADR 0049).
    pub lineage: Option<harutal_core::subagent::SubagentLineage>,
}

/// Reads sidebar metadata for a session from line 1 and a bounded tail scan of the log.
///
/// The scan never writes the log. Trailing malformed bytes are tolerated (they are crash
/// artifacts). When the log is larger than the tail window, the reader also folds a bounded
/// prefix window to recover the first user message, missing turn state, and latest title event.
/// The prefix window stops as soon as the session opener is known, so the cost of a summary
/// stays bounded instead of scanning the whole log (which made every sidebar refresh linear in
/// session size).
///
/// # Errors
///
/// Returns a store error when the log cannot be opened or line 1 is not a valid header.
pub fn read_session_summary(log: &JsonlLog) -> Result<SessionSummary, StoreError> {
    let header = log.read_header()?;
    let require_checksum = header.checksum().is_some();
    let (tail_events, tail_starts_mid_file) = read_tail_events(log.path(), require_checksum)?;
    let mut updated_at = header.created_at;
    let mut last_seq: Option<Seq> = None;
    let mut first_user_message: Option<SessionSummaryMessage> = None;
    let mut first_assistant_message: Option<SessionSummaryMessage> = None;
    let mut turn_state: Option<bool> = None;
    let title_cache =
        SessionDir::new(log.path().parent().unwrap_or_else(|| Path::new("."))).read_title()?;
    let has_title_cache = title_cache.is_some();
    let mut title = title_cache.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    });
    let mut title_seq: Option<Seq> = None;
    for env in &tail_events {
        updated_at = env.ts;
        last_seq = Some(env.seq);
        fold_summary_event(
            env,
            has_title_cache,
            &mut first_user_message,
            &mut first_assistant_message,
            &mut turn_state,
            &mut title,
            &mut title_seq,
        );
    }
    if tail_starts_mid_file {
        let prefix = fold_prefix_events(
            log.path(),
            require_checksum,
            has_title_cache,
            turn_state.is_none(),
        );
        // The prefix starts at the beginning of the session, so its first message is the true
        // session opener even when the tail also contains messages.
        if prefix.first_user_message.is_some() {
            first_user_message = prefix.first_user_message;
        }
        if prefix.first_assistant_message.is_some() {
            first_assistant_message = prefix.first_assistant_message;
        }
        if turn_state.is_none() {
            turn_state = prefix.turn_state;
        }
        if prefix
            .title_seq
            .is_some_and(|prefix_seq| title_seq.is_none_or(|seq| prefix_seq > seq))
        {
            title = prefix.title;
        }
        if tail_events.is_empty()
            && let Some(last) = prefix.last_event
        {
            updated_at = last.ts;
            last_seq = Some(last.seq);
        }
    }
    let last_message = first_user_message.or(first_assistant_message);
    let lineage = header.lineage().cloned();
    Ok(SessionSummary {
        session_id: header.session_id,
        workspace: header.workspace,
        created_at: header.created_at,
        app_version: header.app_version,
        updated_at,
        last_seq,
        last_message,
        title,
        running: turn_state.unwrap_or(false),
        lineage,
    })
}

/// Folds one event into the sidebar summary fields (shared by the tail and prefix scans).
fn fold_summary_event(
    env: &EventEnvelope,
    has_title_cache: bool,
    first_user_message: &mut Option<SessionSummaryMessage>,
    first_assistant_message: &mut Option<SessionSummaryMessage>,
    turn_state: &mut Option<bool>,
    title: &mut Option<String>,
    title_seq: &mut Option<Seq>,
) {
    match &env.event {
        SessionEvent::UserMessage { content, .. } => {
            if first_user_message.is_none() {
                *first_user_message = Some(SessionSummaryMessage {
                    seq: env.seq,
                    ts: env.ts,
                    role: SummaryMessageRole::User,
                    preview: user_preview(content),
                });
            }
        }
        SessionEvent::AssistantMessage { content, .. } => {
            if first_assistant_message.is_none() {
                *first_assistant_message = Some(SessionSummaryMessage {
                    seq: env.seq,
                    ts: env.ts,
                    role: SummaryMessageRole::Assistant,
                    preview: assistant_preview(content),
                });
            }
        }
        SessionEvent::TurnStart { .. } => *turn_state = Some(true),
        SessionEvent::TurnEnd { .. } => *turn_state = Some(false),
        SessionEvent::SessionRenamed { title: event_title }
            if !has_title_cache && title_seq.is_none_or(|seq| env.seq > seq) =>
        {
            *title_seq = Some(env.seq);
            let trimmed = event_title.trim();
            *title = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        _ => {}
    }
}

/// Result of folding the bounded prefix window of a log larger than the tail window.
#[derive(Default)]
struct PrefixSummaryFold {
    first_user_message: Option<SessionSummaryMessage>,
    first_assistant_message: Option<SessionSummaryMessage>,
    turn_state: Option<bool>,
    title: Option<String>,
    title_seq: Option<Seq>,
    last_event: Option<EventEnvelope>,
}

/// Reads at most [`SIDEBAR_PREFIX_SCAN_BYTES`] from the start of the log and folds the sidebar
/// summary fields.
///
/// The scan stops as soon as the session opener and (when requested) the initial turn state are
/// known, so a long log costs a few parsed lines instead of a full replay. When the tail already
/// carried the turn state the scan also stops at the first user message; otherwise it reads the
/// whole bounded window to see the latest turn transition. Unparseable or partial lines inside
/// the window are skipped: the sidebar summary is best-effort metadata.
fn fold_prefix_events(
    path: &Path,
    require_checksum: bool,
    has_title_cache: bool,
    need_turn_state: bool,
) -> PrefixSummaryFold {
    let mut fold = PrefixSummaryFold::default();
    let Ok(file) = File::open(path) else {
        return fold;
    };
    let reader = BufReader::new(file.take(SIDEBAR_PREFIX_SCAN_BYTES));
    let mut lines = reader.split(b'\n');
    // Line 1 is the session header, which `read_header` already parsed.
    if lines.next().is_none() {
        return fold;
    }
    for line in lines {
        let Ok(line) = line else {
            break;
        };
        if line.is_empty() {
            continue;
        }
        let Ok(env) = crate::jsonl::parse_event_line(&line, require_checksum) else {
            continue;
        };
        let mut turn_state = fold.turn_state;
        fold_summary_event(
            &env,
            has_title_cache,
            &mut fold.first_user_message,
            &mut fold.first_assistant_message,
            &mut turn_state,
            &mut fold.title,
            &mut fold.title_seq,
        );
        fold.turn_state = turn_state;
        fold.last_event = Some(env);
        let opener_known = fold.first_user_message.is_some();
        if opener_known && !need_turn_state {
            break;
        }
    }
    fold
}

pub(super) fn read_tail_events(
    path: &Path,
    require_checksum: bool,
) -> Result<(Vec<EventEnvelope>, bool), StoreError> {
    let mut file = File::open(path).map_err(|source| StoreError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let length = file
        .metadata()
        .map_err(|source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    let tail_len = length.min(SIDEBAR_TAIL_SCAN_BYTES);
    let start = length - tail_len;
    file.seek(SeekFrom::Start(start))
        .map_err(|source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut bytes = vec![0u8; usize::try_from(tail_len).unwrap_or(0)];
    file.read_exact(&mut bytes)
        .map_err(|source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut events = Vec::new();
    let mut lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    // A tail that starts mid-file begins with a partial line; drop it.
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    // The final piece is either empty (file ends with newline) or an unterminated trailing
    // fragment; both are ignored as event lines.
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Ok(env) = crate::jsonl::parse_event_line(line, require_checksum) {
            events.push(env);
        }
    }
    Ok((events, start > 0))
}

pub(super) fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn bound_preview(text: &str) -> String {
    let collapsed = collapse_whitespace(text);
    if collapsed.chars().count() <= SIDEBAR_PREVIEW_CHARS {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(SIDEBAR_PREVIEW_CHARS).collect();
    out.push('…');
    out
}

pub(super) fn user_preview(content: &[UserContentPart]) -> String {
    let mut text = String::new();
    let mut images = 0usize;
    for part in content {
        match part {
            UserContentPart::Text { text: part_text } => {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(part_text);
            }
            UserContentPart::Image(_) => images += 1,
        }
    }
    if text.trim().is_empty() && images > 0 {
        return format!("[{images} image(s)]");
    }
    if images > 0 {
        text.push_str(&format!(" [{images} image(s)]"));
    }
    bound_preview(&text)
}

pub(super) fn assistant_preview(content: &[AssistantPart]) -> String {
    let mut text = String::new();
    for part in content {
        if let AssistantPart::Text { text: part_text } = part {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(part_text);
        }
    }
    if text.trim().is_empty() {
        return "[reasoning]".to_owned();
    }
    bound_preview(&text)
}
