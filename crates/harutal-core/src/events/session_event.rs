//! The tagged session event payload enum and its wire conversion.

use super::wire::*;
use super::*;

/// Every v1 session event payload, tagged by its wire event type.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// The rendered system prompt changed (`system/message`).
    SystemMessage {
        /// The rendered system prompt text.
        text: String,
        /// The SHA-256 digest of `text`.
        sha256: Sha256Digest,
    },
    /// The pinned `AGENTS.md` chain changed (`instructions/snapshot`).
    InstructionsSnapshot {
        /// The SHA-256 digest of the rendered instructions text.
        sha256: Sha256Digest,
        /// The files that contributed to the snapshot, in load order.
        files: Vec<PathBuf>,
        /// The rendered instructions text.
        text: String,
    },
    /// A turn started (`turn/start`).
    TurnStart {
        /// The host-generated turn identifier.
        turn_id: TurnId,
    },
    /// A turn ended (`turn/end`).
    TurnEnd {
        /// The host-generated turn identifier.
        turn_id: TurnId,
        /// Why the turn ended.
        reason: TurnEndReason,
    },
    /// The user renamed the session (`session/renamed`).
    ///
    /// An empty title clears the custom name and restores the derived preview/workspace title.
    SessionRenamed {
        /// The user-supplied session title.
        title: String,
    },
    /// A user message was appended (`user/message`).
    UserMessage {
        /// The turn that owns this message.
        turn_id: TurnId,
        /// The user content parts, including image metadata references.
        content: Vec<UserContentPart>,
    },
    /// A completed assistant message was appended (`assistant/message`).
    AssistantMessage {
        /// The turn that owns this message.
        turn_id: TurnId,
        /// The step that produced this message.
        step_id: StepId,
        /// The completed text and reasoning parts.
        content: Vec<AssistantPart>,
        /// Opaque non-tool-call provider items anchored to this message.
        provider_items: Vec<ProviderItem>,
        /// The provider finish reason when one was reported.
        finish_reason: Option<FinishReason>,
    },
    /// A provider request header was recorded (`request/header`).
    RequestHeader {
        /// The host-generated request identifier.
        request_id: RequestId,
        /// The turn that owns this request.
        turn_id: TurnId,
        /// The step that owns this request.
        step_id: StepId,
        /// The provider origin identity for this request.
        origin: OriginIdentity,
        /// The wire protocol and stateful chain selection.
        protocol: RequestProtocol,
        /// The configured reasoning effort level when one applies.
        reasoning: Option<ReasoningLevel>,
        /// The prompt-cache routing key sent with this request, when the provider opts in
        /// (ADR 0033).
        prompt_cache_key: Option<PromptCacheKey>,
    },
    /// The provider/model used for a request differed from the previous request in this
    /// session (`model/switch`).
    ///
    /// Appended immediately before `request/header` only when a request is actually made, so
    /// editing settings or switching back and forth without sending a request records nothing,
    /// while a request that later fails still records the switch.
    ModelSwitch {
        /// The host-generated request identifier for the request using the new model.
        request_id: RequestId,
        /// The turn that owns this request.
        turn_id: TurnId,
        /// The step that owns this request.
        step_id: StepId,
        /// The provider used by the previous request in this session.
        from_provider: ProviderId,
        /// The model used by the previous request in this session.
        from_model: ModelId,
        /// The provider used by this request.
        to_provider: ProviderId,
        /// The model used by this request.
        to_model: ModelId,
    },
    /// One provider attempt was started (`request/attempt`).
    RequestAttempt {
        /// The host-generated request identifier.
        request_id: RequestId,
        /// The 1-based attempt number.
        attempt: NonZeroU32,
        /// The maximum number of attempts configured for this request.
        max_attempts: NonZeroU32,
        /// The provider identifier for this attempt.
        provider: ProviderId,
        /// The model identifier for this attempt.
        model: ModelId,
        /// The API protocol for this attempt.
        api: ApiProtocol,
        /// The configured reasoning effort level when one applies.
        reasoning: Option<ReasoningLevel>,
    },
    /// A retryable provider failure scheduled another attempt (`request/retry`).
    RequestRetry {
        /// The host-generated request identifier.
        request_id: RequestId,
        /// The 1-based attempt number that failed.
        attempt: NonZeroU32,
        /// The maximum number of attempts configured for this request.
        max_attempts: NonZeroU32,
        /// The backoff delay before the next attempt.
        delay: Duration,
        /// The sanitized provider error summary.
        error: ProviderErrorSummary,
    },
    /// A request failed after all attempts (`request/failed`).
    RequestFailed {
        /// The host-generated request identifier.
        request_id: RequestId,
        /// The turn that owns this request.
        turn_id: TurnId,
        /// The step that owns this request.
        step_id: StepId,
        /// The number of attempts made.
        attempts: NonZeroU32,
        /// The sanitized provider error summary.
        error: ProviderErrorSummary,
    },
    /// Exact provider-reported token usage (`usage`).
    Usage {
        /// The host-generated request identifier.
        request_id: RequestId,
        /// The 1-based attempt number that reported this usage.
        attempt: NonZeroU32,
        /// Exact provider-reported input token count.
        input_tokens: u64,
        /// Exact provider-reported output token count.
        output_tokens: u64,
        /// Exact provider-reported reasoning token count when reported.
        reasoning_tokens: Option<u64>,
        /// Exact provider-reported cached input token count when reported.
        cached_input_tokens: Option<u64>,
    },
    /// A stateful Responses chain advanced (`response/chain`).
    ResponseChain {
        /// The host-generated chain identifier.
        chain_id: ChainId,
        /// The provider-issued response identifier that is now the chain tip.
        response_id: ResponseId,
        /// The provider identifier bound to this chain.
        provider: ProviderId,
        /// The model identifier bound to this chain.
        model: ModelId,
        /// The API protocol bound to this chain.
        api: ApiProtocol,
        /// The host-generated request identifier that produced the response.
        request_id: RequestId,
    },
    /// A stateful Responses chain was reset (`response/chain-reset`).
    ResponseChainReset {
        /// Why the chain was reset.
        reason: ChainResetReason,
        /// The previous chain tip, when one existed.
        previous_response_id: Option<ResponseId>,
    },
    /// A tool call started (`tool/call`).
    ToolCall {
        /// The provider-issued call identifier.
        call_id: CallId,
        /// The turn that owns this call.
        turn_id: TurnId,
        /// The step that owns this call.
        step_id: StepId,
        /// The outer or nested tool call payload.
        payload: ToolCallPayload,
    },
    /// A tool call settled (`tool/result`).
    ToolResult {
        /// The provider-issued call identifier.
        call_id: CallId,
        /// The typed success or failure outcome.
        outcome: ToolOutcome,
        /// How long the call took.
        duration: Duration,
    },
    /// A Python program started (`program/start`).
    ProgramStart {
        /// The outer `run_code` call identifier.
        call_id: CallId,
        /// The Python source code.
        code: String,
        /// The effective timeout for the program.
        timeout: Duration,
    },
    /// A program output chunk was recorded (`program/output`).
    ProgramOutput {
        /// The outer `run_code` call identifier.
        call_id: CallId,
        /// The stream that produced the chunk.
        stream: OutputStream,
        /// The coalesced chunk text.
        text: String,
    },
    /// A Python program ended (`program/end`).
    ProgramEnd {
        /// The outer `run_code` call identifier.
        call_id: CallId,
        /// The typed program outcome.
        outcome: ProgramOutcome,
        /// How long the program ran.
        duration: Duration,
    },
    /// Persistent worker state was lost (`runtime/reset`).
    RuntimeReset {
        /// Why worker state was lost.
        reason: ResetReason,
    },
    /// A top-level step completed as a compactable block (`block/completed`).
    BlockCompleted {
        /// The 0-based sequential block identifier.
        block_id: BlockId,
        /// The first event sequence number in the block.
        first_seq: Seq,
        /// The last event sequence number in the block.
        last_seq: Seq,
        /// The exact projected character count at completion.
        chars: u64,
        /// The number of outer tool results in the block.
        tool_results: u32,
        /// Nested host tool invocation counts by canonical tool name.
        tools: BTreeMap<ToolName, u32>,
        /// A bounded one-line preview of the block.
        preview: String,
    },
    /// A host tool approval was requested (`approval/requested`).
    ApprovalRequested {
        /// The host-generated approval identifier.
        approval_id: ApprovalId,
        /// The nested host tool call identifier awaiting approval.
        call_id: CallId,
        /// The typed host tool invocation awaiting approval.
        call: HostToolCall,
        /// The exact session grant key this approval would create.
        grant_key: SessionGrantKey,
        /// An optional human-readable reason for the approval request.
        reason: Option<String>,
    },
    /// A host tool approval was decided (`approval/decided`).
    ApprovalDecided {
        /// The host-generated approval identifier.
        approval_id: ApprovalId,
        /// The decision reached.
        decision: ApprovalDecision,
        /// Who made the decision.
        decided_by: ApprovalActor,
    },
    /// A compaction reminder was logged (`compaction/reminder`).
    CompactionReminder {
        /// The reminder tier that was due.
        tier: ReminderTier,
        /// The reminder text delivered to the model.
        message: String,
        /// Exact provider-reported input tokens that triggered the reminder.
        input_tokens: u64,
        /// The effective input budget `E` used to evaluate thresholds.
        effective_input_tokens: u64,
        /// Projected user-message image counts and bytes.
        images: ImageAggregate,
        /// Aggregate live-block compactable span, count, characters, and tool results.
        compactable: CompactableAggregate,
        /// Aggregate live-summary count and characters.
        summaries: SummaryAggregate,
    },
    /// A compaction transaction started (`compaction/start`).
    CompactionStart {
        /// The host-generated compaction identifier.
        compaction_id: CompactionId,
        /// What started the transaction.
        trigger: CompactionTrigger,
    },
    /// A compaction replaced one targeted event (`compaction/prune`).
    CompactionPrune {
        /// The host-generated compaction identifier.
        compaction_id: CompactionId,
        /// The target event sequence number.
        target_seq: Seq,
        /// The replacement action applied to the target.
        action: PruneAction,
    },
    /// A compaction folded a block range into a summary (`compaction/summary`).
    CompactionSummary {
        /// The host-generated compaction identifier.
        compaction_id: CompactionId,
        /// The required inclusive original block range covered by the summary.
        block_range: BlockRange,
        /// The sequence number at which the summary is anchored in projection.
        anchor_seq: Seq,
        /// The closure of event sequence numbers shadowed by the summary.
        shadowed_seqs: Vec<Seq>,
        /// The summary text.
        text: String,
        /// The exact Unicode character count of `text`.
        chars: u64,
        /// The exact number of characters freed, when recorded.
        chars_freed: Option<u64>,
        /// The model that wrote the summary, when model-written.
        model: Option<ModelId>,
    },
    /// An enforcement-tier step ended without a valid compaction (`compaction/violation`).
    CompactionViolation {
        /// The step that ended without a valid compaction.
        step_id: StepId,
        /// Why the step was recorded as a violation.
        reason: ViolationReason,
    },
    /// A compaction transaction ended (`compaction/end`).
    CompactionEnd {
        /// The host-generated compaction identifier.
        compaction_id: CompactionId,
        /// The transaction outcome.
        status: CompactionStatus,
    },
    /// A segment-start checkpoint carrying the live events needed to reconstruct context
    /// (`context/checkpoint`). Embedded events are not top-level log records.
    ContextCheckpoint {
        /// The last top-level event sequence covered by the embedded live events.
        source_seq: Seq,
        /// Live events sufficient to reconstruct the current projected context.
        events: Vec<EventEnvelope>,
    },
    /// A typed diagnostic record (`diagnostic/error` or `diagnostic/warning`).
    Diagnostic(SessionDiagnostic),
    /// An event type this app does not understand, preserved verbatim.
    Unknown {
        /// The wire event type string.
        event_type: String,
        /// The raw event data payload.
        data: Value,
    },
}

