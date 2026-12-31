//! Domain-specific error enums and their wire records.
//!
//! Errors are split by domain so callers cannot confuse image, provider, compaction, and tool
//! failures. Only [`ToolError`] crosses the Python/JSONL boundary, where it serializes as a
//! [`ToolErrorRecord`] with a typed code and typed details.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::ids::{BlockId, BlockRange, Seq, Sha256Digest, ToolName};
use crate::llm::ProviderError;

/// A parse or validation failure for core identifiers and values.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoreError {
    /// A SHA-256 digest was not 64 lowercase hex characters.
    #[error("invalid SHA-256 digest: {reason}")]
    InvalidDigest {
        /// Why the digest was rejected.
        reason: String,
    },
    /// A Git commit OID was not 40 lowercase hex characters.
    #[error("invalid git commit OID: {reason}")]
    InvalidGitCommitOid {
        /// Why the commit OID was rejected.
        reason: String,
    },
    /// A block identifier was not canonical `bN`.
    #[error("invalid block id: {reason}")]
    InvalidBlockId {
        /// Why the block id was rejected.
        reason: String,
    },
    /// A block range was reversed or otherwise invalid.
    #[error("invalid block range: {reason}")]
    InvalidBlockRange {
        /// Why the range was rejected.
        reason: String,
    },
    /// A base URL was not a valid HTTP(S) URL.
    #[error("invalid base URL: {reason}")]
    InvalidBaseUrl {
        /// Why the URL was rejected.
        reason: String,
    },
    /// Compaction threshold ratios were not strictly ascending in `(0, 1)`.
    #[error("invalid compaction thresholds: {reason}")]
    InvalidCompactionThresholds {
        /// Why the thresholds were rejected.
        reason: String,
    },
    /// A model reasoning capability record was malformed.
    #[error("invalid reasoning capability: {reason}")]
    InvalidReasoningCapability {
        /// Why the capability was rejected.
        reason: String,
    },
    /// A serialized [`ToolErrorRecord`] could not be converted back to a [`ToolError`].
    #[error("invalid tool error record: {reason}")]
    InvalidToolErrorRecord {
        /// Why the record was rejected.
        reason: String,
    },
    /// A positive duration was zero or overflowed milliseconds.
    #[error("invalid positive duration: {reason}")]
    InvalidDuration {
        /// Why the duration was rejected.
        reason: String,
    },
    /// A structured data payload or subagent depth violated its domain invariant.
    #[error("invalid subagent payload: {reason}")]
    InvalidSubagentPayload {
        /// Why the payload was rejected.
        reason: String,
    },
}

/// Why `fs.read` rejected a file as non-text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotTextReason {
    /// The file contains NUL or other binary bytes.
    Binary,
    /// The file is not valid UTF-8.
    InvalidUtf8,
}

impl NotTextReason {
    /// Returns the canonical lowercase wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::InvalidUtf8 => "invalid_utf8",
        }
    }
}

impl std::fmt::Display for NotTextReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A rejected or ineffective compaction request.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompactionError {
    /// The compaction request would not change history.
    #[error("compaction has no effect: {reason}")]
    Noop {
        /// Why the request was a no-op.
        reason: String,
    },
    /// The requested block id is unknown or was never completed.
    #[error("unknown block `{block_id}`")]
    UnknownBlock {
        /// The rejected block id text.
        block_id: String,
    },
    /// The requested range is malformed, reversed, or selects nothing valid.
    #[error("invalid compaction range: {reason}")]
    InvalidRange {
        /// Why the range was rejected.
        reason: String,
    },
    /// The range partially overlaps a live summary instead of selecting it whole.
    #[error(
        "compaction range partially overlaps a live summary at {conflict:?}; start at the summary's start or after its end"
    )]
    PartialSummaryOverlap {
        /// The conflicting live summary span.
        conflict: BlockRange,
    },
    /// The range crosses protected content such as the current user message or system prompt.
    #[error(
        "compaction range crosses protected content at seq {protected_seq} (the current user message); compact the blocks before it and after it as separate ranges"
    )]
    ProtectedBoundary {
        /// The sequence of the protected content that would be crossed.
        protected_seq: Seq,
    },
    /// A replacement summary is not strictly smaller than the content it removes.
    #[error(
        "summary ({summary_chars} chars) is not smaller than the removed span ({span_chars} chars)"
    )]
    SummaryNotSmaller {
        /// Exact character count of the proposed summary.
        summary_chars: u64,
        /// Exact character count of the content that would be removed.
        span_chars: u64,
    },
    /// A replacement summary exceeds the configured maximum character count.
    #[error("summary ({summary_chars} chars) exceeds the limit of {limit} chars")]
    SummaryTooLarge {
        /// Exact character count of the proposed summary.
        summary_chars: u64,
        /// The configured maximum summary character count.
        limit: NonZeroU64,
    },
}

