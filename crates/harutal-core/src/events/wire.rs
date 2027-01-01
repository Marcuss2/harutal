//! Session event wire serialization, payload structs, and decode helpers.

use super::*;

impl Serialize for SessionEvent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut out = serializer.serialize_map(Some(2))?;
        out.serialize_entry("type", self.event_type())?;
        let data = self.data_value().map_err(serde::ser::Error::custom)?;
        out.serialize_entry("data", &data)?;
        out.end()
    }
}

pub(super) fn decode_payload<'de, T>(data: &'de Value) -> Result<T, serde_json::Error>
where
    T: Deserialize<'de>,
{
    T::deserialize(data)
}

pub(super) fn invalid_data(message: impl Into<String>) -> serde_json::Error {
    de::Error::custom(message.into())
}

pub(super) fn insert_opt<T>(
    value: &mut Value,
    key: &str,
    field: &Option<T>,
) -> Result<(), serde_json::Error>
where
    T: Serialize,
{
    if let Some(inner) = field
        && let Value::Object(map) = value
    {
        map.insert(key.to_owned(), serde_json::to_value(inner)?);
    }
    Ok(())
}

pub(super) mod payload {
    use super::*;

    #[derive(Deserialize)]
    pub(crate) struct SystemMessage {
        pub(crate) text: String,
        pub(crate) sha256: Sha256Digest,
    }

    #[derive(Deserialize)]
    pub(crate) struct InstructionsSnapshot {
        pub(crate) sha256: Sha256Digest,
        pub(crate) files: Vec<PathBuf>,
        pub(crate) text: String,
    }

    #[derive(Deserialize)]
    pub(crate) struct TurnStart {
        pub(crate) turn_id: TurnId,
    }

    #[derive(Deserialize)]
    pub(crate) struct TurnEnd {
        pub(crate) turn_id: TurnId,
        pub(crate) reason: TurnEndReason,
    }

    #[derive(Deserialize)]
    pub(crate) struct SessionRenamed {
        pub(crate) title: String,
    }

    #[derive(Deserialize)]
    pub(crate) struct UserMessage {
        pub(crate) turn_id: TurnId,
        pub(crate) content: Vec<UserContentPart>,
    }

    #[derive(Deserialize)]
    pub(crate) struct SourceReattach {
        pub(crate) source: UserMessageRef,
        pub(crate) state: SourceState,
        pub(crate) sha256: Sha256Digest,
        pub(crate) chars: u64,
        pub(crate) truncated: bool,
        pub(crate) redacted: bool,
    }

    #[derive(Deserialize)]
    pub(crate) struct AssistantMessage {
        pub(crate) turn_id: TurnId,
        pub(crate) step_id: StepId,
        pub(crate) content: Vec<AssistantPart>,
        pub(crate) provider_items: Vec<ProviderItem>,
        #[serde(default)]
        pub(crate) finish_reason: Option<FinishReason>,
    }

    #[derive(Deserialize)]
    pub(crate) struct RequestHeader {
        pub(crate) request_id: RequestId,
        pub(crate) turn_id: TurnId,
        pub(crate) step_id: StepId,
        pub(crate) origin: OriginIdentity,
        pub(crate) protocol: RequestProtocol,
        #[serde(default)]
        pub(crate) reasoning: Option<ReasoningLevel>,
        #[serde(default)]
        pub(crate) prompt_cache_key: Option<PromptCacheKey>,
    }

    #[derive(Deserialize)]
    pub(crate) struct ModelSwitch {
        pub(crate) request_id: RequestId,
        pub(crate) turn_id: TurnId,
        pub(crate) step_id: StepId,
        pub(crate) from_provider: ProviderId,
        pub(crate) from_model: ModelId,
        pub(crate) to_provider: ProviderId,
        pub(crate) to_model: ModelId,
    }

    #[derive(Deserialize)]
    pub(crate) struct RequestAttempt {
        pub(crate) request_id: RequestId,
        pub(crate) attempt: NonZeroU32,
        pub(crate) max_attempts: NonZeroU32,
        pub(crate) provider: ProviderId,
        pub(crate) model: ModelId,
        pub(crate) api: ApiProtocol,
        #[serde(default)]
        pub(crate) reasoning: Option<ReasoningLevel>,
    }