impl SessionEvent {
    /// Returns the wire event type string such as `turn/start`.
    #[must_use]
    pub fn event_type(&self) -> &str {
        match self {
            Self::SystemMessage { .. } => "system/message",
            Self::InstructionsSnapshot { .. } => "instructions/snapshot",
            Self::TurnStart { .. } => "turn/start",
            Self::TurnEnd { .. } => "turn/end",
            Self::SessionRenamed { .. } => "session/renamed",
            Self::UserMessage { .. } => "user/message",
            Self::AssistantMessage { .. } => "assistant/message",
            Self::RequestHeader { .. } => "request/header",
            Self::ModelSwitch { .. } => "model/switch",
            Self::RequestAttempt { .. } => "request/attempt",
            Self::RequestRetry { .. } => "request/retry",
            Self::RequestFailed { .. } => "request/failed",
            Self::Usage { .. } => "usage",
            Self::ResponseChain { .. } => "response/chain",
            Self::ResponseChainReset { .. } => "response/chain-reset",
            Self::ToolCall { .. } => "tool/call",
            Self::ToolResult { .. } => "tool/result",
            Self::ProgramStart { .. } => "program/start",
            Self::ProgramOutput { .. } => "program/output",
            Self::ProgramEnd { .. } => "program/end",
            Self::RuntimeReset { .. } => "runtime/reset",
            Self::BlockCompleted { .. } => "block/completed",
            Self::ApprovalRequested { .. } => "approval/requested",
            Self::ApprovalDecided { .. } => "approval/decided",
            Self::CompactionReminder { .. } => "compaction/reminder",
            Self::CompactionStart { .. } => "compaction/start",
            Self::CompactionPrune { .. } => "compaction/prune",
            Self::CompactionSummary { .. } => "compaction/summary",
            Self::CompactionViolation { .. } => "compaction/violation",
            Self::CompactionEnd { .. } => "compaction/end",
            Self::ContextCheckpoint { .. } => "context/checkpoint",
            Self::Diagnostic(diagnostic) => diagnostic.event_type(),
            Self::Unknown { event_type, .. } => event_type.as_str(),
        }
    }