/// A rejected image attachment or missing/corrupt image blob.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImageError {
    /// The image is not PNG, JPEG, or WebP.
    #[error("unsupported image format")]
    UnsupportedFormat,
    /// A single image exceeds the configured byte limit.
    #[error("image is too large: {bytes} bytes exceeds the {max_bytes} byte limit")]
    TooLarge {
        /// The image byte length.
        bytes: u64,
        /// The configured per-image byte limit.
        max_bytes: u64,
    },
    /// A message carries more images than allowed.
    #[error("too many images: {count} exceeds the {max_count} image limit")]
    TooMany {
        /// The number of images in the message.
        count: usize,
        /// The configured per-message image count limit.
        max_count: usize,
    },
    /// The combined image bytes in a message exceed the configured limit.
    #[error("message images are too large: {bytes} bytes exceeds the {max_bytes} byte limit")]
    MessageTooLarge {
        /// The combined image byte length.
        bytes: u64,
        /// The configured per-message image byte limit.
        max_bytes: u64,
    },
    /// The image header, dimensions, or bytes are malformed.
    #[error("invalid image: {reason}")]
    Invalid {
        /// Why the image was rejected.
        reason: String,
    },
    /// The referenced image blob is missing from the session blob store.
    #[error("image blob {digest} is missing")]
    MissingBlob {
        /// The missing blob digest.
        digest: Sha256Digest,
    },
}

impl ImageError {
    /// Returns the stable uppercase error code used in user-facing diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedFormat => "IMAGE_UNSUPPORTED_FORMAT",
            Self::TooLarge { .. } => "IMAGE_TOO_LARGE",
            Self::TooMany { .. } => "IMAGE_TOO_MANY",
            Self::MessageTooLarge { .. } => "IMAGE_MESSAGE_TOO_LARGE",
            Self::Invalid { .. } => "IMAGE_INVALID",
            Self::MissingBlob { .. } => "IMAGE_MISSING",
        }
    }
}

/// Stable wire code for a [`ToolErrorRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ToolErrorCode {
    /// `fs.read` rejected a binary or non-UTF-8 file.
    NotText,
    /// Policy denied the tool call.
    PermissionDenied,
    /// The user denied an approval prompt.
    ApprovalDenied,
    /// A path escaped the workspace boundary.
    PathEscape,
    /// The program exceeded its tool-call budget.
    ToolCallLimit,
    /// The operation was cancelled by Stop.
    Cancelled,
    /// The operation was interrupted by crash recovery.
    Interrupted,
    /// Tool arguments failed schema validation.
    Validation,
    /// A host filesystem or process I/O failure occurred.
    Io,
    /// A compaction request had no effect.
    NoopCompaction,
    /// A compaction request named an unknown block.
    UnknownBlock,
    /// A compaction request named an invalid range.
    InvalidRange,
    /// A compaction range partially overlapped a live summary.
    PartialSummaryOverlap,
    /// A compaction range crossed protected content.
    ProtectedBoundary,
    /// A compaction summary was not smaller than the removed span.
    SummaryNotSmaller,
    /// A compaction summary exceeded the maximum character count.
    SummaryTooLarge,
    /// A source lookup named an unknown event sequence.
    UnknownSource,
    /// A source lookup named a non-user event sequence.
    SourceKindMismatch,
    /// A source lookup needed unavailable sealed history.
    SourceUnavailable,
    /// The subagent tree token budget (`limits.subagent_tree_max_tokens`) was exhausted.
    BudgetExceeded,
}

