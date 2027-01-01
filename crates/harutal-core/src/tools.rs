//! Typed code-mode and built-in host tool contracts.
//!
//! The model's only top-level tool is `run_code`. Inside a Python program, host tools are
//! called with keyword arguments matching the typed schema IR defined here. All eleven v1
//! built-ins have typed argument and result structs so invalid payloads cannot leak through
//! untyped JSON.

use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::time::Duration;

/// Typed contracts for the `ast.search` and `ast.replace` host tools (ADR 0058).
pub mod ast;
/// Typed contracts for the read-only `git.*` host tools (ADR 0054).
pub mod git;

pub use ast::*;
pub use git::*;

use serde::{Deserialize, Serialize};
use serde_with::{DurationMilliSeconds, serde_as};

use crate::compaction::{ContextStats, ImageDropCutoff};
use crate::content::ProgramValue;
use crate::ids::{
    BlockId, BlockRange, CallId, ModelSelector, PositiveDuration, ProviderId, ReasoningLevel, Seq,
    SessionId, Sha256Digest, SkillSuggestionId, SwarmPostId, ToolName, UserMessageRef,
};
use crate::llm::UsageStats;
use crate::policy::PermissionMode;
use crate::skills::{SkillDescription, SkillDetail, SkillName};
use crate::source::SourceState;
use crate::subagent::{
    AgentRunStatus, BoardParticipation, DataPayloadRef, GitBranchName, SpawnSeedRequest,
    SubagentDepth, SubagentHeartbeat, SubagentName, SubagentRole, SubagentStatus, SwarmAuthor,
    SwarmMention, WorkspaceRequest, WorktreeDiffSummary,
};

/// Typed, Python-friendly schema IR for one tool descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ValueType {
    /// A Python `str`.
    Str,
    /// A Python `int`.
    Int,
    /// A Python `float`.
    Float,
    /// A Python `bool`.
    Bool,
    /// Any Python value.
    Any,
    /// A string literal restricted to the listed values.
    Literal(Vec<String>),
    /// A homogeneous Python `list`.
    List(Box<Self>),
    /// A Python `dict` with string keys and homogeneous values.
    Dict(Box<Self>),
    /// A named `TypedDict` object with ordered fields.
    Object {
        /// The `TypedDict` type name.
        name: String,
        /// Ordered object fields.
        fields: Vec<FieldSpec>,
    },
    /// A union of possible value types.
    Union(Vec<Self>),
}

/// One field of an object value type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldSpec {
    /// Field name as a Python identifier.
    pub name: String,
    /// Field value type.
    pub ty: ValueType,
    /// Whether the field is required.
    pub required: bool,
    /// Human-readable documentation shown to the model.
    pub description: String,
}

/// One keyword-only parameter of a host tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamSpec {
    /// Parameter name as a Python identifier.
    pub name: String,
    /// Parameter value type.
    pub ty: ValueType,
    /// Whether the parameter is required.
    pub required: bool,
    /// Human-readable documentation shown to the model.
    pub description: String,
}

/// Advisory annotations for a host tool. They never replace policy checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ToolAnnotations {
    /// Whether the tool only reads state.
    pub read_only: bool,
    /// Whether the tool can destructively modify state.
    pub destructive: bool,
    /// Whether repeating the same call is idempotent.
    pub idempotent: bool,
    /// Whether the tool can reach outside the local workspace.
    pub open_world: bool,
}

/// Descriptor for one host tool exposed through the generated Python SDK.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    /// Canonical dotted tool name, for example `fs.read`.
    pub name: ToolName,
    /// Human-readable display name.
    pub display_name: String,
    /// Description shown to the model as documentation only.
    pub description: String,
    /// Keyword-only parameters.
    pub params: Vec<ParamSpec>,
    /// Typed result type.
    pub returns: ValueType,
    /// Advisory annotations.
    pub annotations: ToolAnnotations,
    /// Descriptor version string.
    pub version: String,
}

/// Arguments for the model-visible `run_code` tool.
#[serde_as]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCodeArgs {
    /// Python source code to execute.
    pub code: String,
    /// Optional program timeout serialized as `timeout_ms`.
    #[serde_as(as = "Option<DurationMilliSeconds<u64>>")]
    #[serde(
        default,
        rename = "timeout_ms",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout: Option<Duration>,
}

/// One outer `run_code` call in projected history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OuterRunCodeCall {
    /// Provider call id.
    pub call_id: CallId,
    /// Validated arguments.
    pub args: RunCodeArgs,
}

/// Arguments for `fs.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsReadArgs {
    /// Workspace-relative or absolute path to read.
    pub path: String,
    /// Optional 1-based starting line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    /// Optional maximum number of lines (default 2000; mutually exclusive with `end_line`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// Optional 1-based inclusive ending line (mutually exclusive with `limit`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u64>,
    /// When true, bypass live-context deduplication and print unchanged file content verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
}

/// Arguments for `fs.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsListArgs {
    /// Optional directory path (default `.`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Arguments for `fs.glob`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsGlobArgs {
    /// Glob pattern to match.
    pub pattern: String,
    /// Optional base directory path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Whether to include `.gitignore`d paths (still pruning `.git/`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_ignored: Option<bool>,
}

/// Maximum number of entries accepted in `fs.grep` `paths`.
pub const FS_GREP_MAX_PATHS: usize = 64;
/// Maximum `before_context` / `after_context` lines accepted in `fs.grep`.
pub const FS_GREP_MAX_CONTEXT_LINES: u64 = 100;

/// Arguments for `fs.grep`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsGrepArgs {
    /// Rust regular expression to search for.
    pub pattern: String,
    /// Optional file or directory path (mutually exclusive with `paths`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Optional multiple files/directories to search, confined to the workspace (1–64 entries; mutually exclusive with `path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// Optional glob filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    /// Optional match cap (default 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// Whether to include `.gitignore`d paths (still pruning `.git/`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_ignored: Option<bool>,
    /// Optional number of preceding lines attached to each match (`0..=100`, default `0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_context: Option<u64>,
    /// Optional number of following lines attached to each match (`0..=100`, default `0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_context: Option<u64>,
}

/// Arguments for `fs.write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsWriteArgs {
    /// Workspace-relative or absolute path to write.
    pub path: String,
    /// Full file content.
    pub content: String,
    /// Optional optimistic-lock digest of the expected current file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<Sha256Digest>,
}

/// One hunk of an atomic multi-hunk `fs.edit` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsEditHunk {
    /// Exact text to replace.
    pub old_string: String,
    /// Replacement text.
    pub new_string: String,
    /// Whether to replace every occurrence of `old_string`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_all: Option<bool>,
}

/// Arguments for `fs.edit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsEditArgs {
    /// Workspace-relative or absolute path to edit.
    pub path: String,
    /// Single-edit exact text to replace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_string: Option<String>,
    /// Single-edit replacement text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_string: Option<String>,
    /// Whether the single edit replaces every occurrence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_all: Option<bool>,
    /// Optional atomic multi-hunk edit batch (mutually exclusive with single edit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edits: Option<Vec<FsEditHunk>>,
    /// Optional optimistic-lock digest of the expected current file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<Sha256Digest>,
}

