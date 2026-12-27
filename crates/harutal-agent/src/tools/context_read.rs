//! Exact context statistics and append-only block reconstruction.

use std::num::NonZeroU64;
use std::path::PathBuf;

use harutal_core::compaction::{
    BlockStatsRow, CompactionPolicy, ContextStats, RangeStats, SummaryStatsRow,
};
use harutal_core::content::{AssistantPart, OriginIdentity, UserContentPart};
use harutal_core::error::{CompactionError, ToolError};
use harutal_core::events::{
    EventEnvelope, SessionEvent, ToolCallPayload, ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{
    ApiProtocol, BaseUrl, BlockRange, ModelId, ProviderId, Seq, SessionId, Sha256Digest,
};
use harutal_core::policy::ToolContext;
use harutal_core::tools::{
    ContextRecallArgs, ContextRecallOutput, ContextStatsArgs, FieldSpec, ParamSpec,
    ToolAnnotations, ToolDescriptor, ValueType,
};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::{ProjectionEngine, tool_error_content};

use crate::redactor::SecretRedactor;

/// Default Unicode-character offset for `context.recall` (0).
pub const DEFAULT_RECALL_OFFSET: u64 = 0;
/// Default number of block rows returned for a `context.stats` range (40).
pub const DEFAULT_STATS_RANGE_LIMIT: u32 = 40;
/// Maximum number of block rows returned for a `context.stats` range (200).
pub const MAX_STATS_RANGE_LIMIT: u32 = 200;
/// Default number of block rows skipped before a `context.stats` range page (0).
pub const DEFAULT_STATS_RANGE_OFFSET: u32 = 0;
/// Default Unicode-character page size for `context.recall` (8,000).
pub const DEFAULT_RECALL_LIMIT: u64 = 8_000;
/// Maximum Unicode-character page size for `context.recall` (16,000).
pub const MAX_RECALL_LIMIT: u64 = 16_000;
/// Default context window `W` for unknown models (1,000,000 tokens).
pub const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 1_000_000;
/// Default output reserve `O` for unknown models (128,000 tokens).
pub const DEFAULT_OUTPUT_LIMIT_TOKENS: u64 = 128_000;

/// Context budget inputs exposed by `context.stats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    /// Model context window `W`.
    pub context_window: NonZeroU64,
    /// Requested output reserve `O`.
    pub output_limit_tokens: NonZeroU64,
    /// Validated compaction thresholds and safety margin.
    pub policy: CompactionPolicy,
}

impl Default for ContextBudget {
    fn default() -> Self {
        Self {
            context_window: NonZeroU64::new(DEFAULT_CONTEXT_WINDOW_TOKENS)
                .unwrap_or(NonZeroU64::MIN),
            output_limit_tokens: NonZeroU64::new(DEFAULT_OUTPUT_LIMIT_TOKENS)
                .unwrap_or(NonZeroU64::MIN),
            policy: CompactionPolicy::default(),
        }
    }
}

/// Read-only `context.stats` and `context.recall` handlers over a session event log.
///
/// Both operations read the append-only `events.jsonl` through the store, never mutate it, and
/// never use an approximate token estimator.
#[derive(Debug, Clone)]
pub struct ContextTools {
    sessions_root: PathBuf,
    redactor: SecretRedactor,
    budget: ContextBudget,
}

impl ContextTools {
    /// Creates context tools reading sessions under `sessions_root`.
    #[must_use]
    pub fn new(sessions_root: PathBuf, redactor: SecretRedactor, budget: ContextBudget) -> Self {
        Self {
            sessions_root,
            redactor,
            budget,
        }
    }

    /// Returns the configured context budget.
    #[must_use]
    pub fn budget(&self) -> ContextBudget {
        self.budget
    }

    /// Returns exact context statistics for the session in `ctx`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Io`] when the session log cannot be read or is not an intact valid
    /// prefix.
    pub fn stats(
        &self,
        ctx: &ToolContext,
        args: &ContextStatsArgs,
    ) -> Result<ContextStats, ToolError> {
        let events = self.read_events(ctx.session_id)?;
        let origin = placeholder_origin();
        let history = ProjectionEngine::derive_model_history(&events, &origin, None);
        let effective_input_tokens = self
            .budget
            .policy
            .effective_input_budget(self.budget.context_window, self.budget.output_limit_tokens);
        let w = self.budget.context_window.get();
        let mut stats = ContextStats {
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
        };
        if let Some(range) = args.range {
            validate_stats_range(&events, range)?;
            let (offset, limit) = resolve_stats_window(args)?;
            let mut chars = 0u64;
            let mut tool_results = 0u32;
            let mut rows = Vec::new();
            for block in &history.live_blocks {
                if range.contains(block.block_id) {
                    chars = chars.saturating_add(block.chars);
                    tool_results = tool_results.saturating_add(block.tool_results);
                    rows.push(BlockStatsRow {
                        id: block.block_id,
                        turn_id: block.turn_id,
                        chars: block.chars,
                        measured_tokens: block.measured_tokens,
                        tool_results: block.tool_results,
                        tools: block.tools.clone(),
                        preview: self.redactor.redact(&block.preview),
                    });
                }
            }
            let blocks_total = u32::try_from(rows.len()).unwrap_or(u32::MAX);
            let start = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(rows.len());
            let take = usize::try_from(limit).unwrap_or(usize::MAX);
            let end = start.saturating_add(take).min(rows.len());
            let truncated = end < rows.len();
            let blocks: Vec<BlockStatsRow> = rows.drain(start..end).collect();
            let mut summaries = Vec::new();
            for summary in &history.live_summaries {
                if summary.block_range.intersects(&range) {
                    summaries.push(SummaryStatsRow {
                        block_range: summary.block_range,
                        chars: summary.chars,
                    });
                }
            }
            stats.range = Some(RangeStats {
                from: range.from,
                to: range.to,
                chars,
                tool_results,
                blocks_total,
                blocks_offset: offset,
                truncated,
                blocks,
                summaries,
            });
        } else if args.limit.is_some() || args.offset.is_some() {
            return Err(ToolError::Validation {
                message: "context.stats limit and offset require range".to_owned(),
            });
        }
        Ok(stats)
    }

    /// Reconstructs the original model-visible content of one completed block.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Compaction`] with [`CompactionError::UnknownBlock`] when the block id
    /// is unknown or was never completed, [`ToolError::Validation`] for an invalid paging limit,
    /// and [`ToolError::Io`] when the session log cannot be read.
    pub fn recall(
        &self,
        ctx: &ToolContext,
        args: &ContextRecallArgs,
    ) -> Result<ContextRecallOutput, ToolError> {
        let (offset, limit) = resolve_recall_window(args)?;
        let events = self.read_events(ctx.session_id)?;
        let completed = events.iter().find_map(|envelope| match &envelope.event {
            SessionEvent::BlockCompleted {
                block_id,
                first_seq,
                last_seq,
                ..
            } if *block_id == args.block_id => Some((*first_seq, *last_seq)),
            _ => None,
        });
        let Some((first_seq, last_seq)) = completed else {
            return Err(ToolError::Compaction(CompactionError::UnknownBlock {
                block_id: args.block_id.to_string(),
            }));
        };
        let rendered = render_block(&events, first_seq, last_seq);
        let redacted = self.redactor.redact(&rendered);
        let total_chars = u64::try_from(redacted.chars().count()).unwrap_or(u64::MAX);
        let page = if offset >= total_chars {
            String::new()
        } else {
            let skip = usize::try_from(offset).unwrap_or(usize::MAX);
            let take = usize::try_from(limit).unwrap_or(usize::MAX);
            redacted.chars().skip(skip).take(take).collect()
        };
        let returned_chars = u64::try_from(page.chars().count()).unwrap_or(u64::MAX);
        let truncated = offset.saturating_add(returned_chars) < total_chars;
        Ok(ContextRecallOutput {
            block_id: args.block_id,
            text: page,
            offset,
            total_chars,
            truncated,
        })
    }