impl std::fmt::Display for ToolErrorCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::NotText => "NOT_TEXT",
            Self::PermissionDenied => "PERMISSION_DENIED",
            Self::ApprovalDenied => "APPROVAL_DENIED",
            Self::PathEscape => "PATH_ESCAPE",
            Self::ToolCallLimit => "TOOL_CALL_LIMIT",
            Self::Cancelled => "CANCELLED",
            Self::Interrupted => "INTERRUPTED",
            Self::Validation => "VALIDATION",
            Self::Io => "IO",
            Self::NoopCompaction => "NOOP_COMPACTION",
            Self::UnknownBlock => "UNKNOWN_BLOCK",
            Self::InvalidRange => "INVALID_RANGE",
            Self::PartialSummaryOverlap => "PARTIAL_SUMMARY_OVERLAP",
            Self::ProtectedBoundary => "PROTECTED_BOUNDARY",
            Self::SummaryNotSmaller => "SUMMARY_NOT_SMALLER",
            Self::SummaryTooLarge => "SUMMARY_TOO_LARGE",
            Self::UnknownSource => "UNKNOWN_SOURCE",
            Self::SourceKindMismatch => "SOURCE_KIND_MISMATCH",
            Self::SourceUnavailable => "SOURCE_UNAVAILABLE",
            Self::BudgetExceeded => "BUDGET_EXCEEDED",
        })
    }
}

/// Typed details attached to a [`ToolErrorRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolErrorDetails {
    /// Details for a non-text file rejection.
    NotText {
        /// The rejected file path.
        path: PathBuf,
        /// Why the file is not text.
        reason: NotTextReason,
    },
    /// Details for a policy denial.
    PermissionDenied {
        /// The denied tool name.
        tool: ToolName,
        /// The policy reason.
        reason: String,
    },
    /// Details for an approval denial.
    ApprovalDenied {
        /// The denied tool name.
        tool: ToolName,
    },
    /// Details for a path escape.
    PathEscape {
        /// The escaping path.
        path: PathBuf,
    },
    /// Details for a tool-call budget overrun.
    ToolCallLimit {
        /// The configured tool-call limit.
        limit: u32,
    },
    /// Details for a no-op compaction.
    CompactionNoop {
        /// Why the compaction was a no-op.
        reason: String,
    },
    /// Details for an unknown block in a compaction.
    CompactionUnknownBlock {
        /// The rejected block id text.
        block_id: String,
    },
    /// Details for an invalid compaction range.
    CompactionInvalidRange {
        /// Why the range was rejected.
        reason: String,
    },
    /// Details for a partial summary overlap.
    CompactionPartialSummaryOverlap {
        /// The conflicting live summary span.
        conflict: BlockRange,
    },
    /// Details for a protected-boundary violation.
    CompactionProtectedBoundary {
        /// The protected content sequence.
        protected_seq: Seq,
    },
    /// Details for a non-shrinking summary.
    CompactionSummaryNotSmaller {
        /// Exact character count of the proposed summary.
        summary_chars: u64,
        /// Exact character count of the removed span.
        span_chars: u64,
    },
    /// Details for an oversized summary.
    CompactionSummaryTooLarge {
        /// Exact character count of the proposed summary.
        summary_chars: u64,
        /// The configured maximum summary character count.
        limit: NonZeroU64,
    },
    /// Details for an unknown source event sequence.
    UnknownSource {
        /// The rejected event sequence.
        seq: Seq,
    },
    /// Details for a source lookup that named a non-user event.
    SourceKindMismatch {
        /// The non-user event sequence.
        seq: Seq,
    },
    /// Details for an unavailable archived source.
    SourceUnavailable {
        /// Sanitized reason sealed history could not be read.
        reason: String,
    },
    /// Details for an exhausted subagent tree token budget.
    BudgetExceeded {
        /// Current aggregate `input_tokens + output_tokens` across the root tree.
        used: u64,
        /// Configured `limits.subagent_tree_max_tokens` ceiling.
        limit: u64,
    },
}

/// The JSONL/Python wire representation of a [`ToolError`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolErrorRecord {
    /// The stable uppercase error code.
    pub code: ToolErrorCode,
    /// A human-readable sanitized message.
    pub message: String,
    /// Optional typed details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<ToolErrorDetails>,
}