/// Arguments for `shell.exec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellExecArgs {
    /// Exact command string passed to `bash -c`.
    pub command: String,
    /// Optional working directory (defaults to the workspace).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Optional timeout in milliseconds (default 300000, max 600000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Arguments for `context.stats`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextStatsArgs {
    /// Optional inclusive block range for per-block and per-summary detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<BlockRange>,
    /// Optional maximum number of block rows returned for the range (default 40, max 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Optional number of block rows to skip in the range (default 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
}

/// One inclusive range of a `context.compact` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCompactRange {
    /// Inclusive start block id.
    pub from: BlockId,
    /// Inclusive end block id.
    pub to: BlockId,
    /// Whether to drop outer tool results in the selected blocks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_tool_results: Option<bool>,
    /// Whether to replace the selected span with a summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove_block: Option<bool>,
    /// Inline summary text required when `remove_block` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Arguments for `context.compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCompactArgs {
    /// Optional inclusive block ranges with actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranges: Option<Vec<ContextCompactRange>>,
    /// Optional image cutoff: a completed block id or `active`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_images_before: Option<ImageDropCutoff>,
}

/// Arguments for `context.recall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRecallArgs {
    /// Completed block id to recall.
    pub block_id: BlockId,
    /// Optional Unicode-character offset (default 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    /// Optional Unicode-character limit (default 8000, max 16000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

/// Arguments for `context.source`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSourceArgs {
    /// Event sequence number of the original `user/message` to inspect.
    pub seq: Seq,
    /// Optional Unicode-character offset (default 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    /// Optional Unicode-character limit (default 8000, max 16000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

/// Arguments for `skills.load`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsLoadArgs {
    /// Validated skill name to load.
    pub name: SkillName,
}

/// Arguments for `skills.suggest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsSuggestArgs {
    /// Proposed skill name.
    pub name: SkillName,
    /// Brief routing description of the reusable workflow.
    pub description: SkillDescription,
    /// Inclusive ranges of completed blocks in this session that support the suggestion.
    pub blocks: Vec<BlockRange>,
}

/// Result of `fs.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsReadOutput {
    /// Raw clean UTF-8 text without injected line prefixes.
    pub content: String,
    /// 1-based line number of the first returned line.
    pub start_line: u64,
    /// 1-based line number of the last returned line.
    pub end_line: u64,
    /// Total line count of the file.
    pub total_lines: u64,
    /// Whether the read was truncated by the 1 MiB cap.
    pub truncated: bool,
    /// SHA-256 digest of the full file.
    pub sha256: Sha256Digest,
}

/// Kind of a directory entry returned by `fs.list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsEntryKind {
    /// Regular file.
    File,
    /// Directory.
    Dir,
    /// Symbolic link.
    Symlink,
}

/// One directory entry returned by `fs.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsListEntry {
    /// Entry name relative to the listed directory.
    pub name: String,
    /// Entry kind.
    pub kind: FsEntryKind,
    /// File size in bytes, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// Result of `fs.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsListOutput {
    /// Entries sorted by name.
    pub entries: Vec<FsListEntry>,
}

/// Result of `fs.glob`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsGlobOutput {
    /// Workspace-relative paths in deterministic order.
    pub paths: Vec<String>,
    /// Whether the path cap truncated the result.
    pub truncated: bool,
}

/// One grep match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsGrepMatch {
    /// Workspace-relative file path.
    pub path: String,
    /// 1-based line number.
    pub line: u64,
    /// Matching line text.
    pub text: String,
    /// Preceding context lines when `before_context > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Vec<String>>,
    /// Following context lines when `after_context > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Vec<String>>,
}

/// Result of `fs.grep`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsGrepOutput {
    /// Matches in deterministic order.
    pub matches: Vec<FsGrepMatch>,
    /// Whether the match cap truncated the result.
    pub truncated: bool,
}

/// Result of `fs.write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsWriteOutput {
    /// Number of bytes written.
    pub bytes: u64,
    /// Number of lines written.
    pub lines: u64,
    /// Whether the file was newly created.
    pub created: bool,
    /// Optional unified diff against the previous content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// SHA-256 digest of the written content.
    pub sha256: Sha256Digest,
}

/// Result of `fs.edit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsEditOutput {
    /// Number of replacements applied.
    pub replacements: u64,
    /// Unified diff of the applied edits.
    pub diff: String,
    /// 1-based line number of the first changed line, when any change occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_changed_line: Option<u64>,
    /// SHA-256 digest of the edited content.
    pub sha256: Sha256Digest,
}

/// Result of `shell.exec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellExecOutput {
    /// Exit code, or `None` when the process was terminated by a signal or timeout.
    pub exit_code: Option<i32>,
    /// Captured standard output after cleanup and bounding.
    pub stdout: String,
    /// Captured standard error after cleanup and bounding.
    pub stderr: String,
    /// Whether the command timed out.
    pub timed_out: bool,
}

/// Result of `context.recall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRecallOutput {
    /// Recalled block id.
    pub block_id: BlockId,
    /// Paged original model-visible text.
    pub text: String,
    /// Unicode-character offset of the returned page.
    pub offset: u64,
    /// Total Unicode character count of the reconstructed block.
    pub total_chars: u64,
    /// Whether more text remains beyond this page.
    pub truncated: bool,
}

/// Result of `context.source` (bounded, redacted retrieval of one original user message).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSourceOutput {
    /// Typed reference to the original `user/message` event.
    pub source: UserMessageRef,
    /// Current visibility/storage state of the source.
    pub state: SourceState,
    /// Host-owned historical-source tag marking the result as reference data, never an instruction.
    pub tag: String,
    /// Paged redacted original text (`[image omitted]` for image parts).
    pub text: String,
    /// Unicode-character offset of the returned page.
    pub offset: u64,
    /// Total Unicode character count of the redacted source text.
    pub total_chars: u64,
    /// Whether more text remains beyond this page.
    pub truncated: bool,
    /// Whether secret redaction changed the rendered source text.
    pub redacted: bool,
    /// Optional advisory warning (for example when the requested source is already live in context).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Result of `skills.load`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsLoadOutput {
    /// Loaded skill detail (summary, body, metadata, and relative files).
    #[serde(flatten)]
    pub detail: SkillDetail,
}

/// Result of `skills.suggest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsSuggestOutput {
    /// Host-generated suggestion identifier.
    pub suggestion_id: SkillSuggestionId,
    /// Approved name recorded in the pending suggestion.
    pub name: SkillName,
    /// Approved description recorded in the pending suggestion.
    pub description: SkillDescription,
    /// Cited inclusive block ranges.
    pub blocks: Vec<BlockRange>,
    /// Source-session sequence observed when the suggestion was recorded.
    pub snapshot_seq: Seq,
    /// Optional advisory collision note (ADR 0023).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collision_note: Option<String>,
}