    #[derive(Deserialize)]
    pub(crate) struct RequestRetry {
        pub(crate) request_id: RequestId,
        pub(crate) attempt: NonZeroU32,
        pub(crate) max_attempts: NonZeroU32,
        #[serde(rename = "delay_ms", with = "crate::ids::duration_millis")]
        pub(crate) delay: Duration,
        pub(crate) error: ProviderErrorSummary,
    }

    #[derive(Deserialize)]
    pub(crate) struct RequestFailed {
        pub(crate) request_id: RequestId,
        pub(crate) turn_id: TurnId,
        pub(crate) step_id: StepId,
        pub(crate) attempts: NonZeroU32,
        pub(crate) error: ProviderErrorSummary,
    }

    #[derive(Deserialize)]
    pub(crate) struct Usage {
        pub(crate) request_id: RequestId,
        pub(crate) attempt: NonZeroU32,
        pub(crate) input_tokens: u64,
        pub(crate) output_tokens: u64,
        #[serde(default)]
        pub(crate) reasoning_tokens: Option<u64>,
        #[serde(default)]
        pub(crate) cached_input_tokens: Option<u64>,
    }

    #[derive(Deserialize)]
    pub(crate) struct ResponseChain {
        pub(crate) chain_id: ChainId,
        pub(crate) response_id: ResponseId,
        pub(crate) provider: ProviderId,
        pub(crate) model: ModelId,
        pub(crate) api: ApiProtocol,
        pub(crate) request_id: RequestId,
    }

    #[derive(Deserialize)]
    pub(crate) struct ResponseChainReset {
        pub(crate) reason: ChainResetReason,
        #[serde(default)]
        pub(crate) previous_response_id: Option<ResponseId>,
    }

    #[derive(Deserialize)]
    pub(crate) struct ToolCall {
        pub(crate) call_id: CallId,
        pub(crate) turn_id: TurnId,
        pub(crate) step_id: StepId,
        pub(crate) payload: ToolCallPayload,
    }

    #[derive(Deserialize)]
    pub(crate) struct ToolResult {
        pub(crate) call_id: CallId,
        pub(crate) outcome: ToolOutcome,
        #[serde(rename = "duration_ms", with = "crate::ids::duration_millis")]
        pub(crate) duration: Duration,
    }

    #[derive(Deserialize)]
    pub(crate) struct ProgramStart {
        pub(crate) call_id: CallId,
        pub(crate) code: String,
        #[serde(rename = "timeout_ms", with = "crate::ids::duration_millis")]
        pub(crate) timeout: Duration,
    }

    #[derive(Deserialize)]
    pub(crate) struct ProgramOutput {
        pub(crate) call_id: CallId,
        pub(crate) stream: OutputStream,
        pub(crate) text: String,
    }

    #[derive(Deserialize)]
    pub(crate) struct ProgramEnd {
        pub(crate) call_id: CallId,
        pub(crate) outcome: ProgramOutcome,
        #[serde(rename = "duration_ms", with = "crate::ids::duration_millis")]
        pub(crate) duration: Duration,
    }

    #[derive(Deserialize)]
    pub(crate) struct RuntimeReset {
        pub(crate) reason: ResetReason,
    }

    #[derive(Deserialize)]
    pub(crate) struct BlockCompleted {
        pub(crate) block_id: BlockId,
        pub(crate) first_seq: Seq,
        pub(crate) last_seq: Seq,
        pub(crate) chars: u64,
        pub(crate) tool_results: u32,
        pub(crate) tools: BTreeMap<ToolName, u32>,
        pub(crate) preview: String,
    }

    #[derive(Deserialize)]
    pub(crate) struct ApprovalRequested {
        pub(crate) approval_id: ApprovalId,
        pub(crate) call_id: CallId,
        pub(crate) call: HostToolCall,
        pub(crate) grant_key: SessionGrantKey,
        #[serde(default)]
        pub(crate) reason: Option<String>,
    }

    #[derive(Deserialize)]
    pub(crate) struct ApprovalDecided {
        pub(crate) approval_id: ApprovalId,
        pub(crate) decision: ApprovalDecision,
        pub(crate) decided_by: ApprovalActor,
    }

    #[derive(Deserialize)]
    pub(crate) struct CompactionReminder {
        pub(crate) tier: ReminderTier,
        pub(crate) message: String,
        pub(crate) input_tokens: u64,
        pub(crate) effective_input_tokens: u64,
        pub(crate) images: ImageAggregate,
        pub(crate) compactable: CompactableAggregate,
        pub(crate) summaries: SummaryAggregate,
        #[serde(default)]
        pub(crate) memory: Option<MemoryManifest>,
    }