/// A failure raised by a host tool or the compaction context tool.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolError {
    /// A file is binary or not valid UTF-8.
    #[error("path {path:?} is not text ({reason})")]
    NotText {
        /// The rejected file path.
        path: PathBuf,
        /// Why the file is not text.
        reason: NotTextReason,
    },
    /// Policy denied the tool call before execution.
    #[error("permission denied for {tool}: {reason}")]
    PermissionDenied {
        /// The denied tool name.
        tool: ToolName,
        /// The policy reason.
        reason: String,
    },
    /// The user denied the approval prompt.
    #[error("approval denied for {tool}")]
    ApprovalDenied {
        /// The denied tool name.
        tool: ToolName,
    },
    /// A path argument escaped the workspace boundary.
    #[error("path escapes the workspace: {path:?}")]
    PathEscape {
        /// The escaping path.
        path: PathBuf,
    },
    /// The program exceeded its tool-call budget.
    #[error("tool call limit of {limit} exceeded")]
    ToolCallLimit {
        /// The configured tool-call limit.
        limit: u32,
    },
    /// The operation was cancelled by Stop.
    #[error("cancelled")]
    Cancelled,
    /// The operation was interrupted by crash recovery.
    #[error("interrupted")]
    Interrupted,
    /// Tool arguments failed validation.
    #[error("{message}")]
    Validation {
        /// The validation failure message.
        message: String,
    },
    /// A host filesystem or process I/O failure occurred.
    #[error("{message}")]
    Io {
        /// The I/O failure message.
        message: String,
    },
    /// A compaction request was rejected.
    #[error(transparent)]
    Compaction(#[from] CompactionError),
    /// A source lookup named an unknown event sequence.
    #[error(
        "unknown source event seq {seq:?}; call tools.context.stats() and read user_sources for valid user-message seqs"
    )]
    UnknownSource {
        /// The rejected event sequence.
        seq: Seq,
    },
    /// A source lookup named a non-user event sequence.
    #[error(
        "event seq {seq:?} is not a user message; call tools.context.stats() and read user_sources for valid user-message seqs"
    )]
    SourceKindMismatch {
        /// The non-user event sequence.
        seq: Seq,
    },
    /// A source lookup required unavailable sealed history.
    #[error("source history is unavailable: {reason}")]
    SourceUnavailable {
        /// Sanitized reason sealed history could not be read.
        reason: String,
    },
    /// The subagent tree token budget (`limits.subagent_tree_max_tokens`) was reached or exceeded.
    #[error(
        "subagent tree token budget exhausted (used {used} of {limit} tokens; limits.subagent_tree_max_tokens)"
    )]
    BudgetExceeded {
        /// Current aggregate `input_tokens + output_tokens` across the root tree.
        used: u64,
        /// Configured `limits.subagent_tree_max_tokens` ceiling.
        limit: u64,
    },
}

impl ToolError {
    /// Returns whether a Python program may catch this error.
    ///
    /// Only [`ToolError::ToolCallLimit`] is uncatchable; every other tool error can be caught by
    /// the program so it can self-correct.
    #[must_use]
    pub fn is_catchable(&self) -> bool {
        !matches!(self, Self::ToolCallLimit { .. })
    }