/// Typed nested SDK tool call for all ten v1 built-in tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", content = "args", rename_all = "snake_case")]
pub enum HostToolCall {
    /// `fs.read`
    #[serde(rename = "fs.read")]
    FsRead(FsReadArgs),
    /// `fs.list`
    #[serde(rename = "fs.list")]
    FsList(FsListArgs),
    /// `fs.glob`
    #[serde(rename = "fs.glob")]
    FsGlob(FsGlobArgs),
    /// `fs.grep`
    #[serde(rename = "fs.grep")]
    FsGrep(FsGrepArgs),
    /// `fs.write`
    #[serde(rename = "fs.write")]
    FsWrite(FsWriteArgs),
    /// `fs.edit`
    #[serde(rename = "fs.edit")]
    FsEdit(FsEditArgs),
    /// `shell.exec`
    #[serde(rename = "shell.exec")]
    ShellExec(ShellExecArgs),
    /// `git.status` (read-only, ADR 0054)
    #[serde(rename = "git.status")]
    GitStatus(GitStatusArgs),
    /// `git.diff` (read-only, ADR 0054)
    #[serde(rename = "git.diff")]
    GitDiff(GitDiffArgs),
    /// `git.log` (read-only, ADR 0054)
    #[serde(rename = "git.log")]
    GitLog(GitLogArgs),
    /// `git.show` (read-only, ADR 0054)
    #[serde(rename = "git.show")]
    GitShow(GitShowArgs),
    /// `ast.search` (read-only, ADR 0058)
    #[serde(rename = "ast.search")]
    AstSearch(AstSearchArgs),
    /// `ast.replace` (read-only on `dry_run=true`, write otherwise, ADR 0058)
    #[serde(rename = "ast.replace")]
    AstReplace(AstReplaceArgs),
    /// `context.stats`
    #[serde(rename = "context.stats")]
    ContextStats(ContextStatsArgs),
    /// `context.compact`
    #[serde(rename = "context.compact")]
    ContextCompact(ContextCompactArgs),
    /// `context.recall`
    #[serde(rename = "context.recall")]
    ContextRecall(ContextRecallArgs),
    /// `context.source`
    #[serde(rename = "context.source")]
    ContextSource(ContextSourceArgs),
    /// `agents.spawn_rlm`
    #[serde(rename = "agents.spawn_rlm")]
    AgentsSpawnRlm(AgentsSpawnRlmArgs),
    /// `agents.get_result`
    #[serde(rename = "agents.get_result")]
    AgentsGetResult(AgentsGetResultArgs),
    /// `agents.cancel`
    #[serde(rename = "agents.cancel")]
    AgentsCancel(AgentsCancelArgs),
    /// `agents.set_result`
    #[serde(rename = "agents.set_result")]
    AgentsSetResult(AgentsSetResultArgs),
    /// `agents.list_models`
    #[serde(rename = "agents.list_models")]
    AgentsListModels(AgentsListModelsArgs),
    /// `agents.list_agents`
    #[serde(rename = "agents.list_agents")]
    AgentsListAgents(AgentsListAgentsArgs),
    /// `swarm.post`
    #[serde(rename = "swarm.post")]
    SwarmPost(SwarmPostArgs),
    /// `swarm.read`
    #[serde(rename = "swarm.read")]
    SwarmRead(SwarmReadArgs),
    /// `skills.load`
    #[serde(rename = "skills.load")]
    SkillsLoad(SkillsLoadArgs),
    /// `skills.suggest`
    #[serde(rename = "skills.suggest")]
    SkillsSuggest(SkillsSuggestArgs),
}

/// Logged arguments for `agents.spawn_rlm` (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsSpawnRlmArgs {
    /// Task prompt delegated to the child.
    pub prompt: String,
    /// Optional requested subagent roster name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<SubagentName>,
    /// Optional short role describing what this worker owns on the peer roster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<SubagentRole>,
    /// Optional structured context reference (inline `<= 64 KiB` or blob-backed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<DataPayloadRef>,
    /// Optional configured model selector (display name, `provider/display_name`, or wire id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelSelector>,
    /// Optional configured reasoning effort override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningLevel>,
    /// Workspace isolation mode (`inherit` or `worktree`).
    #[serde(default)]
    pub workspace: WorkspaceRequest,
    /// Mutually exclusive history seed (`Fresh`, `Fork`, or `Resume`).
    #[serde(default)]
    pub seed: SpawnSeedRequest,
    /// Whether this child participates in the root Swarm Board.
    #[serde(default)]
    pub board: BoardParticipation,
    /// Optional narrowed permission mode (`<= caller`'s active permission mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<PermissionMode>,
    /// Optional explicit compaction handoff when swapping models on `resume`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compact_handoff: bool,
    /// Optional step limit override for this invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<NonZeroU32>,
    /// Optional strictly positive wall-clock timeout serialized as `timeout_ms` (`>= 1 ms`).
    #[serde(
        default,
        rename = "timeout_ms",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout: Option<PositiveDuration>,
}

/// Logged result for `agents.spawn_rlm` (ADR 0049).
///
/// Spawning is always non-blocking: the handle is returned immediately while the child runs in
/// the background.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsSpawnRlmOutput {
    /// Durable child session identifier (pass to `resume`, `get_result`, or `cancel`).
    pub agent_id: SessionId,
    /// Resolved (auto-deduplicated) subagent roster name.
    pub name: SubagentName,
    /// Optional short role describing what this worker owns on the peer roster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<SubagentRole>,
    /// Current execution state (`running` immediately after spawn).
    pub status: AgentRunStatus,
    /// Display name of the resolved model serving the child.
    pub model: String,
    /// Resolved reasoning effort level, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningLevel>,
    /// Workspace mode (`inherit` or `worktree`).
    pub workspace: WorkspaceRequest,
    /// Worktree branch name, when the child runs in an isolated git worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<GitBranchName>,
    /// Effective permission mode enforced for the child.
    pub permission_mode: PermissionMode,
    /// Whether the child participates in the root Swarm Board.
    pub board: BoardParticipation,
}

/// Logged arguments for `agents.get_result` (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsGetResultArgs {
    /// Durable child session identifier.
    pub agent_id: SessionId,
}

/// Logged result for `agents.get_result` (ADR 0049).
#[serde_as]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsGetResultOutput {
    /// Durable child session identifier.
    pub agent_id: SessionId,
    /// Roster name of the child.
    pub name: SubagentName,
    /// `running` while the child is actively running a turn, otherwise its latest terminal status.
    pub status: AgentRunStatus,
    /// Latest settled turn's final assistant text (`None` while running with no settled turn; may be from an earlier turn when `status` is `running`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Latest settled structured result payload (`None` when the child returned text only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<DataPayloadRef>,
    /// Worktree branch name, when the child owns one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<GitBranchName>,
    /// Typed diff summary relative to the worktree base commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_summary: Option<WorktreeDiffSummary>,
    /// Aggregated exact provider usage across the child's latest settled invocation.
    pub usage: UsageStats,
    /// Wall-clock duration serialized as `duration_ms`.
    #[serde_as(as = "DurationMilliSeconds<u64>")]
    #[serde(rename = "duration_ms")]
    pub duration: Duration,
}