    fn read_events(&self, session_id: SessionId) -> Result<Vec<EventEnvelope>, ToolError> {
        let dir = SessionDir::for_session(&self.sessions_root, &session_id);
        let log = JsonlLog::for_session(&dir);
        let prefix = log.read_valid_prefix().map_err(|error| ToolError::Io {
            message: format!("failed to read session log: {error}"),
        })?;
        Ok(prefix.events)
    }
}

/// Validates that a `context.stats` range names completed blocks in ascending order.
///
/// # Errors
///
/// Returns [`ToolError::Compaction`] with [`CompactionError::UnknownBlock`] for an endpoint that
/// was never completed, and [`CompactionError::InvalidRange`] when `from` is after `to`.
fn validate_stats_range(events: &[EventEnvelope], range: BlockRange) -> Result<(), ToolError> {
    if range.from > range.to {
        return Err(ToolError::Compaction(CompactionError::InvalidRange {
            reason: format!("range from {} is after to {}", range.from, range.to),
        }));
    }
    for endpoint in [range.from, range.to] {
        let known = events.iter().any(|envelope| {
            matches!(
                &envelope.event,
                SessionEvent::BlockCompleted { block_id, .. } if *block_id == endpoint
            )
        });
        if !known {
            return Err(ToolError::Compaction(CompactionError::UnknownBlock {
                block_id: endpoint.to_string(),
            }));
        }
    }
    Ok(())
}

/// Validates `context.stats` range paging arguments and returns `(offset, limit)`.
///
/// # Errors
///
/// Returns [`ToolError::Validation`] when `limit` is zero or above [`MAX_STATS_RANGE_LIMIT`].
pub fn resolve_stats_window(args: &ContextStatsArgs) -> Result<(u32, u32), ToolError> {
    let offset = args.offset.unwrap_or(DEFAULT_STATS_RANGE_OFFSET);
    let limit = args.limit.unwrap_or(DEFAULT_STATS_RANGE_LIMIT);
    if limit == 0 || limit > MAX_STATS_RANGE_LIMIT {
        return Err(ToolError::Validation {
            message: format!(
                "context.stats limit must be between 1 and {MAX_STATS_RANGE_LIMIT}; got {limit}"
            ),
        });
    }
    Ok((offset, limit))
}

/// Validates recall paging arguments and returns the effective `(offset, limit)` window.
///
/// # Errors
///
/// Returns [`ToolError::Validation`] when `limit` is zero or above [`MAX_RECALL_LIMIT`].
pub fn resolve_recall_window(args: &ContextRecallArgs) -> Result<(u64, u64), ToolError> {
    let offset = args.offset.unwrap_or(DEFAULT_RECALL_OFFSET);
    let limit = args.limit.unwrap_or(DEFAULT_RECALL_LIMIT);
    if limit == 0 || limit > MAX_RECALL_LIMIT {
        return Err(ToolError::Validation {
            message: format!(
                "context.recall limit must be between 1 and {MAX_RECALL_LIMIT}; got {limit}"
            ),
        });
    }
    Ok((offset, limit))
}

#[expect(
    clippy::expect_used,
    reason = "placeholder origin fields are valid non-empty literals and a valid URL"
)]
fn placeholder_origin() -> OriginIdentity {
    OriginIdentity {
        provider: ProviderId::try_new("context.tools".to_owned())
            .expect("placeholder provider id is non-empty"),
        base_url: BaseUrl::parse("http://localhost").expect("placeholder base URL is valid"),
        model: ModelId::try_new("unknown".to_owned()).expect("placeholder model id is non-empty"),
        api: ApiProtocol::ChatCompletions,
        prompt_sha256: Sha256Digest::from_bytes(b""),
        sdk_sha256: Sha256Digest::from_bytes(b""),
    }
}

/// Deterministically renders one completed block from its original log events.
///
/// The rendering includes visible assistant text, outer `run_code` call names and arguments, and
/// outer `run_code` results (success text or the deterministic error text). Provider-hidden
/// reasoning parts, nested host tool calls, and image bytes are omitted; images render as
/// `[image omitted]`. Shadowed, dropped, and merged originals are read from the raw events, so
/// compaction never changes the recalled text.
fn render_block(events: &[EventEnvelope], first_seq: Seq, last_seq: Seq) -> String {
    let mut sections: Vec<String> = Vec::new();
    for envelope in events {
        if envelope.seq.0 < first_seq.0 || envelope.seq.0 > last_seq.0 {
            continue;
        }
        match &envelope.event {
            SessionEvent::AssistantMessage { content, .. } => {
                let mut text = String::new();
                for part in content {
                    if let AssistantPart::Text { text: part_text } = part {
                        text.push_str(part_text);
                    }
                }
                if !text.is_empty() {
                    sections.push(text);
                }
            }
            SessionEvent::ToolCall {
                call_id,
                payload: ToolCallPayload::RunCode(args),
                ..
            } => {
                let encoded = serde_json::to_string(args).unwrap_or_else(|_| "{}".to_owned());
                sections.push(format!("[tool call {call_id}] run_code\n{encoded}"));
            }
            SessionEvent::ToolResult {
                call_id, outcome, ..
            } => match outcome {
                ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => {
                    sections.push(format!("[tool result {call_id}]\n{text}"));
                }
                ToolOutcome::Err(error) => {
                    sections.push(format!(
                        "[tool result {call_id}]\n{}",
                        tool_error_content(error)
                    ));
                }
                ToolOutcome::Ok(ToolResultPayload::HostTool(_)) => {}
            },
            SessionEvent::UserMessage { content, .. } => {
                let mut text = String::new();
                for part in content {
                    match part {
                        UserContentPart::Text { text: part_text } => text.push_str(part_text),
                        UserContentPart::Image(_) => text.push_str("[image omitted]"),
                    }
                }
                if !text.is_empty() {
                    sections.push(text);
                }
            }
            _ => {}
        }
    }
    sections.join("\n\n")
}

#[expect(
    clippy::expect_used,
    reason = "canonical tool-name literals are non-empty"
)]
fn canonical_tool_name(name: &str) -> harutal_core::ids::ToolName {
    harutal_core::ids::ToolName::try_new(name).expect("canonical tool name literal is non-empty")
}

fn param(name: &str, ty: ValueType, required: bool, description: &str) -> ParamSpec {
    ParamSpec {
        name: name.to_owned(),
        ty,
        required,
        description: description.to_owned(),
    }
}

fn field(name: &str, ty: ValueType, required: bool, description: &str) -> FieldSpec {
    FieldSpec {
        name: name.to_owned(),
        ty,
        required,
        description: description.to_owned(),
    }
}