    /// Converts the error into its JSONL/Python wire record.
    #[must_use]
    pub fn to_wire_record(&self) -> ToolErrorRecord {
        let (code, details) = match self {
            Self::NotText { path, reason } => (
                ToolErrorCode::NotText,
                Some(ToolErrorDetails::NotText {
                    path: path.clone(),
                    reason: *reason,
                }),
            ),
            Self::PermissionDenied { tool, reason } => (
                ToolErrorCode::PermissionDenied,
                Some(ToolErrorDetails::PermissionDenied {
                    tool: tool.clone(),
                    reason: reason.clone(),
                }),
            ),
            Self::ApprovalDenied { tool } => (
                ToolErrorCode::ApprovalDenied,
                Some(ToolErrorDetails::ApprovalDenied { tool: tool.clone() }),
            ),
            Self::PathEscape { path } => (
                ToolErrorCode::PathEscape,
                Some(ToolErrorDetails::PathEscape { path: path.clone() }),
            ),
            Self::ToolCallLimit { limit } => (
                ToolErrorCode::ToolCallLimit,
                Some(ToolErrorDetails::ToolCallLimit { limit: *limit }),
            ),
            Self::Cancelled => (ToolErrorCode::Cancelled, None),
            Self::Interrupted => (ToolErrorCode::Interrupted, None),
            Self::Validation { .. } => (ToolErrorCode::Validation, None),
            Self::Io { .. } => (ToolErrorCode::Io, None),
            Self::Compaction(error) => match error {
                CompactionError::Noop { reason } => (
                    ToolErrorCode::NoopCompaction,
                    Some(ToolErrorDetails::CompactionNoop {
                        reason: reason.clone(),
                    }),
                ),
                CompactionError::UnknownBlock { block_id } => (
                    ToolErrorCode::UnknownBlock,
                    Some(ToolErrorDetails::CompactionUnknownBlock {
                        block_id: block_id.clone(),
                    }),
                ),
                CompactionError::InvalidRange { reason } => (
                    ToolErrorCode::InvalidRange,
                    Some(ToolErrorDetails::CompactionInvalidRange {
                        reason: reason.clone(),
                    }),
                ),
                CompactionError::PartialSummaryOverlap { conflict } => (
                    ToolErrorCode::PartialSummaryOverlap,
                    Some(ToolErrorDetails::CompactionPartialSummaryOverlap {
                        conflict: *conflict,
                    }),
                ),
                CompactionError::ProtectedBoundary { protected_seq } => (
                    ToolErrorCode::ProtectedBoundary,
                    Some(ToolErrorDetails::CompactionProtectedBoundary {
                        protected_seq: *protected_seq,
                    }),
                ),
                CompactionError::SummaryNotSmaller {
                    summary_chars,
                    span_chars,
                } => (
                    ToolErrorCode::SummaryNotSmaller,
                    Some(ToolErrorDetails::CompactionSummaryNotSmaller {
                        summary_chars: *summary_chars,
                        span_chars: *span_chars,
                    }),
                ),
                CompactionError::SummaryTooLarge {
                    summary_chars,
                    limit,
                } => (
                    ToolErrorCode::SummaryTooLarge,
                    Some(ToolErrorDetails::CompactionSummaryTooLarge {
                        summary_chars: *summary_chars,
                        limit: *limit,
                    }),
                ),
            },
            Self::UnknownSource { seq } => (
                ToolErrorCode::UnknownSource,
                Some(ToolErrorDetails::UnknownSource { seq: *seq }),
            ),
            Self::SourceKindMismatch { seq } => (
                ToolErrorCode::SourceKindMismatch,
                Some(ToolErrorDetails::SourceKindMismatch { seq: *seq }),
            ),
            Self::SourceUnavailable { reason } => (
                ToolErrorCode::SourceUnavailable,
                Some(ToolErrorDetails::SourceUnavailable {
                    reason: reason.clone(),
                }),
            ),
            Self::BudgetExceeded { used, limit } => (
                ToolErrorCode::BudgetExceeded,
                Some(ToolErrorDetails::BudgetExceeded {
                    used: *used,
                    limit: *limit,
                }),
            ),
        };
        ToolErrorRecord {
            code,
            message: self.to_string(),
            details,
        }
    }