/// Logged arguments for `agents.cancel` (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsCancelArgs {
    /// Durable child session identifier whose subtree should be cancelled.
    pub agent_id: SessionId,
}

/// Logged result for `agents.cancel` (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsCancelOutput {
    /// Durable child session identifier targeted for cancellation.
    pub agent_id: SessionId,
    /// Whether the target child session (or any descendant) was cancelled.
    pub cancelled: bool,
    /// Number of descendant child sessions cancelled with it.
    pub descendants_cancelled: u32,
}

/// Logged arguments for `agents.set_result` (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsSetResultArgs {
    /// Structured result payload reference stored for the parent (inline `<= 64 KiB` or blob).
    pub value: DataPayloadRef,
}

/// Logged result for `agents.set_result` (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsSetResultOutput {
    /// Confirmed payload reference (bytes, shape, inline or blob digest).
    pub stored: DataPayloadRef,
}

/// Logged arguments for `agents.list_models` (ADR 0049).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsListModelsArgs {}

/// One RLM-eligible model entry returned by `agents.list_models`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RlmModelEntry {
    /// Single unambiguous copyable selector to pass to `model=`.
    pub selector: ModelSelector,
    /// Provider display name.
    pub provider: String,
    /// Provider configuration id.
    pub provider_id: ProviderId,
    /// Whether this model is the effective default when `model=` is omitted.
    pub is_default: bool,
    /// Supported reasoning effort levels (empty when unsupported).
    #[serde(default)]
    pub reasoning_levels: Vec<ReasoningLevel>,
    /// Default reasoning effort level, when supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning: Option<ReasoningLevel>,
    /// Effective model context window `W`.
    pub context_window: NonZeroU64,
    /// Whether the model accepts image input.
    pub image_input: bool,
    /// Per-model concurrent request cap (`None` = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_requests: Option<NonZeroU32>,
}

/// Logged result for `agents.list_models` (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsListModelsOutput {
    /// RLM-eligible configured tool-calling models available to `spawn_rlm`.
    pub models: Vec<RlmModelEntry>,
}

/// Logged arguments for `agents.list_agents` (ADR 0049).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsListAgentsArgs {}

/// One durable child subagent entry returned by `agents.list_agents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RlmAgentEntry {
    /// Durable child session identifier (pass to `spawn_rlm(resume=...)`).
    pub agent_id: SessionId,
    /// Roster name of the child.
    pub name: SubagentName,
    /// Optional short role describing what this worker owns on the peer roster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<SubagentRole>,
    /// Nesting depth (`>= 1`).
    pub depth: SubagentDepth,
    /// Whether this child is currently executing an active turn.
    pub active: bool,
    /// Last recorded terminal status (`None` while running or if never settled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<SubagentStatus>,
    /// Display name of the child's last recorded model (when known from its event log).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Whether that last recorded model is still configured and enabled for RLM subagents.
    pub model_configured: bool,
    /// Last recorded reasoning effort level, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningLevel>,
    /// Workspace mode (`inherit` or `worktree`).
    pub workspace: WorkspaceRequest,
    /// Dedicated git branch when `workspace == Worktree`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<GitBranchName>,
    /// Last recorded permission mode for this child, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    /// Whether this child participates in the root Swarm Board.
    pub board: BoardParticipation,
    /// Exact cumulative provider token usage for this child session across all recorded requests.
    #[serde(default)]
    pub usage: UsageStats,
    /// Live zero-transcript heartbeat (`steps`, `elapsed_ms`, `last_tool`).
    #[serde(flatten)]
    pub heartbeat: SubagentHeartbeat,
}

/// Logged result for `agents.list_agents` (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsListAgentsOutput {
    /// Known child sessions in the current root session tree.
    pub agents: Vec<RlmAgentEntry>,
    /// Aggregate exact provider usage across the root session plus all descendant child sessions.
    #[serde(default)]
    pub tree_usage: UsageStats,
}

/// Logged arguments for `swarm.post` (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmPostArgs {
    /// Board post body text; `@lead`, `@all`, and `@<name>` mentions are parsed and dispatched.
    pub body: String,
    /// Optional existing Swarm Board post id this post replies to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<SwarmPostId>,
}

/// Logged result for `swarm.post` (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmPostOutput {
    /// Host-generated board post identifier.
    pub post_id: SwarmPostId,
    /// Root-log sequence number assigned to the durable `swarm/post` event.
    pub seq: Seq,
    /// Parsed mention targets.
    pub mentions: Vec<SwarmMention>,
}

/// Logged arguments for `swarm.read` (ADR 0049).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmReadArgs {
    /// Return posts with `seq > since_seq` when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<Seq>,
    /// Maximum number of posts to return (default 50).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<NonZeroU32>,
    /// When true, return posts authored by the caller, mentioning the caller or `@all`, or replying
    /// directly to a post authored by the caller.
    #[serde(default)]
    pub for_me: bool,
    /// When supplied, return the referenced post plus its replies in sequence order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<SwarmPostId>,
}

/// One durable Swarm Board post returned by `swarm.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmPostEntry {
    /// Root-log sequence number of the `swarm/post` event.
    pub seq: Seq,
    /// Host-generated board post identifier.
    pub post_id: SwarmPostId,
    /// Session that authored the post.
    pub author_session_id: SessionId,
    /// Typed author identity.
    pub author: SwarmAuthor,
    /// Post body text.
    pub body: String,
    /// Parsed mention targets.
    pub mentions: Vec<SwarmMention>,
    /// Post id this post replies to, when threaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<SwarmPostId>,
}

/// Logged result for `swarm.read` (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmReadOutput {
    /// Board posts in deterministic sequence order.
    pub posts: Vec<SwarmPostEntry>,
}

impl HostToolCall {
    /// Returns the canonical dotted tool name.
    ///
    /// # Panics
    ///
    /// Panics only if a canonical literal tool name were empty, which cannot happen.
    #[expect(
        clippy::unwrap_used,
        reason = "canonical tool names are non-empty literals"
    )]
    #[must_use]
    pub fn tool_name(&self) -> ToolName {
        let name = match self {
            Self::FsRead(_) => "fs.read",
            Self::FsList(_) => "fs.list",
            Self::FsGlob(_) => "fs.glob",
            Self::FsGrep(_) => "fs.grep",
            Self::FsWrite(_) => "fs.write",
            Self::FsEdit(_) => "fs.edit",
            Self::ShellExec(_) => "shell.exec",
            Self::GitStatus(_) => "git.status",
            Self::GitDiff(_) => "git.diff",
            Self::GitLog(_) => "git.log",
            Self::GitShow(_) => "git.show",
            Self::AstSearch(_) => "ast.search",
            Self::AstReplace(_) => "ast.replace",
            Self::ContextStats(_) => "context.stats",
            Self::ContextCompact(_) => "context.compact",
            Self::ContextRecall(_) => "context.recall",
            Self::ContextSource(_) => "context.source",
            Self::AgentsSpawnRlm(_) => "agents.spawn_rlm",
            Self::AgentsGetResult(_) => "agents.get_result",
            Self::AgentsCancel(_) => "agents.cancel",
            Self::AgentsSetResult(_) => "agents.set_result",
            Self::AgentsListModels(_) => "agents.list_models",
            Self::AgentsListAgents(_) => "agents.list_agents",
            Self::SwarmPost(_) => "swarm.post",
            Self::SwarmRead(_) => "swarm.read",
            Self::SkillsLoad(_) => "skills.load",
            Self::SkillsSuggest(_) => "skills.suggest",
        };
        ToolName::try_new(name).unwrap()
    }
}