    pub(super) fn data_value(&self) -> Result<Value, serde_json::Error> {
        let data = match self {
            Self::SystemMessage { text, sha256 } => {
                payload_map!("text" => text, "sha256" => sha256)
            }
            Self::InstructionsSnapshot {
                sha256,
                files,
                text,
            } => {
                payload_map!("sha256" => sha256, "files" => files, "text" => text)
            }
            Self::TurnStart { turn_id } => payload_map!("turn_id" => turn_id),
            Self::TurnEnd { turn_id, reason } => {
                payload_map!("turn_id" => turn_id, "reason" => reason)
            }
            Self::SessionRenamed { title } => payload_map!("title" => title),
            Self::UserMessage { turn_id, content } => {
                payload_map!("turn_id" => turn_id, "content" => content)
            }
            Self::AssistantMessage {
                turn_id,
                step_id,
                content,
                provider_items,
                finish_reason,
            } => {
                let mut data = payload_map!(
                    "turn_id" => turn_id,
                    "step_id" => step_id,
                    "content" => content,
                    "provider_items" => provider_items,
                );
                insert_opt(&mut data, "finish_reason", finish_reason)?;
                data
            }
            Self::RequestHeader {
                request_id,
                turn_id,
                step_id,
                origin,
                protocol,
                reasoning,
                prompt_cache_key,
            } => {
                let mut data = payload_map!(
                    "request_id" => request_id,
                    "turn_id" => turn_id,
                    "step_id" => step_id,
                    "origin" => origin,
                    "protocol" => protocol,
                );
                insert_opt(&mut data, "reasoning", reasoning)?;
                insert_opt(&mut data, "prompt_cache_key", prompt_cache_key)?;
                data
            }
            Self::ModelSwitch {
                request_id,
                turn_id,
                step_id,
                from_provider,
                from_model,
                to_provider,
                to_model,
            } => payload_map!(
                "request_id" => request_id,
                "turn_id" => turn_id,
                "step_id" => step_id,
                "from_provider" => from_provider,
                "from_model" => from_model,
                "to_provider" => to_provider,
                "to_model" => to_model,
            ),
            Self::RequestAttempt {
                request_id,
                attempt,
                max_attempts,
                provider,
                model,
                api,
                reasoning,
            } => {
                let mut data = payload_map!(
                    "request_id" => request_id,
                    "attempt" => attempt,
                    "max_attempts" => max_attempts,
                    "provider" => provider,
                    "model" => model,
                    "api" => api,
                );
                insert_opt(&mut data, "reasoning", reasoning)?;
                data
            }
            Self::RequestRetry {
                request_id,
                attempt,
                max_attempts,
                delay,
                error,
            } => payload_map!(
                "request_id" => request_id,
                "attempt" => attempt,
                "max_attempts" => max_attempts,
                "delay_ms" => DurationMillis(delay),
                "error" => error,
            ),
            Self::RequestFailed {
                request_id,
                turn_id,
                step_id,
                attempts,
                error,
            } => payload_map!(
                "request_id" => request_id,
                "turn_id" => turn_id,
                "step_id" => step_id,
                "attempts" => attempts,
                "error" => error,
            ),
            Self::Usage {
                request_id,
                attempt,
                input_tokens,
                output_tokens,
                reasoning_tokens,
                cached_input_tokens,
            } => {
                let mut data = payload_map!(
                    "request_id" => request_id,
                    "attempt" => attempt,
                    "input_tokens" => input_tokens,
                    "output_tokens" => output_tokens,
                );
                insert_opt(&mut data, "reasoning_tokens", reasoning_tokens)?;
                insert_opt(&mut data, "cached_input_tokens", cached_input_tokens)?;
                data
            }
            Self::ResponseChain {
                chain_id,
                response_id,
                provider,
                model,
                api,
                request_id,
            } => payload_map!(
                "chain_id" => chain_id,
                "response_id" => response_id,
                "provider" => provider,
                "model" => model,
                "api" => api,
                "request_id" => request_id,
            ),
            Self::ResponseChainReset {
                reason,
                previous_response_id,
            } => {
                let mut data = payload_map!("reason" => reason);
                insert_opt(&mut data, "previous_response_id", previous_response_id)?;
                data
            }
            Self::ToolCall {
                call_id,
                turn_id,
                step_id,
                payload,
            } => payload_map!(
                "call_id" => call_id,
                "turn_id" => turn_id,
                "step_id" => step_id,
                "payload" => payload,
            ),
            Self::ToolResult {
                call_id,
                outcome,
                duration,
            } => payload_map!(
                "call_id" => call_id,
                "outcome" => outcome,
                "duration_ms" => DurationMillis(duration),
            ),
            Self::ProgramStart {
                call_id,
                code,
                timeout,
            } => payload_map!(
                "call_id" => call_id,
                "code" => code,
                "timeout_ms" => DurationMillis(timeout),
            ),
            Self::ProgramOutput {
                call_id,
                stream,
                text,
            } => payload_map!(
                "call_id" => call_id,
                "stream" => stream,
                "text" => text,
            ),
            Self::ProgramEnd {
                call_id,
                outcome,
                duration,
            } => payload_map!(
                "call_id" => call_id,
                "outcome" => outcome,
                "duration_ms" => DurationMillis(duration),
            ),
            Self::RuntimeReset { reason } => payload_map!("reason" => reason),
            Self::BlockCompleted {
                block_id,
                first_seq,
                last_seq,
                chars,
                tool_results,
                tools,
                preview,
            } => payload_map!(
                "block_id" => block_id,
                "first_seq" => first_seq,
                "last_seq" => last_seq,
                "chars" => chars,
                "tool_results" => tool_results,
                "tools" => tools,
                "preview" => preview,
            ),
            Self::ApprovalRequested {
                approval_id,
                call_id,
                call,
                grant_key,
                reason,
            } => {
                let mut data = payload_map!(
                    "approval_id" => approval_id,
                    "call_id" => call_id,
                    "call" => call,
                    "grant_key" => grant_key,
                );
                insert_opt(&mut data, "reason", reason)?;
                data
            }
            Self::ApprovalDecided {
                approval_id,
                decision,
                decided_by,
            } => payload_map!(
                "approval_id" => approval_id,
                "decision" => decision,
                "decided_by" => decided_by,
            ),
            Self::CompactionReminder {
                tier,
                message,
                input_tokens,
                effective_input_tokens,
                images,
                compactable,
                summaries,
            } => payload_map!(
                "tier" => tier,
                "message" => message,
                "input_tokens" => input_tokens,
                "effective_input_tokens" => effective_input_tokens,
                "images" => images,
                "compactable" => compactable,
                "summaries" => summaries,
            ),
            Self::CompactionStart {
                compaction_id,
                trigger,
            } => payload_map!(
                "compaction_id" => compaction_id,
                "trigger" => trigger,
            ),
            Self::CompactionPrune {
                compaction_id,
                target_seq,
                action,
            } => payload_map!(
                "compaction_id" => compaction_id,
                "target_seq" => target_seq,
                "action" => action,
            ),
            Self::CompactionSummary {
                compaction_id,
                block_range,
                anchor_seq,
                shadowed_seqs,
                text,
                chars,
                chars_freed,
                model,
            } => {
                let mut data = payload_map!(
                    "compaction_id" => compaction_id,
                    "block_range" => block_range,
                    "anchor_seq" => anchor_seq,
                    "shadowed_seqs" => shadowed_seqs,
                    "text" => text,
                    "chars" => chars,
                );
                insert_opt(&mut data, "chars_freed", chars_freed)?;
                insert_opt(&mut data, "model", model)?;
                data
            }
            Self::CompactionViolation { step_id, reason } => payload_map!(
                "step_id" => step_id,
                "reason" => reason,
            ),
            Self::CompactionEnd {
                compaction_id,
                status,
            } => {
                let mut data = payload_map!("compaction_id" => compaction_id);
                if let Value::Object(status_map) = serde_json::to_value(status)?
                    && let Value::Object(map) = &mut data
                {
                    map.extend(status_map);
                }
                data
            }
            Self::ContextCheckpoint { source_seq, events } => {
                payload_map!("source_seq" => source_seq, "events" => events)
            }
            Self::Diagnostic(diagnostic) => match diagnostic {
                SessionDiagnostic::Error(error) => serde_json::to_value(error)?,
                SessionDiagnostic::Warning(warning) => serde_json::to_value(warning)?,
            },
            Self::Unknown { data, .. } => data.clone(),
        };
        Ok(data)
    }