fn object(name: &str, fields: Vec<FieldSpec>) -> ValueType {
    ValueType::Object {
        name: name.to_owned(),
        fields,
    }
}

fn list(inner: ValueType) -> ValueType {
    ValueType::List(Box::new(inner))
}

fn dict(inner: ValueType) -> ValueType {
    ValueType::Dict(Box::new(inner))
}

fn literal(values: &[&str]) -> ValueType {
    ValueType::Literal(values.iter().map(|value| (*value).to_owned()).collect())
}

fn block_range_type() -> ValueType {
    object(
        "BlockRange",
        vec![
            field(
                "from",
                ValueType::Str,
                true,
                "Inclusive start block id, such as `block 14`.",
            ),
            field(
                "to",
                ValueType::Str,
                true,
                "Inclusive end block id, such as `block 20`.",
            ),
        ],
    )
}

fn context_stats_type() -> ValueType {
    object(
        "ContextStats",
        vec![
            field(
                "last_input_tokens",
                ValueType::Int,
                false,
                "Exact provider-reported input tokens, or `None`.",
            ),
            field(
                "last_cached_input_tokens",
                ValueType::Int,
                false,
                "Exact provider-reported cached input tokens of that usage, or `None`.",
            ),
            field(
                "protected_user_seq",
                ValueType::Str,
                false,
                "The protected current user message sequence number, when one is protected.",
            ),
            field(
                "context_window",
                ValueType::Int,
                true,
                "Model context window.",
            ),
            field(
                "output_limit_tokens",
                ValueType::Int,
                true,
                "Requested output reserve.",
            ),
            field(
                "effective_input_tokens",
                ValueType::Int,
                true,
                "Effective input budget.",
            ),
            field(
                "reminder_ratio",
                ValueType::Float,
                true,
                "Soft reminder ratio.",
            ),
            field(
                "hard_push_ratio",
                ValueType::Float,
                true,
                "Hard-push ratio.",
            ),
            field(
                "enforce_ratio",
                ValueType::Float,
                true,
                "Enforcement ratio.",
            ),
            field(
                "complete_ratio",
                ValueType::Float,
                true,
                "Complete-compaction ratio.",
            ),
            field(
                "images",
                object(
                    "ImageAggregate",
                    vec![
                        field("count", ValueType::Int, true, "Number of projected images."),
                        field(
                            "bytes",
                            ValueType::Int,
                            true,
                            "Total byte size of projected images.",
                        ),
                    ],
                ),
                true,
                "Projected image aggregate.",
            ),
            field(
                "compactable",
                object(
                    "CompactableStats",
                    vec![
                        field("from", ValueType::Str, false, "First live block id."),
                        field("to", ValueType::Str, false, "Last live block id."),
                        field(
                            "count",
                            ValueType::Int,
                            true,
                            "Number of live compactable blocks.",
                        ),
                        field(
                            "chars",
                            ValueType::Int,
                            true,
                            "Exact projected character count.",
                        ),
                        field(
                            "tool_results",
                            ValueType::Int,
                            true,
                            "Number of un-dropped outer tool results.",
                        ),
                    ],
                ),
                true,
                "Live compactable block aggregate.",
            ),
            field(
                "summaries",
                object(
                    "SummaryAggregate",
                    vec![
                        field("count", ValueType::Int, true, "Number of live summaries."),
                        field(
                            "chars",
                            ValueType::Int,
                            true,
                            "Exact projected character count.",
                        ),
                    ],
                ),
                true,
                "Live summary aggregate.",
            ),
            field(
                "chars_freed",
                ValueType::Int,
                false,
                "Exact characters freed by the committed compaction (`context.compact` only).",
            ),
            field(
                "range",
                object(
                    "RangeStats",
                    vec![
                        field(
                            "from",
                            ValueType::Str,
                            true,
                            "Inclusive start block id, such as `block 14`.",
                        ),
                        field(
                            "to",
                            ValueType::Str,
                            true,
                            "Inclusive end block id, such as `block 20`.",
                        ),
                        field(
                            "chars",
                            ValueType::Int,
                            true,
                            "Exact projected character total.",
                        ),
                        field(
                            "tool_results",
                            ValueType::Int,
                            true,
                            "Number of un-dropped outer tool results.",
                        ),
                        field(
                            "blocks_total",
                            ValueType::Int,
                            true,
                            "Number of live blocks inside the range, before paging.",
                        ),
                        field(
                            "blocks_offset",
                            ValueType::Int,
                            true,
                            "Number of live block rows skipped before `blocks`.",
                        ),
                        field(
                            "truncated",
                            ValueType::Bool,
                            true,
                            "Whether more live block rows remain after `blocks`.",
                        ),
                        field(
                            "blocks",
                            list(object(
                                "BlockStatsRow",
                                vec![
                                    field(
                                        "id",
                                        ValueType::Str,
                                        true,
                                        "Stable 0-based block id, such as `block 14`.",
                                    ),
                                    field(
                                        "turn_id",
                                        ValueType::Str,
                                        false,
                                        "The turn the block was produced in, when known.",
                                    ),
                                    field(
                                        "chars",
                                        ValueType::Int,
                                        true,
                                        "Exact projected character count.",
                                    ),
                                    field(
                                        "measured_tokens",
                                        ValueType::Int,
                                        false,
                                        "Lazy exact measured tokens.",
                                    ),
                                    field(
                                        "tool_results",
                                        ValueType::Int,
                                        true,
                                        "Number of un-dropped outer tool results.",
                                    ),
                                    field(
                                        "tools",
                                        dict(ValueType::Int),
                                        true,
                                        "Nested tool call counts.",
                                    ),
                                    field(
                                        "preview",
                                        ValueType::Str,
                                        true,
                                        "Bounded one-line preview.",
                                    ),
                                ],
                            )),
                            true,
                            "Live block rows inside the range.",
                        ),
                        field(
                            "summaries",
                            list(object(
                                "SummaryStatsRow",
                                vec![
                                    field(
                                        "block_range",
                                        block_range_type(),
                                        true,
                                        "Original block range folded into the summary.",
                                    ),
                                    field(
                                        "chars",
                                        ValueType::Int,
                                        true,
                                        "Exact projected character count.",
                                    ),
                                ],
                            )),
                            true,
                            "Live summary rows intersecting the range.",
                        ),
                    ],
                ),
                false,
                "Optional per-block and per-summary detail.",
            ),
        ],
    )
}