    #[derive(Deserialize)]
    pub(crate) struct CompactionStart {
        pub(crate) compaction_id: CompactionId,
        pub(crate) trigger: CompactionTrigger,
    }

    #[derive(Deserialize)]
    pub(crate) struct CompactionPrune {
        pub(crate) compaction_id: CompactionId,
        pub(crate) target_seq: Seq,
        pub(crate) action: PruneAction,
    }

    #[derive(Deserialize)]
    pub(crate) struct CompactionSummary {
        pub(crate) compaction_id: CompactionId,
        pub(crate) block_range: BlockRange,
        pub(crate) anchor_seq: Seq,
        pub(crate) shadowed_seqs: Vec<Seq>,
        pub(crate) text: String,
        pub(crate) chars: u64,
        #[serde(default)]
        pub(crate) chars_freed: Option<u64>,
        #[serde(default)]
        pub(crate) model: Option<ModelId>,
    }

    #[derive(Deserialize)]
    pub(crate) struct CompactionSummarizer {
        pub(crate) compaction_id: CompactionId,
        pub(crate) block_range: BlockRange,
        #[serde(default)]
        pub(crate) usage: Option<UsageStats>,
        #[serde(rename = "duration_ms", with = "crate::ids::duration_millis")]
        pub(crate) duration: Duration,
    }

    #[derive(Deserialize)]
    pub(crate) struct CompactionViolation {
        pub(crate) step_id: StepId,
        pub(crate) reason: ViolationReason,
    }

    #[derive(Deserialize)]
    pub(crate) struct ContextCheckpoint {
        pub(crate) source_seq: Seq,
        pub(crate) events: Vec<EventEnvelope>,
        #[serde(default)]
        pub(crate) memory: Option<MemorySessionSnapshot>,
    }

    #[derive(Deserialize)]
    pub(crate) struct SwarmPost {
        pub(crate) post_id: SwarmPostId,
        pub(crate) author_session_id: SessionId,
        pub(crate) author: SwarmAuthor,
        pub(crate) body: String,
        pub(crate) mentions: Vec<SwarmMention>,
        #[serde(default)]
        pub(crate) reply_to: Option<SwarmPostId>,
    }

    #[derive(Deserialize)]
    pub(crate) struct RuntimeNotice {
        pub(crate) text: String,
    }

    #[derive(Deserialize)]
    pub(crate) struct SessionRoute {
        pub(crate) provider: ProviderId,
        pub(crate) model: ModelId,
        #[serde(default)]
        pub(crate) reasoning: Option<ReasoningLevel>,
        pub(crate) permission_mode: PermissionMode,
    }

    #[derive(Deserialize)]
    pub(crate) struct SkillSuggested {
        pub(crate) suggestion_id: SkillSuggestionId,
        pub(crate) source_session_id: SessionId,
        pub(crate) snapshot_seq: Seq,
        pub(crate) name: SkillName,
        pub(crate) description: SkillDescription,
        pub(crate) blocks: Vec<BlockRange>,
        #[serde(default)]
        pub(crate) collision_note: Option<String>,
    }

    #[derive(Deserialize)]
    pub(crate) struct SubagentSpawned {
        pub(crate) child_session_id: SessionId,
        pub(crate) lineage: SubagentLineage,
        pub(crate) provider: ProviderId,
        pub(crate) model: ModelId,
        #[serde(default)]
        pub(crate) reasoning: Option<ReasoningLevel>,
        pub(crate) seed: SubagentSeed,
        #[serde(default)]
        pub(crate) context_ref: Option<DataPayloadRef>,
        #[serde(default)]
        pub(crate) permission_mode: Option<PermissionMode>,
    }

    #[derive(Deserialize)]
    pub(crate) struct SubagentSettled {
        pub(crate) child_session_id: SessionId,
        pub(crate) name: SubagentName,
        pub(crate) status: SubagentStatus,
        pub(crate) usage: UsageStats,
        #[serde(rename = "duration_ms", with = "crate::ids::duration_millis")]
        pub(crate) duration: Duration,
        #[serde(default)]
        pub(crate) diff_summary: Option<WorktreeDiffSummary>,
        #[serde(default)]
        pub(crate) data_ref: Option<DataPayloadRef>,
    }
}