    /// Reconstructs a typed tool error from its wire record.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidToolErrorRecord`] when the code and details do not match a
    /// known typed error shape.
    pub fn from_wire_record(record: ToolErrorRecord) -> Result<Self, CoreError> {
        let ToolErrorRecord {
            code,
            message,
            details,
        } = record;
        let error = match (code, details) {
            (ToolErrorCode::NotText, Some(ToolErrorDetails::NotText { path, reason })) => {
                Self::NotText { path, reason }
            }
            (
                ToolErrorCode::PermissionDenied,
                Some(ToolErrorDetails::PermissionDenied { tool, reason }),
            ) => Self::PermissionDenied { tool, reason },
            (ToolErrorCode::ApprovalDenied, Some(ToolErrorDetails::ApprovalDenied { tool })) => {
                Self::ApprovalDenied { tool }
            }
            (ToolErrorCode::PathEscape, Some(ToolErrorDetails::PathEscape { path })) => {
                Self::PathEscape { path }
            }
            (ToolErrorCode::ToolCallLimit, Some(ToolErrorDetails::ToolCallLimit { limit })) => {
                Self::ToolCallLimit { limit }
            }
            (ToolErrorCode::Cancelled, None) => Self::Cancelled,
            (ToolErrorCode::Interrupted, None) => Self::Interrupted,
            (ToolErrorCode::Validation, None) => Self::Validation { message },
            (ToolErrorCode::Io, None) => Self::Io { message },
            (ToolErrorCode::NoopCompaction, Some(ToolErrorDetails::CompactionNoop { reason })) => {
                Self::Compaction(CompactionError::Noop { reason })
            }
            (
                ToolErrorCode::UnknownBlock,
                Some(ToolErrorDetails::CompactionUnknownBlock { block_id }),
            ) => Self::Compaction(CompactionError::UnknownBlock { block_id }),
            (
                ToolErrorCode::InvalidRange,
                Some(ToolErrorDetails::CompactionInvalidRange { reason }),
            ) => Self::Compaction(CompactionError::InvalidRange { reason }),
            (
                ToolErrorCode::PartialSummaryOverlap,
                Some(ToolErrorDetails::CompactionPartialSummaryOverlap { conflict }),
            ) => Self::Compaction(CompactionError::PartialSummaryOverlap { conflict }),
            (
                ToolErrorCode::ProtectedBoundary,
                Some(ToolErrorDetails::CompactionProtectedBoundary { protected_seq }),
            ) => Self::Compaction(CompactionError::ProtectedBoundary { protected_seq }),
            (
                ToolErrorCode::SummaryNotSmaller,
                Some(ToolErrorDetails::CompactionSummaryNotSmaller {
                    summary_chars,
                    span_chars,
                }),
            ) => Self::Compaction(CompactionError::SummaryNotSmaller {
                summary_chars,
                span_chars,
            }),
            (
                ToolErrorCode::SummaryTooLarge,
                Some(ToolErrorDetails::CompactionSummaryTooLarge {
                    summary_chars,
                    limit,
                }),
            ) => Self::Compaction(CompactionError::SummaryTooLarge {
                summary_chars,
                limit,
            }),
            (ToolErrorCode::UnknownSource, Some(ToolErrorDetails::UnknownSource { seq })) => {
                Self::UnknownSource { seq }
            }
            (
                ToolErrorCode::SourceKindMismatch,
                Some(ToolErrorDetails::SourceKindMismatch { seq }),
            ) => Self::SourceKindMismatch { seq },
            (
                ToolErrorCode::SourceUnavailable,
                Some(ToolErrorDetails::SourceUnavailable { reason }),
            ) => Self::SourceUnavailable { reason },
            (
                ToolErrorCode::BudgetExceeded,
                Some(ToolErrorDetails::BudgetExceeded { used, limit }),
            ) => Self::BudgetExceeded { used, limit },
            (code, details) => {
                return Err(CoreError::InvalidToolErrorRecord {
                    reason: format!("code {code} does not match details {details:?}"),
                });
            }
        };
        Ok(error)
    }
}

impl Serialize for ToolError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.to_wire_record().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ToolError {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let record = ToolErrorRecord::deserialize(deserializer)?;
        Self::from_wire_record(record).map_err(serde::de::Error::custom)
    }
}

/// A typed domain error record stored in a session diagnostic event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiagnosticError {
    /// An image validation or blob error.
    Image {
        /// The image error.
        error: ImageError,
    },
    /// A provider request error.
    Provider {
        /// The provider error.
        error: ProviderError,
    },
    /// A session store error.
    Store {
        /// The sanitized error message.
        message: String,
    },
    /// A configuration error.
    Config {
        /// The sanitized error message.
        message: String,
    },
    /// A runtime error.
    Runtime {
        /// The sanitized error message.
        message: String,
    },
}

impl From<ImageError> for DiagnosticError {
    fn from(error: ImageError) -> Self {
        Self::Image { error }
    }
}

impl From<ProviderError> for DiagnosticError {
    fn from(error: ProviderError) -> Self {
        Self::Provider { error }
    }
}