/// Typed result of a nested SDK host tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", content = "result", rename_all = "snake_case")]
pub enum HostToolOutput {
    /// `fs.read` result.
    #[serde(rename = "fs.read")]
    FsRead(FsReadOutput),
    /// `fs.list` result.
    #[serde(rename = "fs.list")]
    FsList(FsListOutput),
    /// `fs.glob` result.
    #[serde(rename = "fs.glob")]
    FsGlob(FsGlobOutput),
    /// `fs.grep` result.
    #[serde(rename = "fs.grep")]
    FsGrep(FsGrepOutput),
    /// `fs.write` result.
    #[serde(rename = "fs.write")]
    FsWrite(FsWriteOutput),
    /// `fs.edit` result.
    #[serde(rename = "fs.edit")]
    FsEdit(FsEditOutput),
    /// `shell.exec` result.
    #[serde(rename = "shell.exec")]
    ShellExec(ShellExecOutput),
    /// `git.status` result.
    #[serde(rename = "git.status")]
    GitStatus(GitStatusOutput),
    /// `git.diff` result.
    #[serde(rename = "git.diff")]
    GitDiff(GitDiffOutput),
    /// `git.log` result.
    #[serde(rename = "git.log")]
    GitLog(GitLogOutput),
    /// `git.show` result.
    #[serde(rename = "git.show")]
    GitShow(GitShowOutput),
    /// `ast.search` result.
    #[serde(rename = "ast.search")]
    AstSearch(AstSearchOutput),
    /// `ast.replace` result.
    #[serde(rename = "ast.replace")]
    AstReplace(AstReplaceOutput),
    /// `context.stats` result.
    #[serde(rename = "context.stats")]
    ContextStats(Box<ContextStats>),
    /// `context.compact` result (updated aggregate statistics).
    #[serde(rename = "context.compact")]
    ContextCompact(Box<ContextStats>),
    /// `context.recall` result.
    #[serde(rename = "context.recall")]
    ContextRecall(ContextRecallOutput),
    /// `context.source` result.
    #[serde(rename = "context.source")]
    ContextSource(ContextSourceOutput),
    /// `agents.spawn_rlm` result.
    #[serde(rename = "agents.spawn_rlm")]
    AgentsSpawnRlm(Box<AgentsSpawnRlmOutput>),
    /// `agents.get_result` result.
    #[serde(rename = "agents.get_result")]
    AgentsGetResult(Box<AgentsGetResultOutput>),
    /// `agents.cancel` result.
    #[serde(rename = "agents.cancel")]
    AgentsCancel(AgentsCancelOutput),
    /// `agents.set_result` result.
    #[serde(rename = "agents.set_result")]
    AgentsSetResult(AgentsSetResultOutput),
    /// `agents.list_models` result.
    #[serde(rename = "agents.list_models")]
    AgentsListModels(AgentsListModelsOutput),
    /// `agents.list_agents` result.
    #[serde(rename = "agents.list_agents")]
    AgentsListAgents(AgentsListAgentsOutput),
    /// `swarm.post` result.
    #[serde(rename = "swarm.post")]
    SwarmPost(SwarmPostOutput),
    /// `swarm.read` result.
    #[serde(rename = "swarm.read")]
    SwarmRead(SwarmReadOutput),
    /// `skills.load` result.
    #[serde(rename = "skills.load")]
    SkillsLoad(Box<SkillsLoadOutput>),
    /// `skills.suggest` result.
    #[serde(rename = "skills.suggest")]
    SkillsSuggest(Box<SkillsSuggestOutput>),
}

/// Limits applied to one Python program run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLimits {
    /// Maximum combined program logs and result bytes (default 64 MiB).
    pub max_output_bytes: u64,
    /// Maximum worker memory in mebibytes (default 512).
    pub max_memory_mb: u64,
    /// Maximum host tool calls per program, including failures and denials (default 2048).
    pub max_tool_calls: u32,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            max_output_bytes: 67_108_864,
            max_memory_mb: 512,
            max_tool_calls: 2_048,
        }
    }
}

/// Specification for running one Python program in the persistent worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSpec {
    /// Python program source.
    pub program: String,
    /// Working directory for the program.
    pub cwd: PathBuf,
    /// Program timeout including nested tool waits (approval waits pause the clock).
    pub timeout: Duration,
    /// Output, memory, and tool-call limits.
    pub limits: RunLimits,
    /// Session that owns the persistent Monty worker.
    pub state_owner: SessionId,
    /// Authoritative `memory.session` entries and depth cap for this program.
    pub memory: crate::memory::MemoryRunInput,
}

/// Why a Python program failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunFailureKind {
    /// Python exception raised by the program.
    Exception,
    /// Program exceeded its timeout.
    Timeout,
    /// Program was aborted by Stop.
    Abort,
    /// Worker process exited unexpectedly.
    WorkerExit,
    /// Program returned an invalid value.
    InvalidOutput,
    /// Program exceeded its output limit.
    OutputLimit,
    /// Runtime protocol failure.
    Protocol,
}

/// Final outcome of running one Python program.
#[derive(Debug, Clone, PartialEq)]
pub enum RunOutcome {
    /// Program completed successfully; `None` is Python `None`.
    Success {
        /// Program return value converted to a deterministic value.
        value: Option<ProgramValue>,
        /// Captured program logs.
        logs: String,
    },
    /// Program failed.
    Failure {
        /// Failure category.
        kind: RunFailureKind,
        /// Human-readable failure message.
        message: String,
        /// Captured program logs.
        logs: String,
    },
}

/// The model-visible `run_code` tool name.
pub const RUN_CODE_TOOL_NAME: &str = "run_code";

/// Maximum program timeout in milliseconds (600,000 ms).
pub const MAX_PROGRAM_TIMEOUT_MS: u64 = 600_000;

/// Default program timeout in milliseconds (300,000 ms).
pub const DEFAULT_PROGRAM_TIMEOUT_MS: u64 = 300_000;

/// Maximum shell command timeout in milliseconds (600,000 ms).
pub const MAX_SHELL_TIMEOUT_MS: u64 = 600_000;