/// Returns the deterministic v1 context tool descriptors (`context.stats`, `context.compact`,
/// and `context.recall`).
///
/// The `context.compact` descriptor is advertised for the complete v1 SDK tool set; its handler
/// is implemented by M4 and is injected into [`crate::tools::pipeline::ToolPipeline`].
#[must_use]
pub fn descriptors() -> Vec<ToolDescriptor> {
    vec![
        ToolDescriptor {
            name: canonical_tool_name("context.stats"),
            display_name: "context.stats".to_owned(),
            description: "Return exact context budget and compaction statistics.".to_owned(),
            params: vec![
                param(
                    "range",
                    object(
                        "ContextStatsRange",
                        vec![
                            field("from", ValueType::Str, true, "Inclusive start block id, such as `block 14`."),
                            field("to", ValueType::Str, true, "Inclusive end block id, such as `block 20`."),
                        ],
                    ),
                    false,
                    "Optional inclusive block range for detail.",
                ),
                param(
                    "limit",
                    ValueType::Int,
                    false,
                    "Optional maximum number of block rows returned for the range (default 40, max 200).",
                ),
                param(
                    "offset",
                    ValueType::Int,
                    false,
                    "Optional number of block rows to skip in the range (default 0).",
                ),
            ],
            returns: context_stats_type(),
            annotations: ToolAnnotations {
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: canonical_tool_name("context.compact"),
            display_name: "context.compact".to_owned(),
            description: "Compact context ranges into summaries or drop images.".to_owned(),
            params: vec![
                param(
                    "ranges",
                    list(object(
                        "ContextCompactRange",
                        vec![
                            field("from", ValueType::Str, true, "Inclusive start block id, such as `block 14`."),
                            field("to", ValueType::Str, true, "Inclusive end block id, such as `block 20`."),
                            field(
                                "drop_tool_results",
                                ValueType::Bool,
                                false,
                                "Whether to drop outer tool results in the selected blocks.",
                            ),
                            field(
                                "remove_block",
                                ValueType::Bool,
                                false,
                                "Whether to replace the selected span with a summary.",
                            ),
                            field(
                                "summary",
                                ValueType::Str,
                                false,
                                "Inline summary text required when `remove_block` is true.",
                            ),
                        ],
                    )),
                    false,
                    "Optional inclusive block ranges with actions.",
                ),
                param(
                    "drop_images_before",
                    ValueType::Union(vec![ValueType::Str, literal(&["active"])]),
                    false,
                    "Optional image cutoff: a completed block id (`block 14`) or `active`.",
                ),
            ],
            returns: context_stats_type(),
            annotations: ToolAnnotations {
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: canonical_tool_name("context.recall"),
            display_name: "context.recall".to_owned(),
            description: "Recall a completed block's original model-visible content. The reconstructed text re-encodes tool-call arguments as JSON, so `total_chars` can differ from the block's `chars` in `context.stats`.".to_owned(),
            params: vec![
                param(
                    "block_id",
                    ValueType::Str,
                    true,
                    "Completed block id to recall, such as `block 14` (`b14` is accepted too).",
                ),
                param(
                    "offset",
                    ValueType::Int,
                    false,
                    "Optional Unicode-character offset (default 0).",
                ),
                param(
                    "limit",
                    ValueType::Int,
                    false,
                    "Optional Unicode-character limit (default 8000, max 16000).",
                ),
            ],
            returns: object(
                "ContextRecallResult",
                vec![
                    field("block_id", ValueType::Str, true, "Recalled block id."),
                    field(
                        "text",
                        ValueType::Str,
                        true,
                        "Paged original model-visible text.",
                    ),
                    field(
                        "offset",
                        ValueType::Int,
                        true,
                        "Unicode-character offset of the returned page.",
                    ),
                    field(
                        "total_chars",
                        ValueType::Int,
                        true,
                        "Total Unicode character count of the reconstructed block.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether more text remains beyond this page.",
                    ),
                ],
            ),
            annotations: ToolAnnotations {
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            version: "1".to_owned(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::num::NonZeroU32;
    use std::path::Path;
    use std::time::Duration;

    use harutal_core::compaction::CompactionThresholds;
    use harutal_core::content::{ImageMediaType, ImageRef};
    use harutal_core::error::ToolErrorCode;
    use harutal_core::events::{
        CompactionStatus, CompactionTrigger, PruneAction, SessionHeader, TurnEndReason,
    };
    use harutal_core::ids::{
        BlockId, BlockRange, CallId, CompactionId, RequestId, StepId, ToolName, TurnId,
    };
    use harutal_core::policy::PermissionMode;
    use harutal_core::tools::RunCodeArgs;
    use harutal_store::projection::compute_block_chars;
    use tempfile::TempDir;

    use super::*;

    fn session(fill: u8) -> SessionId {
        format!("00000000-0000-7000-8000-0000000000{fill:02x}")
            .parse()
            .unwrap()
    }

    fn turn_id() -> TurnId {
        "00000000-0000-7000-8000-000000000010".parse().unwrap()
    }

    fn step_id() -> StepId {
        "00000000-0000-7000-8000-000000000020".parse().unwrap()
    }

    fn request_id() -> RequestId {
        "00000000-0000-7000-8000-000000000030".parse().unwrap()
    }

    fn compaction_id() -> CompactionId {
        "00000000-0000-7000-8000-000000000040".parse().unwrap()
    }

    fn call_id() -> CallId {
        CallId::try_new("call_1".to_owned()).unwrap()
    }

    fn tool_context(session_id: SessionId) -> ToolContext {
        ToolContext {
            session_id,
            workspace_root: PathBuf::from("/workspace"),
            permission_mode: PermissionMode::ReadOnly,
        }
    }

    fn envelope(seq: u64, event: &SessionEvent) -> EventEnvelope {
        let mut value = serde_json::to_value(event).unwrap();
        let map = value.as_object_mut().unwrap();
        map.insert("seq".to_owned(), serde_json::json!(seq));
        map.insert(
            "ts".to_owned(),
            serde_json::json!("2026-01-02T03:04:05.006Z"),
        );
        serde_json::from_value(value).unwrap()
    }

    fn write_session(
        root: &Path,
        session_id: SessionId,
        events: Vec<SessionEvent>,
    ) -> Vec<EventEnvelope> {
        let dir = SessionDir::for_session(root, &session_id);
        dir.ensure_layout().unwrap();
        let header: SessionHeader = serde_json::from_value(serde_json::json!({
            "kind": "header",
            "format": 1,
            "session_id": session_id.to_string(),
            "created_at": "2026-01-02T03:04:05.006Z",
            "workspace": "/workspace",
            "app_version": "0.0.0",
        }))
        .unwrap();
        let log = JsonlLog::for_session(&dir);
        log.create(&header).unwrap();
        let envelopes: Vec<EventEnvelope> = events
            .into_iter()
            .enumerate()
            .map(|(index, event)| envelope(index as u64, &event))
            .collect();
        log.append_batch(&envelopes).unwrap();
        envelopes
    }

    fn assistant(text: &str) -> SessionEvent {
        SessionEvent::AssistantMessage {
            turn_id: turn_id(),
            step_id: step_id(),
            content: vec![AssistantPart::Text {
                text: text.to_owned(),
            }],
            provider_items: vec![],
            finish_reason: None,
        }
    }

    fn usage(input_tokens: u64) -> SessionEvent {
        SessionEvent::Usage {
            request_id: request_id(),
            attempt: NonZeroU32::new(1).unwrap(),
            input_tokens,
            output_tokens: 10,
            reasoning_tokens: None,
            cached_input_tokens: None,
        }
    }

    fn block_completed(
        id: u64,
        first: u64,
        last: u64,
        tool_results: u32,
        preview: &str,
    ) -> SessionEvent {
        SessionEvent::BlockCompleted {
            block_id: BlockId::new(id),
            first_seq: Seq(first),
            last_seq: Seq(last),
            chars: 0,
            tool_results,
            tools: BTreeMap::new(),
            preview: preview.to_owned(),
        }
    }

    fn compaction_start() -> SessionEvent {
        SessionEvent::CompactionStart {
            compaction_id: compaction_id(),
            trigger: CompactionTrigger::ModelBlocks,
        }
    }

    fn compaction_end() -> SessionEvent {
        SessionEvent::CompactionEnd {
            compaction_id: compaction_id(),
            status: CompactionStatus::Ok,
        }
    }

    fn summary(from: u64, to: u64, anchor: u64, shadowed: Vec<u64>, text: &str) -> SessionEvent {
        SessionEvent::CompactionSummary {
            compaction_id: compaction_id(),
            block_range: BlockRange::new(BlockId::new(from), BlockId::new(to)).unwrap(),
            anchor_seq: Seq(anchor),
            shadowed_seqs: shadowed.into_iter().map(Seq).collect(),
            text: text.to_owned(),
            chars: u64::try_from(text.chars().count()).unwrap(),
            chars_freed: None,
            model: None,
        }
    }

    fn image() -> ImageRef {
        ImageRef {
            sha256: Sha256Digest::from_bytes(b"image-bytes"),
            media_type: ImageMediaType::Png,
            bytes: NonZeroU64::new(123).unwrap(),
            width: NonZeroU32::new(4).unwrap(),
            height: NonZeroU32::new(5).unwrap(),
            name: Some("pic.png".to_owned()),
        }
    }

    fn tools(root: &TempDir, redactor: SecretRedactor) -> ContextTools {
        ContextTools::new(
            root.path().to_path_buf(),
            redactor,
            ContextBudget::default(),
        )
    }

    #[test]
    fn descriptors_expose_v1_context_tool_shapes() {
        let descriptors = descriptors();
        let names: Vec<String> = descriptors
            .iter()
            .map(|descriptor| descriptor.name.to_string())
            .collect();
        assert_eq!(
            names,
            vec!["context.stats", "context.compact", "context.recall"]
        );
        let stats = &descriptors[0];
        let stats_params: Vec<&str> = stats
            .params
            .iter()
            .map(|param| param.name.as_str())
            .collect();
        assert_eq!(stats_params, vec!["range", "limit", "offset"]);
        assert!(stats.annotations.read_only, "stats is read-only");
        let compact = &descriptors[1];
        let compact_params: Vec<&str> = compact
            .params
            .iter()
            .map(|param| param.name.as_str())
            .collect();
        assert_eq!(compact_params, vec!["ranges", "drop_images_before"]);
        assert!(!compact.annotations.read_only, "compact mutates projection");
        let recall = &descriptors[2];
        let recall_params: Vec<&str> = recall
            .params
            .iter()
            .map(|param| param.name.as_str())
            .collect();
        assert_eq!(recall_params, vec!["block_id", "offset", "limit"]);
        assert!(recall.annotations.read_only, "recall is read-only");
    }

    #[test]
    fn stats_reports_exact_budget_and_empty_compactable() {
        let root = tempfile::tempdir().unwrap();
        let session_id = session(1);
        write_session(
            root.path(),
            session_id,
            vec![
                SessionEvent::TurnStart { turn_id: turn_id() },
                SessionEvent::UserMessage {
                    turn_id: turn_id(),
                    content: vec![UserContentPart::Text {
                        text: "hello".to_owned(),
                    }],
                },
            ],
        );
        let context = tools(&root, SecretRedactor::empty());
        let stats = context
            .stats(&tool_context(session_id), &ContextStatsArgs::default())
            .unwrap();
        assert_eq!(stats.last_input_tokens, None);
        assert_eq!(stats.context_window.get(), 1_000_000);
        assert_eq!(stats.output_limit_tokens.get(), 128_000);
        assert_eq!(stats.effective_input_tokens, 869_952);
        let thresholds = CompactionThresholds::default();
        assert_eq!(
            stats.reminder_ratio,
            thresholds.reminder.as_ratio_of(1_000_000)
        );
        assert_eq!(
            stats.hard_push_ratio,
            thresholds.hard_push.as_ratio_of(1_000_000)
        );
        assert_eq!(
            stats.enforce_ratio,
            thresholds.enforce.as_ratio_of(1_000_000)
        );
        assert_eq!(
            stats.complete_ratio,
            thresholds.complete.as_ratio_of(1_000_000)
        );
        assert_eq!(stats.images.count, 0);
        assert_eq!(stats.images.bytes, 0);
        assert_eq!(stats.compactable.count, 0);
        assert_eq!(stats.compactable.from(), None);
        assert_eq!(stats.compactable.to(), None);
        assert_eq!(stats.compactable.chars, 0);
        assert_eq!(stats.compactable.tool_results, 0);
        assert_eq!(stats.summaries.count, 0);
        assert_eq!(stats.summaries.chars, 0);
        assert_eq!(stats.range, None);
        let wire = serde_json::to_value(&stats).unwrap();
        assert!(wire["last_input_tokens"].is_null(), "no usage yet");
        assert!(wire["compactable"]["from"].is_null(), "empty from is null");
        assert!(wire["compactable"]["to"].is_null(), "empty to is null");
        assert_eq!(wire["effective_input_tokens"], 869_952);
        assert_eq!(wire["reminder_ratio"], 0.4);
    }

    #[test]
    fn stats_reports_the_last_cached_input_tokens_and_clears_them_on_compaction() {
        let root = tempfile::tempdir().unwrap();
        let session_id = session(11);
        write_session(
            root.path(),
            session_id,
            vec![
                SessionEvent::TurnStart { turn_id: turn_id() },
                assistant("hello"),
                SessionEvent::Usage {
                    request_id: request_id(),
                    attempt: NonZeroU32::new(1).unwrap(),
                    input_tokens: 647_976,
                    output_tokens: 10,
                    reasoning_tokens: None,
                    cached_input_tokens: Some(647_436),
                },
                block_completed(0, 1, 1, 0, "hello"),
            ],
        );
        let context = tools(&root, SecretRedactor::empty());
        let ctx = tool_context(session_id);
        let stats = context.stats(&ctx, &ContextStatsArgs::default()).unwrap();
        assert_eq!(stats.last_input_tokens, Some(647_976));
        assert_eq!(stats.last_cached_input_tokens, Some(647_436));

        let compacted_session = session(12);
        write_session(
            root.path(),
            compacted_session,
            vec![
                SessionEvent::TurnStart { turn_id: turn_id() },
                assistant("hello"),
                SessionEvent::Usage {
                    request_id: request_id(),
                    attempt: NonZeroU32::new(1).unwrap(),
                    input_tokens: 647_976,
                    output_tokens: 10,
                    reasoning_tokens: None,
                    cached_input_tokens: Some(647_436),
                },
                block_completed(0, 1, 1, 0, "hello"),
                compaction_start(),
                summary(0, 0, 2, vec![2, 3], "summary b0"),
                compaction_end(),
            ],
        );
        let cleared = context
            .stats(
                &tool_context(compacted_session),
                &ContextStatsArgs::default(),
            )
            .unwrap();
        assert_eq!(cleared.last_input_tokens, None);
        assert_eq!(cleared.last_cached_input_tokens, None);
    }

    #[test]
    fn stats_range_rejects_unknown_endpoints() {
        let root = tempfile::tempdir().unwrap();
        let session_id = session(14);
        write_session(
            root.path(),
            session_id,
            vec![
                SessionEvent::TurnStart { turn_id: turn_id() },
                assistant("hello"),
                block_completed(0, 1, 1, 0, "hello"),
            ],
        );
        let context = tools(&root, SecretRedactor::empty());
        let unknown = context.stats(
            &tool_context(session_id),
            &ContextStatsArgs {
                range: Some(BlockRange::new(BlockId::new(0), BlockId::new(9)).unwrap()),
                ..ContextStatsArgs::default()
            },
        );
        assert!(
            matches!(
                unknown,
                Err(ToolError::Compaction(CompactionError::UnknownBlock { .. }))
            ),
            "{unknown:?}"
        );
    }

    #[test]
    fn stats_reports_block_turn_ids_and_the_protected_user_seq() {
        let root = tempfile::tempdir().unwrap();
        let session_id = session(13);
        write_session(
            root.path(),
            session_id,
            vec![
                SessionEvent::TurnStart { turn_id: turn_id() },
                SessionEvent::UserMessage {
                    turn_id: turn_id(),
                    content: vec![UserContentPart::Text {
                        text: "do work".to_owned(),
                    }],
                },
                assistant("answer"),
                block_completed(0, 2, 2, 0, "answer"),
            ],
        );
        let context = tools(&root, SecretRedactor::empty());
        let stats = context
            .stats(
                &tool_context(session_id),
                &ContextStatsArgs {
                    range: Some(BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap()),
                    ..ContextStatsArgs::default()
                },
            )
            .unwrap();
        assert_eq!(stats.protected_user_seq, Some(Seq(1)));
        let range = stats.range.unwrap();
        assert_eq!(range.blocks.len(), 1);
        assert_eq!(range.blocks[0].turn_id, Some(turn_id()));
    }

    #[test]
    fn stats_range_pages_block_rows_with_a_default_limit_and_validates_the_window() {
        let root = tempfile::tempdir().unwrap();
        let session_id = session(9);
        let mut events = vec![SessionEvent::TurnStart { turn_id: turn_id() }];
        for index in 0..5u64 {
            let seq = index * 2 + 1;
            events.push(assistant(&format!("answer {index}")));
            events.push(block_completed(
                index,
                seq,
                seq,
                0,
                &format!("answer {index}"),
            ));
        }
        write_session(root.path(), session_id, events);
        let context = tools(&root, SecretRedactor::empty());
        let ctx = tool_context(session_id);
        let range = BlockRange::new(BlockId::new(0), BlockId::new(4)).unwrap();

        let all = context
            .stats(
                &ctx,
                &ContextStatsArgs {
                    range: Some(range),
                    ..ContextStatsArgs::default()
                },
            )
            .unwrap()
            .range
            .unwrap();
        assert_eq!(all.blocks_total, 5);
        assert_eq!(all.blocks_offset, 0);
        assert!(!all.truncated);
        assert_eq!(all.blocks.len(), 5);
        assert_eq!(all.blocks[0].id, BlockId::new(0));

        let page = context
            .stats(
                &ctx,
                &ContextStatsArgs {
                    range: Some(range),
                    limit: Some(2),
                    offset: None,
                },
            )
            .unwrap()
            .range
            .unwrap();
        assert_eq!(page.blocks_total, 5);
        assert!(page.truncated);
        assert_eq!(
            page.blocks.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![BlockId::new(0), BlockId::new(1)]
        );
        assert_eq!(page.chars, all.chars, "totals cover the whole range");

        let second = context
            .stats(
                &ctx,
                &ContextStatsArgs {
                    range: Some(range),
                    limit: Some(2),
                    offset: Some(2),
                },
            )
            .unwrap()
            .range
            .unwrap();
        assert_eq!(second.blocks_offset, 2);
        assert!(second.truncated);
        assert_eq!(
            second.blocks.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![BlockId::new(2), BlockId::new(3)]
        );

        let last = context
            .stats(
                &ctx,
                &ContextStatsArgs {
                    range: Some(range),
                    limit: Some(2),
                    offset: Some(4),
                },
            )
            .unwrap()
            .range
            .unwrap();
        assert!(!last.truncated);
        assert_eq!(
            last.blocks.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![BlockId::new(4)]
        );

        let zero = context.stats(
            &ctx,
            &ContextStatsArgs {
                range: Some(range),
                limit: Some(0),
                offset: None,
            },
        );
        assert!(matches!(zero, Err(ToolError::Validation { .. })));

        let huge = context.stats(
            &ctx,
            &ContextStatsArgs {
                range: Some(range),
                limit: Some(MAX_STATS_RANGE_LIMIT + 1),
                offset: None,
            },
        );
        assert!(matches!(huge, Err(ToolError::Validation { .. })));

        let without_range = context.stats(
            &ctx,
            &ContextStatsArgs {
                range: None,
                limit: Some(2),
                offset: None,
            },
        );
        assert!(matches!(without_range, Err(ToolError::Validation { .. })));
    }

    #[test]
    fn stats_counts_live_blocks_summaries_images_and_intersecting_rows() {
        let root = tempfile::tempdir().unwrap();
        let session_id = session(2);
        let envelopes = write_session(
            root.path(),
            session_id,
            vec![
                SessionEvent::TurnStart { turn_id: turn_id() },
                SessionEvent::UserMessage {
                    turn_id: turn_id(),
                    content: vec![
                        UserContentPart::Text {
                            text: "look".to_owned(),
                        },
                        UserContentPart::Image(image()),
                    ],
                },
                assistant("hello"),
                SessionEvent::ToolCall {
                    call_id: call_id(),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::RunCode(RunCodeArgs {
                        code: "print(1)".to_owned(),
                        timeout: None,
                    }),
                },
                SessionEvent::ToolResult {
                    call_id: call_id(),
                    outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                        text: "1".to_owned(),
                    }),
                    duration: Duration::ZERO,
                },
                block_completed(0, 2, 4, 1, "hello"),
                assistant("world"),
                block_completed(1, 6, 6, 0, "world"),
                compaction_start(),
                summary(0, 0, 2, vec![2, 3, 4, 5], "summary b0"),
                compaction_end(),
                usage(500_000),
            ],
        );
        let context = tools(&root, SecretRedactor::empty());
        let ctx = tool_context(session_id);
        let stats = context.stats(&ctx, &ContextStatsArgs::default()).unwrap();
        assert_eq!(stats.last_input_tokens, Some(500_000));
        assert_eq!(stats.images.count, 1);
        assert_eq!(stats.images.bytes, 123);
        assert_eq!(stats.compactable.count, 1);
        assert_eq!(stats.compactable.from(), Some(BlockId::new(1)));
        assert_eq!(stats.compactable.to(), Some(BlockId::new(1)));
        let b1_chars = compute_block_chars(&envelopes, Seq(6), Seq(6), BlockId::new(1));
        assert_eq!(b1_chars, 5);
        assert_eq!(stats.compactable.chars, b1_chars);
        assert_eq!(stats.compactable.tool_results, 0);
        assert_eq!(stats.summaries.count, 1);
        assert_eq!(stats.summaries.chars, 10);
        let full = context
            .stats(
                &ctx,
                &ContextStatsArgs {
                    range: Some(BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap()),
                    ..ContextStatsArgs::default()
                },
            )
            .unwrap();
        let range = full.range.unwrap();
        assert_eq!(range.from, BlockId::new(0));
        assert_eq!(range.to, BlockId::new(1));
        assert_eq!(range.chars, b1_chars);
        assert_eq!(range.tool_results, 0);
        assert_eq!(range.blocks.len(), 1);
        assert_eq!(range.blocks[0].id, BlockId::new(1));
        assert_eq!(range.blocks[0].chars, b1_chars);
        assert_eq!(range.blocks[0].preview, "world");
        assert_eq!(range.summaries.len(), 1);
        assert_eq!(range.summaries[0].block_range.from, BlockId::new(0));
        assert_eq!(range.summaries[0].block_range.to, BlockId::new(0));
        assert_eq!(range.summaries[0].chars, 10);
        let partial = context
            .stats(
                &ctx,
                &ContextStatsArgs {
                    range: Some(BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap()),
                    ..ContextStatsArgs::default()
                },
            )
            .unwrap();
        let partial_range = partial.range.unwrap();
        assert!(partial_range.blocks.is_empty(), "no live blocks in b0..b0");
        assert_eq!(partial_range.chars, 0);
        assert_eq!(partial_range.tool_results, 0);
        assert_eq!(partial_range.summaries.len(), 1);
        assert_eq!(
            partial_range.summaries[0].block_range,
            BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap()
        );
    }

    #[test]
    fn stats_measured_tokens_are_exact_or_omitted_and_cleared_after_compaction() {
        let root = tempfile::tempdir().unwrap();

        let measured_session = session(3);
        write_session(
            root.path(),
            measured_session,
            vec![
                usage(1_000),
                assistant("alpha"),
                SessionEvent::ToolCall {
                    call_id: call_id(),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::RunCode(RunCodeArgs {
                        code: "print(1)".to_owned(),
                        timeout: None,
                    }),
                },
                SessionEvent::ToolResult {
                    call_id: call_id(),
                    outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                        text: "1".to_owned(),
                    }),
                    duration: Duration::ZERO,
                },
                block_completed(0, 1, 3, 1, "alpha"),
                usage(2_500),
            ],
        );
        let context = tools(&root, SecretRedactor::empty());
        let measured = context
            .stats(
                &tool_context(measured_session),
                &ContextStatsArgs {
                    range: Some(BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap()),
                    ..ContextStatsArgs::default()
                },
            )
            .unwrap();
        assert_eq!(measured.last_input_tokens, Some(2_500));
        let row = &measured.range.unwrap().blocks[0];
        assert_eq!(row.measured_tokens, Some(1_500));
        assert_eq!(row.tool_results, 1);

        let inexact_session = session(4);
        write_session(
            root.path(),
            inexact_session,
            vec![
                usage(1_000),
                assistant("a"),
                block_completed(0, 1, 1, 0, "a"),
                assistant("b"),
                block_completed(1, 3, 3, 0, "b"),
                usage(3_000),
            ],
        );
        let inexact = context
            .stats(
                &tool_context(inexact_session),
                &ContextStatsArgs {
                    range: Some(BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap()),
                    ..ContextStatsArgs::default()
                },
            )
            .unwrap();
        for row in &inexact.range.unwrap().blocks {
            assert_eq!(
                row.measured_tokens, None,
                "another block between usages makes the delta inexact"
            );
        }

        let cleared_session = session(5);
        write_session(
            root.path(),
            cleared_session,
            vec![
                usage(100),
                assistant("x"),
                block_completed(0, 1, 1, 0, "x"),
                compaction_start(),
                summary(0, 0, 1, vec![1, 2], "s"),
                compaction_end(),
            ],
        );
        let cleared = context
            .stats(&tool_context(cleared_session), &ContextStatsArgs::default())
            .unwrap();
        assert_eq!(
            cleared.last_input_tokens, None,
            "committed compaction clears provider usage"
        );
        assert_eq!(cleared.compactable.count, 0);
        assert_eq!(cleared.summaries.count, 1);
        assert_eq!(cleared.summaries.chars, 1);
    }

    #[test]
    fn recall_renders_original_content_without_reasoning_after_compaction() {
        let root = tempfile::tempdir().unwrap();
        let session_id = session(6);
        write_session(
            root.path(),
            session_id,
            vec![
                SessionEvent::TurnStart { turn_id: turn_id() },
                SessionEvent::UserMessage {
                    turn_id: turn_id(),
                    content: vec![UserContentPart::Text {
                        text: "please check".to_owned(),
                    }],
                },
                SessionEvent::AssistantMessage {
                    turn_id: turn_id(),
                    step_id: step_id(),
                    content: vec![
                        AssistantPart::Text {
                            text: "Let me check.".to_owned(),
                        },
                        AssistantPart::Reasoning {
                            text: "hidden reasoning canary".to_owned(),
                        },
                    ],
                    provider_items: vec![],
                    finish_reason: None,
                },
                SessionEvent::ToolCall {
                    call_id: call_id(),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::RunCode(RunCodeArgs {
                        code: "print(42)".to_owned(),
                        timeout: None,
                    }),
                },
                SessionEvent::ToolResult {
                    call_id: call_id(),
                    outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                        text: "42\n".to_owned(),
                    }),
                    duration: Duration::ZERO,
                },
                block_completed(0, 2, 4, 1, "Let me check."),
                assistant("second answer"),
                block_completed(1, 6, 6, 0, "second answer"),
                compaction_start(),
                SessionEvent::CompactionPrune {
                    compaction_id: compaction_id(),
                    target_seq: Seq(4),
                    action: PruneAction::ToolResultsDropped {
                        block_id: BlockId::new(0),
                        replacement_text: "[block 0 · tool result dropped]".to_owned(),
                    },
                },
                summary(0, 1, 2, vec![2, 3, 4, 5, 6, 7], "merged summary"),
                compaction_end(),
            ],
        );
        let context = tools(&root, SecretRedactor::empty());
        let ctx = tool_context(session_id);
        let recalled = context
            .recall(
                &ctx,
                &ContextRecallArgs {
                    block_id: BlockId::new(0),
                    offset: None,
                    limit: None,
                },
            )
            .unwrap();
        let expected = "Let me check.\n\n[tool call call_1] run_code\n{\"code\":\"print(42)\"}\n\n[tool result call_1]\n42\n";
        assert_eq!(recalled.text, expected);
        assert_eq!(recalled.offset, 0);
        assert_eq!(
            recalled.total_chars,
            u64::try_from(expected.chars().count()).unwrap()
        );
        assert!(!recalled.truncated, "the whole block fits one page");
        assert!(!recalled.text.contains("hidden reasoning canary"));
        assert!(!recalled.text.contains("merged summary"));
        assert!(!recalled.text.contains("tool result dropped"));
        let second = context
            .recall(
                &ctx,
                &ContextRecallArgs {
                    block_id: BlockId::new(1),
                    offset: None,
                    limit: None,
                },
            )
            .unwrap();
        assert_eq!(second.text, "second answer");
    }

    #[test]
    fn recall_pages_by_unicode_characters_and_validates_limits() {
        let root = tempfile::tempdir().unwrap();
        let session_id = session(7);
        write_session(
            root.path(),
            session_id,
            vec![
                assistant("é中😀abc"),
                block_completed(0, 0, 0, 0, "unicode"),
            ],
        );
        let context = tools(&root, SecretRedactor::empty());
        let ctx = tool_context(session_id);
        let page = |offset: Option<u64>, limit: Option<u64>| {
            context.recall(
                &ctx,
                &ContextRecallArgs {
                    block_id: BlockId::new(0),
                    offset,
                    limit,
                },
            )
        };
        let whole = page(None, None).unwrap();
        assert_eq!(whole.text, "é中😀abc");
        assert_eq!(whole.total_chars, 6);
        assert!(!whole.truncated, "six characters fit the default page");
        let first = page(Some(0), Some(2)).unwrap();
        assert_eq!(first.text, "é中");
        assert_eq!(first.offset, 0);
        assert_eq!(first.total_chars, 6);
        assert!(first.truncated, "more characters remain");
        let second = page(Some(2), Some(2)).unwrap();
        assert_eq!(second.text, "😀a");
        assert_eq!(second.offset, 2);
        assert!(second.truncated, "more characters remain");
        let third = page(Some(4), Some(2)).unwrap();
        assert_eq!(third.text, "bc");
        assert_eq!(third.offset, 4);
        assert!(!third.truncated, "last page is complete");
        let exact_end = page(Some(6), Some(2)).unwrap();
        assert_eq!(exact_end.text, "");
        assert_eq!(exact_end.offset, 6);
        assert_eq!(exact_end.total_chars, 6);
        assert!(!exact_end.truncated);
        let past_end = page(Some(100), Some(2)).unwrap();
        assert_eq!(past_end.text, "");
        assert_eq!(past_end.offset, 100);
        assert!(!past_end.truncated);
        assert!(matches!(
            page(None, Some(0)),
            Err(ToolError::Validation { .. })
        ));
        assert!(matches!(
            page(None, Some(16_001)),
            Err(ToolError::Validation { .. })
        ));
        assert!(page(None, Some(16_000)).is_ok(), "16000 is the maximum");

        let long_session = session(8);
        write_session(
            root.path(),
            long_session,
            vec![
                assistant(&"x".repeat(9_000)),
                block_completed(0, 0, 0, 0, "long"),
            ],
        );
        let long = context
            .recall(
                &tool_context(long_session),
                &ContextRecallArgs {
                    block_id: BlockId::new(0),
                    offset: None,
                    limit: None,
                },
            )
            .unwrap();
        assert_eq!(long.text.chars().count(), 8_000);
        assert_eq!(long.total_chars, 9_000);
        assert!(long.truncated, "default page truncates a long block");
    }

    #[test]
    fn recall_unknown_and_uncompleted_blocks_return_typed_unknown_block() {
        let root = tempfile::tempdir().unwrap();
        let completed_session = session(9);
        write_session(
            root.path(),
            completed_session,
            vec![assistant("x"), block_completed(0, 0, 0, 0, "x")],
        );
        let uncompleted_session = session(10);
        write_session(root.path(), uncompleted_session, vec![assistant("x")]);
        let context = tools(&root, SecretRedactor::empty());
        let unknown = context
            .recall(
                &tool_context(completed_session),
                &ContextRecallArgs {
                    block_id: BlockId::new(1),
                    offset: None,
                    limit: None,
                },
            )
            .unwrap_err();
        assert!(matches!(
            unknown,
            ToolError::Compaction(CompactionError::UnknownBlock { .. })
        ));
        assert_eq!(unknown.to_wire_record().code, ToolErrorCode::UnknownBlock);
        let uncompleted = context
            .recall(
                &tool_context(uncompleted_session),
                &ContextRecallArgs {
                    block_id: BlockId::new(0),
                    offset: None,
                    limit: None,
                },
            )
            .unwrap_err();
        assert!(matches!(
            uncompleted,
            ToolError::Compaction(CompactionError::UnknownBlock { .. })
        ));
    }

    #[test]
    fn recall_redacts_secrets_and_omits_image_metadata() {
        let root = tempfile::tempdir().unwrap();
        let session_id = session(11);
        write_session(
            root.path(),
            session_id,
            vec![
                SessionEvent::UserMessage {
                    turn_id: turn_id(),
                    content: vec![
                        UserContentPart::Text {
                            text: "look ".to_owned(),
                        },
                        UserContentPart::Image(image()),
                    ],
                },
                assistant("recall-secret-canary"),
                block_completed(0, 0, 1, 0, "redact"),
            ],
        );
        let redactor = SecretRedactor::new(["recall-secret-canary"]).unwrap();
        let context = tools(&root, redactor);
        let recalled = context
            .recall(
                &tool_context(session_id),
                &ContextRecallArgs {
                    block_id: BlockId::new(0),
                    offset: None,
                    limit: None,
                },
            )
            .unwrap();
        assert_eq!(recalled.text, "look [image omitted]\n\n[REDACTED]");
        assert!(!recalled.text.contains("recall-secret-canary"));
        assert!(!recalled.text.contains("pic.png"));
        assert!(!recalled.text.contains("image-bytes"));
        assert!(
            !recalled
                .text
                .contains(&Sha256Digest::from_bytes(b"image-bytes").to_hex())
        );
    }

    #[test]
    fn recall_of_merged_summary_originals_still_works() {
        let root = tempfile::tempdir().unwrap();
        let session_id = session(12);
        write_session(
            root.path(),
            session_id,
            vec![
                assistant("original zero"),
                block_completed(0, 0, 0, 0, "zero"),
                assistant("original one"),
                block_completed(1, 2, 2, 0, "one"),
                compaction_start(),
                summary(0, 1, 0, vec![0, 1, 2, 3], "first summary"),
                compaction_end(),
                compaction_start(),
                summary(0, 1, 0, vec![0, 1, 2, 3, 5, 7], "merged summary"),
                compaction_end(),
            ],
        );
        let context = tools(&root, SecretRedactor::empty());
        let ctx = tool_context(session_id);
        for (block_id, expected) in [(0u64, "original zero"), (1, "original one")] {
            let recalled = context
                .recall(
                    &ctx,
                    &ContextRecallArgs {
                        block_id: BlockId::new(block_id),
                        offset: None,
                        limit: None,
                    },
                )
                .unwrap();
            assert_eq!(recalled.text, expected);
        }
    }

    #[test]
    fn turn_end_events_do_not_change_stats_compactable() {
        let root = tempfile::tempdir().unwrap();
        let session_id = session(13);
        write_session(
            root.path(),
            session_id,
            vec![
                SessionEvent::TurnStart { turn_id: turn_id() },
                assistant("answer"),
                block_completed(0, 1, 1, 0, "answer"),
                SessionEvent::TurnEnd {
                    turn_id: turn_id(),
                    reason: TurnEndReason::Complete,
                },
            ],
        );
        let context = tools(&root, SecretRedactor::empty());
        let stats = context
            .stats(&tool_context(session_id), &ContextStatsArgs::default())
            .unwrap();
        assert_eq!(stats.compactable.count, 1);
        assert_eq!(stats.compactable.from(), Some(BlockId::new(0)));
        let tools_map: BTreeMap<ToolName, u32> = stats
            .range
            .map(|range| range.blocks[0].tools.clone())
            .unwrap_or_default();
        assert!(tools_map.is_empty(), "no nested tool calls recorded");
    }
}