/// A typed warning record stored in a session diagnostic event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiagnosticWarning {
    /// A configured or discovered context window is below the 1,000,000-token baseline.
    ContextWindowBelowBaseline {
        /// The effective context window.
        context_window: u64,
        /// The baseline context window.
        baseline: u64,
    },
    /// The output limit is at least the effective input budget.
    OutputLimitExceedsBudget {
        /// The configured output token limit.
        output_limit_tokens: u64,
        /// The effective context window.
        context_window: u64,
        /// The safety margin subtracted from the window.
        safety_margin_tokens: u64,
    },
    /// An `AGENTS.md` file was truncated at a UTF-8 line boundary.
    AgentsMdTruncated {
        /// The truncated file path.
        file: PathBuf,
        /// The number of bytes kept from the file.
        kept_bytes: u64,
        /// The original file byte length.
        original_bytes: u64,
    },
    /// An `AGENTS.md` file was skipped because it was not valid UTF-8.
    AgentsMdInvalidUtf8 {
        /// The skipped file path.
        file: PathBuf,
    },
    /// Opaque provider items were dropped from projection.
    ProviderItemsDropped {
        /// The number of dropped provider items.
        count: usize,
        /// Why the items were dropped.
        reason: String,
        /// Per-message records for the dropped items, when recorded.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        details: Vec<ProviderItemDropDetail>,
    },
    /// A missing block was synthesized by append-only crash recovery.
    CrashRecoveredBlock {
        /// The block whose missing completion record was synthesized by recovery.
        block_id: BlockId,
    },
    /// A credential resolved from the 0600 fallback file instead of the keychain.
    CredentialFallback {
        /// The credential name.
        name: String,
        /// The sanitized warning message.
        message: String,
    },
    /// Removing a stale fallback credential entry failed after a keychain save.
    CredentialCleanupFailed {
        /// The credential name.
        name: String,
        /// The sanitized warning message.
        message: String,
    },
    /// A generic runtime warning.
    RuntimeNotice {
        /// The sanitized warning message.
        message: String,
    },
}

/// One assistant-message record explaining opaque provider items omitted by projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderItemDropDetail {
    /// Sequence number of the assistant message whose opaque provider items were omitted.
    pub seq: Seq,
    /// Completed block that owns the assistant message, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<BlockId>,
    /// Exact number of opaque provider items omitted from this message.
    pub count: usize,
    /// Omitted item counts by normalized safe kind (`reasoning`, `message`, `tool_call`, `opaque`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub kinds: BTreeMap<String, usize>,
}

/// Plain-language explanation of a provider-item drop reason.
#[must_use]
pub fn provider_item_drop_reason_text(reason: &str) -> String {
    match reason {
        "shadowed" => "the containing block was replaced by a compaction summary".to_owned(),
        "origin_mismatch" => {
            "the provider/model/prompt origin no longer matches the current request".to_owned()
        }
        "altered" => "the containing block's tool results were pruned".to_owned(),
        "crash_recovered" => "the containing block was synthesized by crash recovery".to_owned(),
        "block_missing" => "the containing block completion record is missing".to_owned(),
        other => format!("the items were no longer replayable ({other})"),
    }
}

/// Human-readable sentence for a `ProviderItemsDropped` warning.
#[must_use]
pub fn provider_items_dropped_text(count: usize, reason: &str) -> String {
    let subject = if count == 1 {
        "provider replay item was"
    } else {
        "provider replay items were"
    };
    format!(
        "{count} {subject} omitted from the request because {}.",
        provider_item_drop_reason_text(reason)
    )
}

/// A session diagnostic record: either a typed error or a typed warning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SessionDiagnostic {
    /// A typed error diagnostic.
    Error(DiagnosticError),
    /// A typed warning diagnostic.
    Warning(DiagnosticWarning),
}

impl SessionDiagnostic {
    /// Returns the event type name for this diagnostic.
    #[must_use]
    pub const fn event_type(&self) -> &'static str {
        match self {
            Self::Error(_) => "diagnostic/error",
            Self::Warning(_) => "diagnostic/warning",
        }
    }

    /// Returns `error` or `warning`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Error(_) => "error",
            Self::Warning(_) => "warning",
        }
    }
}

impl From<DiagnosticError> for SessionDiagnostic {
    fn from(error: DiagnosticError) -> Self {
        Self::Error(error)
    }
}

impl From<DiagnosticWarning> for SessionDiagnostic {
    fn from(warning: DiagnosticWarning) -> Self {
        Self::Warning(warning)
    }
}

#[cfg(test)]
mod tests;