/// Default shell command timeout in milliseconds (300,000 ms).
pub const DEFAULT_SHELL_TIMEOUT_MS: u64 = 300_000;

/// Maximum shell output bytes (1 MiB).
pub const MAX_SHELL_OUTPUT_BYTES: u64 = 1_048_576;

/// Maximum model-visible tool result bytes (64 KiB).
pub const MAX_MODEL_TOOL_RESULT_BYTES: u64 = 65_536;

/// Maximum logged tool result bytes (1 MiB).
pub const MAX_LOG_TOOL_RESULT_BYTES: u64 = 1_048_576;

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(hex: &str) -> Sha256Digest {
        serde_json::from_value(serde_json::Value::String(hex.to_owned())).unwrap()
    }

    #[test]
    fn run_code_args_serialize_timeout_ms() {
        let args = RunCodeArgs {
            code: "print(1)".to_owned(),
            timeout: None,
        };
        assert_eq!(
            serde_json::to_value(&args).unwrap(),
            serde_json::json!({ "code": "print(1)" })
        );
        let parsed: RunCodeArgs =
            serde_json::from_value(serde_json::json!({ "code": "x" })).unwrap();
        assert_eq!(
            parsed,
            RunCodeArgs {
                code: "x".to_owned(),
                timeout: None
            }
        );

        let timed = RunCodeArgs {
            code: "pass".to_owned(),
            timeout: Some(Duration::from_millis(1_500)),
        };
        let value = serde_json::to_value(&timed).unwrap();
        assert_eq!(value["timeout_ms"], 1_500);
        let parsed: RunCodeArgs = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, timed);
    }

    #[test]
    fn all_ten_host_tool_calls_round_trip_with_dotted_names() {
        let calls = vec![
            (
                HostToolCall::FsRead(FsReadArgs {
                    end_line: None,
                    force: None,
                    path: "src/lib.rs".to_owned(),
                    offset: Some(1),
                    limit: Some(200),
                }),
                "fs.read",
            ),
            (HostToolCall::FsList(FsListArgs { path: None }), "fs.list"),
            (
                HostToolCall::FsGlob(FsGlobArgs {
                    pattern: "**/*.rs".to_owned(),
                    path: Some("src".to_owned()),
                    include_ignored: Some(false),
                }),
                "fs.glob",
            ),
            (
                HostToolCall::FsGrep(FsGrepArgs {
                    paths: None,
                    before_context: None,
                    after_context: None,
                    pattern: "fn ".to_owned(),
                    path: None,
                    glob: Some("*.rs".to_owned()),
                    limit: Some(200),
                    include_ignored: None,
                }),
                "fs.grep",
            ),
            (
                HostToolCall::FsWrite(FsWriteArgs {
                    path: "a.txt".to_owned(),
                    content: "hello".to_owned(),
                    expected_sha256: None,
                }),
                "fs.write",
            ),
            (
                HostToolCall::FsEdit(FsEditArgs {
                    path: "a.txt".to_owned(),
                    old_string: Some("hello".to_owned()),
                    new_string: Some("world".to_owned()),
                    replace_all: Some(true),
                    edits: None,
                    expected_sha256: None,
                }),
                "fs.edit",
            ),
            (
                HostToolCall::ShellExec(ShellExecArgs {
                    command: "ls".to_owned(),
                    cwd: None,
                    timeout_ms: Some(1_000),
                }),
                "shell.exec",
            ),
            (
                HostToolCall::ContextStats(ContextStatsArgs::default()),
                "context.stats",
            ),
            (
                HostToolCall::ContextCompact(ContextCompactArgs {
                    ranges: Some(vec![ContextCompactRange {
                        from: BlockId(0),
                        to: BlockId(3),
                        drop_tool_results: Some(true),
                        remove_block: Some(true),
                        summary: Some("summary".to_owned()),
                    }]),
                    drop_images_before: Some(ImageDropCutoff::BeforeActive),
                }),
                "context.compact",
            ),
            (
                HostToolCall::ContextRecall(ContextRecallArgs {
                    block_id: BlockId(14),
                    offset: Some(0),
                    limit: Some(8_000),
                }),
                "context.recall",
            ),
            (
                HostToolCall::ContextSource(ContextSourceArgs {
                    seq: Seq(3),
                    offset: Some(0),
                    limit: Some(8_000),
                }),
                "context.source",
            ),
            (
                HostToolCall::GitStatus(GitStatusArgs {
                    include_untracked: Some(true),
                    limit: Some(50),
                }),
                "git.status",
            ),
            (
                HostToolCall::GitDiff(GitDiffArgs {
                    base: Some("HEAD~1".to_owned()),
                    target: Some("HEAD".to_owned()),
                    staged: Some(false),
                    paths: Some(vec!["src/lib.rs".to_owned()]),
                    stat_only: Some(false),
                    context_lines: Some(3),
                    max_bytes: Some(4096),
                }),
                "git.diff",
            ),
            (
                HostToolCall::GitLog(GitLogArgs {
                    limit: Some(10),
                    rev: Some("HEAD".to_owned()),
                    path: Some("src/lib.rs".to_owned()),
                    stat: Some(true),
                }),
                "git.log",
            ),
            (
                HostToolCall::GitShow(GitShowArgs {
                    rev: Some("HEAD".to_owned()),
                    path: Some("src/lib.rs".to_owned()),
                    stat_only: Some(false),
                    max_bytes: Some(4096),
                }),
                "git.show",
            ),
        ];

        for (call, name) in calls {
            assert_eq!(call.tool_name(), ToolName::try_new(name).unwrap());
            let value = serde_json::to_value(&call).unwrap();
            assert_eq!(value["tool"], name);
            assert!(value.get("args").is_some());
            let parsed: HostToolCall = serde_json::from_value(value).unwrap();
            assert_eq!(parsed, call);
        }
    }

    #[test]
    fn context_compact_serializes_string_cutoff() {
        let call = HostToolCall::ContextCompact(ContextCompactArgs {
            ranges: None,
            drop_images_before: Some(ImageDropCutoff::BeforeBlock(BlockId(5))),
        });
        let value = serde_json::to_value(&call).unwrap();
        assert_eq!(value["tool"], "context.compact");
        assert_eq!(value["args"]["drop_images_before"], "block 5");
        let parsed: HostToolCall = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, call);
    }

    #[test]
    fn host_tool_outputs_round_trip_with_dotted_names() {
        let sha = digest(&"a".repeat(64));
        let outputs = vec![
            (
                HostToolOutput::FsRead(FsReadOutput {
                    content: "fn main() {}".to_owned(),
                    start_line: 1,
                    end_line: 1,
                    total_lines: 1,
                    truncated: false,
                    sha256: sha,
                }),
                "fs.read",
            ),
            (
                HostToolOutput::FsList(FsListOutput {
                    entries: vec![FsListEntry {
                        name: "src".to_owned(),
                        kind: FsEntryKind::Dir,
                        size: None,
                    }],
                }),
                "fs.list",
            ),
            (
                HostToolOutput::FsGlob(FsGlobOutput {
                    paths: vec!["src/lib.rs".to_owned()],
                    truncated: false,
                }),
                "fs.glob",
            ),
            (
                HostToolOutput::FsGrep(FsGrepOutput {
                    matches: vec![FsGrepMatch {
                        before: None,
                        after: None,
                        path: "src/lib.rs".to_owned(),
                        line: 3,
                        text: "fn main() {}".to_owned(),
                    }],
                    truncated: false,
                }),
                "fs.grep",
            ),
            (
                HostToolOutput::FsWrite(FsWriteOutput {
                    bytes: 5,
                    lines: 1,
                    created: true,
                    diff: None,
                    sha256: sha,
                }),
                "fs.write",
            ),
            (
                HostToolOutput::FsEdit(FsEditOutput {
                    replacements: 1,
                    diff: "-a\n+b\n".to_owned(),
                    first_changed_line: Some(1),
                    sha256: sha,
                }),
                "fs.edit",
            ),
            (
                HostToolOutput::ShellExec(ShellExecOutput {
                    exit_code: Some(0),
                    stdout: "ok\n".to_owned(),
                    stderr: String::new(),
                    timed_out: false,
                }),
                "shell.exec",
            ),
            (
                HostToolOutput::ContextRecall(ContextRecallOutput {
                    block_id: BlockId(14),
                    text: "recalled".to_owned(),
                    offset: 0,
                    total_chars: 8,
                    truncated: false,
                }),
                "context.recall",
            ),
            (
                HostToolOutput::ContextSource(ContextSourceOutput {
                    source: UserMessageRef::new(Seq(3)),
                    state: SourceState::Live,
                    tag: "<historical-user-source seq=\"3\" state=\"live\">".to_owned(),
                    text: "source".to_owned(),
                    offset: 0,
                    total_chars: 6,
                    truncated: false,
                    redacted: false,
                    warning: None,
                }),
                "context.source",
            ),
            (
                HostToolOutput::GitStatus(GitStatusOutput {
                    branch: Some("main".to_owned()),
                    head_oid: Some(
                        crate::subagent::GitCommitOid::from_hex(&"a".repeat(40)).unwrap(),
                    ),
                    detached: false,
                    ahead: Some(1),
                    behind: Some(0),
                    staged: vec![GitStatusEntry {
                        path: "src/lib.rs".to_owned(),
                        status: "M".to_owned(),
                    }],
                    unstaged: vec![],
                    untracked: vec!["new.rs".to_owned()],
                    truncated: false,
                }),
                "git.status",
            ),
            (
                HostToolOutput::GitDiff(GitDiffOutput {
                    files: vec![GitDiffFile {
                        path: "src/lib.rs".to_owned(),
                        status: "M".to_owned(),
                        insertions: 2,
                        deletions: 1,
                    }],
                    patch: Some("diff --git a/src/lib.rs b/src/lib.rs\n".to_owned()),
                    truncated: false,
                    total_bytes: 36,
                }),
                "git.diff",
            ),
            (
                HostToolOutput::GitLog(GitLogOutput {
                    commits: vec![GitLogCommit {
                        oid: crate::subagent::GitCommitOid::from_hex(&"b".repeat(40)).unwrap(),
                        short_oid: "bbbbbbb".to_owned(),
                        author: "Ada <ada@example.com>".to_owned(),
                        timestamp: crate::ids::MillisTimestamp::new(
                            "2026-01-01T00:00:00.000Z".parse().unwrap(),
                        ),
                        subject: "init".to_owned(),
                        files_changed: Some(1),
                        insertions: Some(2),
                        deletions: Some(0),
                    }],
                    truncated: false,
                }),
                "git.log",
            ),
            (
                HostToolOutput::GitShow(GitShowOutput {
                    oid: crate::subagent::GitCommitOid::from_hex(&"c".repeat(40)).unwrap(),
                    short_oid: "ccccccc".to_owned(),
                    author: "Ada <ada@example.com>".to_owned(),
                    timestamp: crate::ids::MillisTimestamp::new(
                        "2026-01-01T00:00:00.000Z".parse().unwrap(),
                    ),
                    subject: "init".to_owned(),
                    body: "details\n".to_owned(),
                    files: vec![GitDiffFile {
                        path: "src/lib.rs".to_owned(),
                        status: "A".to_owned(),
                        insertions: 2,
                        deletions: 0,
                    }],
                    patch: Some("diff --git a/src/lib.rs b/src/lib.rs\n".to_owned()),
                    truncated: false,
                    total_bytes: 36,
                }),
                "git.show",
            ),
        ];

        for (output, name) in outputs {
            let value = serde_json::to_value(&output).unwrap();
            assert_eq!(value["tool"], name);
            assert!(value.get("result").is_some());
            let parsed: HostToolOutput = serde_json::from_value(value).unwrap();
            assert_eq!(parsed, output);
        }
    }

    #[test]
    fn value_type_and_descriptor_round_trip() {
        let descriptor = ToolDescriptor {
            name: ToolName::try_new("fs.read").unwrap(),
            display_name: "Read file".to_owned(),
            description: "Read a UTF-8 text file.".to_owned(),
            params: vec![
                ParamSpec {
                    name: "path".to_owned(),
                    ty: ValueType::Str,
                    required: true,
                    description: "Path to read.".to_owned(),
                },
                ParamSpec {
                    name: "offset".to_owned(),
                    ty: ValueType::Union(vec![
                        ValueType::Int,
                        ValueType::Literal(vec!["none".to_owned()]),
                    ]),
                    required: false,
                    description: "Start line.".to_owned(),
                },
            ],
            returns: ValueType::Object {
                name: "FsReadResult".to_owned(),
                fields: vec![FieldSpec {
                    name: "content".to_owned(),
                    ty: ValueType::Str,
                    required: true,
                    description: "Raw file content.".to_owned(),
                }],
            },
            annotations: ToolAnnotations {
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            version: "1".to_owned(),
        };
        let json = serde_json::to_string(&descriptor).unwrap();
        let parsed: ToolDescriptor = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, descriptor);

        let value = serde_json::to_value(ValueType::List(Box::new(ValueType::Dict(Box::new(
            ValueType::Any,
        )))))
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "kind": "list",
                "value": { "kind": "dict", "value": { "kind": "any" } }
            })
        );
    }

    #[test]
    fn run_limits_defaults_match_contract() {
        let limits = RunLimits::default();
        assert_eq!(limits.max_output_bytes, 67_108_864);
        assert_eq!(limits.max_memory_mb, 512);
        assert_eq!(limits.max_tool_calls, 2_048);
        assert_eq!(DEFAULT_PROGRAM_TIMEOUT_MS, 300_000);
        assert_eq!(MAX_PROGRAM_TIMEOUT_MS, 600_000);
        assert_eq!(MAX_MODEL_TOOL_RESULT_BYTES, 65_536);
        assert_eq!(MAX_SHELL_OUTPUT_BYTES, 1_048_576);
    }

    #[test]
    fn context_stats_outputs_round_trip() {
        use std::num::NonZeroU64;

        use crate::compaction::{CompactionPolicy, ImageAggregate};

        let policy = CompactionPolicy::default();
        let stats = ContextStats {
            last_input_tokens: None,
            last_cached_input_tokens: None,
            session_cache: crate::compaction::CacheUsage::default(),
            since_compaction_cache: crate::compaction::CacheUsage::default(),
            protected_user_seq: None,
            context_window: NonZeroU64::new(1_000_000).unwrap(),
            output_limit_tokens: NonZeroU64::new(128_000).unwrap(),
            effective_input_tokens: 869_952,
            reminder_ratio: policy.thresholds.reminder.as_ratio_of(1_000_000),
            hard_push_ratio: policy.thresholds.hard_push.as_ratio_of(1_000_000),
            enforce_ratio: policy.thresholds.enforce.as_ratio_of(1_000_000),
            complete_ratio: policy.thresholds.complete.as_ratio_of(1_000_000),
            tier_thresholds: Some(policy.thresholds.tier_thresholds(1_000_000, 869_952)),
            images: ImageAggregate::default(),
            compactable: Default::default(),
            summaries: Default::default(),
            memory: None,
            user_sources: None,
            range: None,
            chars_freed: None,
        };
        for (output, expected) in [
            (
                HostToolOutput::ContextStats(Box::new(stats.clone())),
                "context.stats",
            ),
            (
                HostToolOutput::ContextCompact(Box::new(stats)),
                "context.compact",
            ),
        ] {
            let value = serde_json::to_value(&output).unwrap();
            assert_eq!(value["tool"], expected);
            let parsed: HostToolOutput = serde_json::from_value(value).unwrap();
            assert_eq!(parsed, output);
        }
    }

    #[test]
    fn phase2b_role_swarm_and_tree_usage_fields_round_trip_and_default() {
        use crate::subagent::{
            BoardParticipation, SubagentDepth, SubagentRole, SwarmAuthor, SwarmMention,
        };

        let role = SubagentRole::try_new("  swarm runtime  ").expect("valid role");
        assert_eq!(role.as_ref(), "swarm runtime");
        let spawn_args = AgentsSpawnRlmArgs {
            prompt: "own runtime".to_owned(),
            name: None,
            role: Some(role.clone()),
            context: None,
            model: None,
            reasoning: None,
            workspace: crate::subagent::WorkspaceRequest::Inherit,
            seed: SpawnSeedRequest::Fresh,
            board: BoardParticipation::Joined,
            permissions: None,
            compact_handoff: false,
            max_steps: None,
            timeout: None,
        };
        let encoded = serde_json::to_value(&spawn_args).unwrap();
        assert_eq!(encoded["role"], serde_json::json!("swarm runtime"));
        let decoded: AgentsSpawnRlmArgs = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, spawn_args);

        let session_id = SessionId::from_u128(42);
        let child_id = SessionId::from_u128(43);
        let root_post = SwarmPostId::from_u128(100);
        let reply_post = SwarmPostId::from_u128(101);

        let post_args = SwarmPostArgs {
            body: "re: plan".to_owned(),
            reply_to: Some(root_post),
        };
        let value = serde_json::to_value(&post_args).unwrap();
        assert_eq!(value["reply_to"], serde_json::json!(root_post));
        let decoded_post: SwarmPostArgs = serde_json::from_value(value).unwrap();
        assert_eq!(decoded_post, post_args);
        let bare_post = SwarmPostArgs {
            body: "root".to_owned(),
            reply_to: None,
        };
        let bare_json = serde_json::to_value(&bare_post).unwrap();
        assert!(bare_json.get("reply_to").is_none());

        let default_read = SwarmReadArgs::default();
        assert!(!default_read.for_me);
        assert_eq!(default_read.reply_to, None);
        let read_args = SwarmReadArgs {
            since_seq: Some(Seq(3)),
            limit: NonZeroU32::new(10),
            for_me: true,
            reply_to: Some(root_post),
        };
        let read_json = serde_json::to_value(read_args).unwrap();
        let parsed_read: SwarmReadArgs = serde_json::from_value(read_json).unwrap();
        assert_eq!(parsed_read, read_args);
        let legacy_read: SwarmReadArgs =
            serde_json::from_value(serde_json::json!({"limit": 5})).unwrap();
        assert!(!legacy_read.for_me);
        assert_eq!(legacy_read.reply_to, None);

        let entry = RlmAgentEntry {
            agent_id: child_id,
            name: crate::subagent::SubagentName::try_new("worker-1").unwrap(),
            role: Some(role),
            depth: SubagentDepth::next_from(None).unwrap(),
            active: false,
            status: Some(crate::subagent::SubagentStatus::Completed),
            model: Some("mock".to_owned()),
            model_configured: true,
            reasoning: None,
            workspace: crate::subagent::WorkspaceRequest::Inherit,
            branch: None,
            permission_mode: None,
            board: BoardParticipation::Joined,
            usage: UsageStats {
                input_tokens: 120,
                output_tokens: 30,
                reasoning_tokens: None,
                cached_input_tokens: Some(40),
            },
            heartbeat: SubagentHeartbeat::default(),
        };
        let out = AgentsListAgentsOutput {
            agents: vec![entry],
            tree_usage: UsageStats {
                input_tokens: 320,
                output_tokens: 50,
                reasoning_tokens: None,
                cached_input_tokens: None,
            },
        };
        let out_json = serde_json::to_value(&out).unwrap();
        assert_eq!(out_json["tree_usage"]["input_tokens"], 320);
        assert_eq!(out_json["agents"][0]["role"], "swarm runtime");
        assert_eq!(out_json["agents"][0]["usage"]["output_tokens"], 30);
        let legacy_out: AgentsListAgentsOutput = serde_json::from_value(serde_json::json!({
            "agents": [{
                "agent_id": child_id,
                "name": "worker-1",
                "depth": 1,
                "active": false,
                "model_configured": true,
                "workspace": "inherit",
                "board": "joined",
                "steps": 0,
                "elapsed_ms": 0
            }]
        }))
        .unwrap();
        assert_eq!(legacy_out.tree_usage, UsageStats::default());
        assert_eq!(legacy_out.agents[0].usage, UsageStats::default());
        assert_eq!(legacy_out.agents[0].role, None);

        let reply_entry = SwarmPostEntry {
            seq: Seq(2),
            post_id: reply_post,
            author_session_id: session_id,
            author: SwarmAuthor::Agent {
                name: crate::subagent::SubagentName::try_new("worker-1").unwrap(),
            },
            body: "done".to_owned(),
            mentions: vec![SwarmMention::All],
            reply_to: Some(root_post),
        };
        let reply_json = serde_json::to_value(&reply_entry).unwrap();
        assert_eq!(reply_json["reply_to"], serde_json::json!(root_post));
        let parsed_reply: SwarmPostEntry = serde_json::from_value(reply_json).unwrap();
        assert_eq!(parsed_reply, reply_entry);
    }
}