    pub(super) fn from_wire(
        event_type: &str,
        data: Value,
    ) -> Result<(Self, BTreeMap<String, Value>), serde_json::Error> {
        let event = match event_type {
            "system/message" => {
                let payload: payload::SystemMessage = decode_payload(&data)?;
                Self::SystemMessage {
                    text: payload.text,
                    sha256: payload.sha256,
                }
            }
            "instructions/snapshot" => {
                let payload: payload::InstructionsSnapshot = decode_payload(&data)?;
                Self::InstructionsSnapshot {
                    sha256: payload.sha256,
                    files: payload.files,
                    text: payload.text,
                }
            }
            "turn/start" => {
                let payload: payload::TurnStart = decode_payload(&data)?;
                Self::TurnStart {
                    turn_id: payload.turn_id,
                }
            }
            "turn/end" => {
                let payload: payload::TurnEnd = decode_payload(&data)?;
                Self::TurnEnd {
                    turn_id: payload.turn_id,
                    reason: payload.reason,
                }
            }
            "session/renamed" => {
                let payload: payload::SessionRenamed = decode_payload(&data)?;
                Self::SessionRenamed {
                    title: payload.title,
                }
            }
            "user/message" => {
                let payload: payload::UserMessage = decode_payload(&data)?;
                Self::UserMessage {
                    turn_id: payload.turn_id,
                    content: payload.content,
                }
            }
            "assistant/message" => {
                let payload: payload::AssistantMessage = decode_payload(&data)?;
                Self::AssistantMessage {
                    turn_id: payload.turn_id,
                    step_id: payload.step_id,
                    content: payload.content,
                    provider_items: payload.provider_items,
                    finish_reason: payload.finish_reason,
                }
            }
            "request/header" => {
                let payload: payload::RequestHeader = decode_payload(&data)?;
                Self::RequestHeader {
                    request_id: payload.request_id,
                    turn_id: payload.turn_id,
                    step_id: payload.step_id,
                    origin: payload.origin,
                    protocol: payload.protocol,
                    reasoning: payload.reasoning,
                    prompt_cache_key: payload.prompt_cache_key,
                }
            }
            "model/switch" => {
                let payload: payload::ModelSwitch = decode_payload(&data)?;
                Self::ModelSwitch {
                    request_id: payload.request_id,
                    turn_id: payload.turn_id,
                    step_id: payload.step_id,
                    from_provider: payload.from_provider,
                    from_model: payload.from_model,
                    to_provider: payload.to_provider,
                    to_model: payload.to_model,
                }
            }
            "request/attempt" => {
                let payload: payload::RequestAttempt = decode_payload(&data)?;
                Self::RequestAttempt {
                    request_id: payload.request_id,
                    attempt: payload.attempt,
                    max_attempts: payload.max_attempts,
                    provider: payload.provider,
                    model: payload.model,
                    api: payload.api,
                    reasoning: payload.reasoning,
                }
            }
            "request/retry" => {
                let payload: payload::RequestRetry = decode_payload(&data)?;
                Self::RequestRetry {
                    request_id: payload.request_id,
                    attempt: payload.attempt,
                    max_attempts: payload.max_attempts,
                    delay: payload.delay,
                    error: payload.error,
                }
            }
            "request/failed" => {
                let payload: payload::RequestFailed = decode_payload(&data)?;
                Self::RequestFailed {
                    request_id: payload.request_id,
                    turn_id: payload.turn_id,
                    step_id: payload.step_id,
                    attempts: payload.attempts,
                    error: payload.error,
                }
            }
            "usage" => {
                let payload: payload::Usage = decode_payload(&data)?;
                Self::Usage {
                    request_id: payload.request_id,
                    attempt: payload.attempt,
                    input_tokens: payload.input_tokens,
                    output_tokens: payload.output_tokens,
                    reasoning_tokens: payload.reasoning_tokens,
                    cached_input_tokens: payload.cached_input_tokens,
                }
            }
            "response/chain" => {
                let payload: payload::ResponseChain = decode_payload(&data)?;
                Self::ResponseChain {
                    chain_id: payload.chain_id,
                    response_id: payload.response_id,
                    provider: payload.provider,
                    model: payload.model,
                    api: payload.api,
                    request_id: payload.request_id,
                }
            }
            "response/chain-reset" => {
                let payload: payload::ResponseChainReset = decode_payload(&data)?;
                Self::ResponseChainReset {
                    reason: payload.reason,
                    previous_response_id: payload.previous_response_id,
                }
            }
            "tool/call" => {
                let payload: payload::ToolCall = decode_payload(&data)?;
                Self::ToolCall {
                    call_id: payload.call_id,
                    turn_id: payload.turn_id,
                    step_id: payload.step_id,
                    payload: payload.payload,
                }
            }
            "tool/result" => {
                let payload: payload::ToolResult = decode_payload(&data)?;
                Self::ToolResult {
                    call_id: payload.call_id,
                    outcome: payload.outcome,
                    duration: payload.duration,
                }
            }
            "program/start" => {
                let payload: payload::ProgramStart = decode_payload(&data)?;
                Self::ProgramStart {
                    call_id: payload.call_id,
                    code: payload.code,
                    timeout: payload.timeout,
                }
            }
            "program/output" => {
                let payload: payload::ProgramOutput = decode_payload(&data)?;
                Self::ProgramOutput {
                    call_id: payload.call_id,
                    stream: payload.stream,
                    text: payload.text,
                }
            }
            "program/end" => {
                let payload: payload::ProgramEnd = decode_payload(&data)?;
                Self::ProgramEnd {
                    call_id: payload.call_id,
                    outcome: payload.outcome,
                    duration: payload.duration,
                }
            }
            "runtime/reset" => {
                let payload: payload::RuntimeReset = decode_payload(&data)?;
                Self::RuntimeReset {
                    reason: payload.reason,
                }
            }
            "block/completed" => {
                let payload: payload::BlockCompleted = decode_payload(&data)?;
                Self::BlockCompleted {
                    block_id: payload.block_id,
                    first_seq: payload.first_seq,
                    last_seq: payload.last_seq,
                    chars: payload.chars,
                    tool_results: payload.tool_results,
                    tools: payload.tools,
                    preview: payload.preview,
                }
            }
            "approval/requested" => {
                let payload: payload::ApprovalRequested = decode_payload(&data)?;
                Self::ApprovalRequested {
                    approval_id: payload.approval_id,
                    call_id: payload.call_id,
                    call: payload.call,
                    grant_key: payload.grant_key,
                    reason: payload.reason,
                }
            }
            "approval/decided" => {
                let payload: payload::ApprovalDecided = decode_payload(&data)?;
                Self::ApprovalDecided {
                    approval_id: payload.approval_id,
                    decision: payload.decision,
                    decided_by: payload.decided_by,
                }
            }
            "compaction/reminder" => {
                let payload: payload::CompactionReminder = decode_payload(&data)?;
                Self::CompactionReminder {
                    tier: payload.tier,
                    message: payload.message,
                    input_tokens: payload.input_tokens,
                    effective_input_tokens: payload.effective_input_tokens,
                    images: payload.images,
                    compactable: payload.compactable,
                    summaries: payload.summaries,
                }
            }
            "compaction/start" => {
                let payload: payload::CompactionStart = decode_payload(&data)?;
                Self::CompactionStart {
                    compaction_id: payload.compaction_id,
                    trigger: payload.trigger,
                }
            }
            "compaction/prune" => {
                let payload: payload::CompactionPrune = decode_payload(&data)?;
                Self::CompactionPrune {
                    compaction_id: payload.compaction_id,
                    target_seq: payload.target_seq,
                    action: payload.action,
                }
            }
            "compaction/summary" => {
                let payload: payload::CompactionSummary = decode_payload(&data)?;
                Self::CompactionSummary {
                    compaction_id: payload.compaction_id,
                    block_range: payload.block_range,
                    anchor_seq: payload.anchor_seq,
                    shadowed_seqs: payload.shadowed_seqs,
                    text: payload.text,
                    chars: payload.chars,
                    chars_freed: payload.chars_freed,
                    model: payload.model,
                }
            }
            "compaction/violation" => {
                let payload: payload::CompactionViolation = decode_payload(&data)?;
                Self::CompactionViolation {
                    step_id: payload.step_id,
                    reason: payload.reason,
                }
            }
            "compaction/end" => {
                let object = data
                    .as_object()
                    .ok_or_else(|| invalid_data("compaction/end data must be an object"))?;
                let compaction_id_value = object
                    .get("compaction_id")
                    .ok_or_else(|| de::Error::missing_field("compaction_id"))?;
                let compaction_id: CompactionId = decode_payload(compaction_id_value)?;
                let status = match object.get("status").and_then(Value::as_str) {
                    Some("ok") => CompactionStatus::Ok,
                    Some("cancelled") => CompactionStatus::Cancelled,
                    Some("failed") => {
                        let error_value = object
                            .get("error")
                            .ok_or_else(|| de::Error::missing_field("error"))?;
                        let error: String = decode_payload(error_value)?;
                        CompactionStatus::Failed { error }
                    }
                    Some(other) => {
                        return Err(invalid_data(format!("unknown compaction status `{other}`")));
                    }
                    None => return Err(de::Error::missing_field("status")),
                };
                Self::CompactionEnd {
                    compaction_id,
                    status,
                }
            }
            "context/checkpoint" => {
                let payload: payload::ContextCheckpoint = decode_payload(&data)?;
                Self::ContextCheckpoint {
                    source_seq: payload.source_seq,
                    events: payload.events,
                }
            }
            "diagnostic/error" => {
                let diagnostic = decode_payload(&data)?;
                Self::Diagnostic(SessionDiagnostic::Error(diagnostic))
            }
            "diagnostic/warning" => {
                let diagnostic = decode_payload(&data)?;
                Self::Diagnostic(SessionDiagnostic::Warning(diagnostic))
            }
            _ => {
                return Ok((
                    Self::Unknown {
                        event_type: event_type.to_owned(),
                        data,
                    },
                    BTreeMap::new(),
                ));
            }
        };
        let known = serde_json::to_value(&event)?;
        let known_keys: BTreeSet<&str> = known
            .get("data")
            .and_then(Value::as_object)
            .map(|map| map.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let extras = match &data {
            Value::Object(map) => map
                .iter()
                .filter(|(key, _)| !known_keys.contains(key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            _ => BTreeMap::new(),
        };
        Ok((event, extras))
    }
}
