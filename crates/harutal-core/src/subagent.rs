//! Strongly typed subagent, RLM, worktree, and structured data-passing domain types (ADR 0049).
//!
//! Invalid subagent states are rejected at construction: child sessions always have a non-zero
//! [`SubagentDepth`], branch names and commit OIDs are validated, mutually exclusive seed modes
//! (`Fresh` / `Fork` / `Resume`) are represented as a tagged enum, and arbitrary JSON-compatible
//! Python payloads use [`DataPayloadRef`] with inline storage up to [`INLINE_DATA_LIMIT_BYTES`]
//! and `BlobStore` offloading above that threshold.

use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use derive_more::{AsRef, Display, From};
use nutype::nutype;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::error::CoreError;
use crate::ids::{Seq, SessionId, Sha256Digest, ToolName};

/// Serialized JSON payloads at or below 64 KiB are stored inline in session events.
pub const INLINE_DATA_LIMIT_BYTES: u64 = 65_536;

/// Default hard cap for one parent-to-child `context` or child-to-parent `data` payload (8 MiB).
pub const DEFAULT_MAX_DATA_BYTES: NonZeroU64 = NonZeroU64::new(8_388_608).unwrap();

/// Maximum number of top-level dict keys sampled in [`DataShape::Dict`].
pub const MAX_DATA_SAMPLE_KEYS: usize = 12;

/// Maximum number of workspace-relative paths retained in [`WorktreeDiffSummary`].
pub const MAX_WORKTREE_DIFF_PATHS: usize = 64;

/// Maximum UTF-8 byte length of a [`SubagentName`].
pub const MAX_SUBAGENT_NAME_LEN: usize = 32;

/// Validates a canonical subagent name: 1–32 ASCII lowercase letters, digits, `-`, or `_`,
/// starting with an ASCII lowercase letter or digit, and never `"lead"` or `"all"`.
fn is_valid_subagent_name(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_SUBAGENT_NAME_LEN {
        return false;
    }
    if matches!(raw, "lead" | "all") {
        return false;
    }
    let bytes = raw.as_bytes();
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes
        .iter()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
}

/// A validated subagent roster name (1–32 lowercase `[a-z0-9-_]`, never `"lead"` or `"all"`).
#[nutype(
    validate(predicate = is_valid_subagent_name),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct SubagentName(String);

/// Maximum Unicode character count of a [`SubagentRole`].
pub const MAX_SUBAGENT_ROLE_CHARS: usize = 120;

/// Validates a single-line subagent role after trimming outer spaces: non-empty,
/// at most [`MAX_SUBAGENT_ROLE_CHARS`] Unicode characters, no control characters,
/// and no line/paragraph separators.
fn is_valid_subagent_role(raw: &str) -> bool {
    !raw.is_empty()
        && raw.chars().count() <= MAX_SUBAGENT_ROLE_CHARS
        && !raw
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
}

/// A short, trimmed, single-line role description for a subagent (`<= 120` characters,
/// no newlines or control characters), advertised to peers on the Swarm Board.
#[nutype(
    // Trim only surrounding ASCII spaces so edge newlines/tabs are never stripped before validation.
    sanitize(with = |raw: String| raw.trim_matches(' ').to_owned()),
    validate(predicate = is_valid_subagent_role),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct SubagentRole(String);

/// Validates a safe git branch name (non-empty, ASCII printable, no whitespace, `..`, `@{`,
/// leading `-`/`/`, trailing `/`/`.`/``.lock``).
fn is_valid_git_branch_name(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 255 {
        return false;
    }
    if raw.starts_with('-')
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.ends_with('.')
        || raw.ends_with(".lock")
        || raw.contains("..")
        || raw.contains("//")
        || raw.contains("@{")
        || raw == "@"
    {
        return false;
    }
    raw.bytes().all(|byte| {
        byte.is_ascii_graphic() && !matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
    })
}

/// A validated git branch name used for isolated subagent worktrees.
#[nutype(
    validate(predicate = is_valid_git_branch_name),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct GitBranchName(String);

/// A 40-character lowercase hex Git SHA-1 commit object identifier.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitCommitOid([u8; 20]);

impl GitCommitOid {
    /// Parses a strict 40-character lowercase hex commit OID.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidGitCommitOid`] when the input is not 40 lowercase hex chars.
    pub fn from_hex(hex: &str) -> Result<Self, CoreError> {
        if hex.len() != 40 {
            return Err(CoreError::InvalidGitCommitOid {
                reason: format!("expected 40 lowercase hex characters, got {}", hex.len()),
            });
        }
        if !hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(CoreError::InvalidGitCommitOid {
                reason: "commit oid must contain only lowercase hex characters".to_owned(),
            });
        }
        let mut bytes = [0u8; 20];
        const_hex::decode_to_slice(hex, &mut bytes).map_err(|error| {
            CoreError::InvalidGitCommitOid {
                reason: error.to_string(),
            }
        })?;
        Ok(Self(bytes))
    }

    /// Returns the commit OID as 40 lowercase hex characters.
    #[must_use]
    pub fn to_hex(&self) -> String {
        const_hex::encode(self.0)
    }

    /// Returns the short 8-character hex prefix suitable for display.
    #[must_use]
    pub fn short_hex(&self) -> String {
        self.to_hex()[..8].to_owned()
    }
}

impl fmt::Display for GitCommitOid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}

impl fmt::Debug for GitCommitOid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "GitCommitOid({})", self.to_hex())
    }
}

impl Serialize for GitCommitOid {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for GitCommitOid {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let hex = String::deserialize(deserializer)?;
        Self::from_hex(&hex).map_err(de::Error::custom)
    }
}

impl FromStr for GitCommitOid {
    type Err = CoreError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::from_hex(input)
    }
}

/// Non-zero nesting depth of a child subagent session (root sessions have depth 0 / `lineage: None`).
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    From,
    AsRef,
    Serialize,
    Deserialize,
)]
#[serde(transparent)]
pub struct SubagentDepth(pub NonZeroU32);

impl SubagentDepth {
    /// Creates a child depth from a non-zero `u32`.
    #[must_use]
    pub const fn new(value: NonZeroU32) -> Self {
        Self(value)
    }

    /// Returns the numeric depth value (`>= 1`).
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }

    /// Computes the depth of a direct child spawned from `parent` (`None` = root session).
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidSubagentPayload`] if depth would overflow `u32::MAX`.
    pub fn next_from(parent: Option<Self>) -> Result<Self, CoreError> {
        match parent {
            None => Ok(Self(NonZeroU32::MIN)),
            Some(current) => current.0.checked_add(1).map(Self).ok_or_else(|| {
                CoreError::InvalidSubagentPayload {
                    reason: "subagent depth overflowed u32::MAX".to_owned(),
                }
            }),
        }
    }
}

/// Whether a spawned child participates in the root session's shared Swarm Board (ADR 0049).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardParticipation {
    /// Joins the root session's shared Swarm Board (default).
    #[default]
    Joined,
    /// Explicitly isolated from the Swarm Board (`board=False`).
    Isolated,
}

impl BoardParticipation {
    /// Converts a Python `board: bool` flag into the domain enum.
    #[must_use]
    pub const fn from_bool(enabled: bool) -> Self {
        if enabled {
            Self::Joined
        } else {
            Self::Isolated
        }
    }

    /// Returns `true` when the child joins the root Swarm Board.
    #[must_use]
    pub const fn is_joined(self) -> bool {
        matches!(self, Self::Joined)
    }
}

/// Caller-requested workspace isolation mode for `tools.agents.spawn_rlm`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRequest {
    /// Share the parent's working tree (default; best for research, review, and verification).
    #[default]
    Inherit,
    /// Create an isolated git worktree on a dedicated branch.
    Worktree,
}

/// Resolved workspace binding persisted in a child session's [`SubagentLineage`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentWorkspace {
    /// Shares the parent's working directory.
    Inherit,
    /// Isolated git worktree branched from `base_commit`.
    Worktree {
        /// Dedicated git branch created for this child.
        branch: GitBranchName,
        /// Base commit OID from which the worktree branch was created.
        base_commit: GitCommitOid,
    },
}

impl SubagentWorkspace {
    /// Returns the dedicated branch name when this child owns a worktree.
    #[must_use]
    pub const fn branch(&self) -> Option<&GitBranchName> {
        match self {
            Self::Inherit => None,
            Self::Worktree { branch, .. } => Some(branch),
        }
    }
}

/// Caller-requested history seeding mode for `tools.agents.spawn_rlm`.
///
/// Mutually exclusive variants make invalid combinations (`fork=True` + `resume`) unrepresentable
/// on both Rust call sites and logged `tool/call` wire events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpawnSeedRequest {
    /// Brand-new child conversation containing only the delegated prompt and optional `context`.
    #[default]
    Fresh,
    /// Warm-prefix fork seeded from the caller's completed turns prior to the current step.
    Fork,
    /// Appends a follow-up prompt to an existing child session in the same root tree.
    Resume {
        /// Existing child session identifier being resumed.
        child_session_id: SessionId,
    },
}

/// How a child subagent's initial conversation history is seeded.
///
/// Mutually exclusive variants make invalid combinations (`fork=True` with `resume`) unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentSeed {
    /// Brand-new conversation containing only the delegated prompt and optional `context` metadata.
    Fresh,
    /// Warm-prefix fork seeded from the parent's completed turns up to `parent_seq`.
    Fork {
        /// Last parent event sequence included in the forked prefix.
        parent_seq: Seq,
    },
    /// Appends a new prompt to an existing child session in the same root tree.
    Resume {
        /// Existing child session identifier being resumed.
        child_session_id: SessionId,
    },
}

/// Terminal outcome of one `tools.agents.spawn_rlm` invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    /// Child completed normally and returned its final answer.
    Completed,
    /// Child hit its configured step cap before finishing.
    MaxStepsReached,
    /// Child exceeded its wall-clock timeout.
    TimedOut,
    /// Child was cancelled by Stop (or parent cancellation cascade).
    Cancelled,
    /// Child failed with a runtime, provider, or tool error.
    Failed,
    /// A host-enforced tree or depth budget rejected or terminated execution.
    BudgetExhausted,
}

impl SubagentStatus {
    /// Returns the canonical wire label shown in Python results and UI badges.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::MaxStepsReached => "max_steps_reached",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }
}

impl fmt::Display for SubagentStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Live-or-terminal execution state reported by `tools.agents.get_result` / `list_agents`.
///
/// [`SubagentStatus`] models terminal settlement outcomes; this enum additionally represents an
/// actively running child so tool results can report `status: "running"` without pretending a
/// running child has settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunStatus {
    /// The child is currently executing a turn.
    Running,
    /// The child completed normally.
    Completed,
    /// The child hit its configured step cap.
    MaxStepsReached,
    /// The child exceeded its wall-clock timeout.
    TimedOut,
    /// The child was cancelled.
    Cancelled,
    /// The child failed with a runtime, provider, or tool error.
    Failed,
    /// A host-enforced budget terminated the child.
    BudgetExhausted,
}

impl AgentRunStatus {
    /// Returns the canonical wire label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::MaxStepsReached => "max_steps_reached",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }
}

impl From<SubagentStatus> for AgentRunStatus {
    fn from(status: SubagentStatus) -> Self {
        match status {
            SubagentStatus::Completed => Self::Completed,
            SubagentStatus::MaxStepsReached => Self::MaxStepsReached,
            SubagentStatus::TimedOut => Self::TimedOut,
            SubagentStatus::Cancelled => Self::Cancelled,
            SubagentStatus::Failed => Self::Failed,
            SubagentStatus::BudgetExhausted => Self::BudgetExhausted,
        }
    }
}

impl fmt::Display for AgentRunStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Who authored one Swarm Board post.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SwarmAuthor {
    /// The root session acting as the board lead.
    Lead,
    /// A named joined child subagent.
    Agent {
        /// Roster name of the posting child.
        name: SubagentName,
    },
}

/// One `@mention` target parsed from a Swarm Board post body.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SwarmMention {
    /// `@lead` addresses the root session.
    Lead,
    /// `@all` addresses every joined session except the author.
    All,
    /// `@<name>` addresses one joined child by roster name.
    Agent {
        /// Roster name addressed by the mention.
        name: SubagentName,
    },
}

impl SwarmMention {
    /// Returns the addressed child roster name for `@<name>` mentions.
    #[must_use]
    pub const fn target_name(&self) -> Option<&SubagentName> {
        match self {
            Self::Agent { name } => Some(name),
            Self::Lead | Self::All => None,
        }
    }
}

/// Zero-transcript live heartbeat reported by `tools.agents.list_agents` for a child session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentHeartbeat {
    /// Number of model steps started in the child's current/last turn.
    pub steps: u32,
    /// Elapsed wall-clock time serialized as `elapsed_ms`.
    #[serde(rename = "elapsed_ms", with = "crate::ids::duration_millis")]
    pub elapsed: Duration,
    /// Canonical tool name of the most recent host tool call, when one occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<ToolName>,
}

/// Deterministically deduplicates a requested subagent name against names already in use.
///
/// Returns `requested` unchanged when free, otherwise `name-2`, `name-3`, ... truncating the stem
/// as needed to stay within [`MAX_SUBAGENT_NAME_LEN`].
#[must_use]
pub fn deduplicate_subagent_name(
    requested: &SubagentName,
    is_taken: impl Fn(&SubagentName) -> bool,
) -> SubagentName {
    if !is_taken(requested) {
        return requested.clone();
    }
    let mut suffix_number: u64 = 2;
    loop {
        let suffix = format!("-{suffix_number}");
        let max_stem = MAX_SUBAGENT_NAME_LEN.saturating_sub(suffix.len()).max(1);
        let stem: String = requested.as_ref().chars().take(max_stem).collect();
        let candidate = format!("{stem}{suffix}");
        if let Ok(name) = SubagentName::try_new(candidate)
            && !is_taken(&name)
        {
            return name;
        }
        suffix_number = suffix_number.saturating_add(1);
    }
}

/// Strategy for `CARGO_TARGET_DIR` inside isolated git worktrees (ADR 0049).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeCargoTarget {
    /// Share `<root_workspace>/target` across worktrees (opt-in only for non-overlapping crates
    /// or serial builds; concurrent edits to the same crate can cross-link stale `.rmeta` files).
    Shared,
    /// Give each worktree its own `CARGO_TARGET_DIR=<worktree>/target` (default: prevents
    /// cross-worktree `.rmeta`/`.rlib` clobbering and stale `CARGO_MANIFEST_DIR` paths in test
    /// binaries; pairs automatically with `RUSTC_WRAPPER=<sccache>` when `sccache` is on `PATH`).
    #[default]
    Isolated,
}

impl WorktreeCargoTarget {
    /// Returns the canonical wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Isolated => "isolated",
        }
    }
}

impl fmt::Display for WorktreeCargoTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Structural metadata summarizing an arbitrary JSON-compatible Python value without dumping its body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DataShape {
    /// Python `None` / JSON `null`.
    Null,
    /// Python `bool`.
    Bool,
    /// Python `int`.
    Int,
    /// Python `float`.
    Float,
    /// Python `str` with exact Unicode character count.
    Str {
        /// Exact Unicode character count.
        chars: u64,
    },
    /// Python `list` with element count.
    List {
        /// Number of elements in the list.
        len: u64,
    },
    /// Python `dict` with key count and bounded sample of top-level keys.
    Dict {
        /// Total number of top-level keys.
        len: u64,
        /// Up to [`MAX_DATA_SAMPLE_KEYS`] top-level keys in deterministic order.
        sample_keys: Vec<String>,
    },
}

impl DataShape {
    /// Computes deterministic shape metadata from a JSON value.
    #[must_use]
    pub fn from_value(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Bool,
            Value::Number(number) => {
                if number.is_i64() || number.is_u64() {
                    Self::Int
                } else {
                    Self::Float
                }
            }
            Value::String(text) => Self::Str {
                chars: u64::try_from(text.chars().count()).unwrap_or(u64::MAX),
            },
            Value::Array(items) => Self::List {
                len: u64::try_from(items.len()).unwrap_or(u64::MAX),
            },
            Value::Object(map) => Self::Dict {
                len: u64::try_from(map.len()).unwrap_or(u64::MAX),
                sample_keys: map.keys().take(MAX_DATA_SAMPLE_KEYS).cloned().collect(),
            },
        }
    }

    /// Formats a concise human- and model-readable type/shape summary.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Null => "None".to_owned(),
            Self::Bool => "bool".to_owned(),
            Self::Int => "int".to_owned(),
            Self::Float => "float".to_owned(),
            Self::Str { chars } => format!("str ({chars} chars)"),
            Self::List { len } => format!("list ({len} items)"),
            Self::Dict { len, sample_keys } => {
                if sample_keys.is_empty() {
                    format!("dict ({len} keys)")
                } else if (*len as usize) > sample_keys.len() {
                    format!("dict ({len} keys; sample: {}, ...)", sample_keys.join(", "))
                } else {
                    format!("dict ({len} keys: {})", sample_keys.join(", "))
                }
            }
        }
    }
}

/// Validated inline JSON-compatible Python payload whose `bytes` and `shape` stay synchronized
/// with `value` by construction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InlineDataPayload {
    value: Value,
    bytes: u64,
    shape: DataShape,
}

impl InlineDataPayload {
    /// Wraps a JSON-compatible value and computes its exact UTF-8 JSON byte length and [`DataShape`].
    ///
    /// Note: callers transporting an un-offloaded payload from the runtime into `ToolPipeline` use
    /// this constructor before `ToolPipeline` redacts and offloads payloads `> 64 KiB` into `BlobStore`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidSubagentPayload`] when JSON serialization fails.
    pub fn from_value(value: Value) -> Result<Self, CoreError> {
        let encoded =
            serde_json::to_vec(&value).map_err(|error| CoreError::InvalidSubagentPayload {
                reason: format!("failed to serialize inline data payload: {error}"),
            })?;
        let bytes = u64::try_from(encoded.len()).unwrap_or(u64::MAX);
        let shape = DataShape::from_value(&value);
        Ok(Self {
            value,
            bytes,
            shape,
        })
    }

    /// Wraps a JSON-compatible value and enforces the [`INLINE_DATA_LIMIT_BYTES`] (`<= 64 KiB`) cap.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidSubagentPayload`] when serialization fails or the payload exceeds
    /// [`INLINE_DATA_LIMIT_BYTES`].
    pub fn new_bounded(value: Value) -> Result<Self, CoreError> {
        let payload = Self::from_value(value)?;
        if payload.bytes > INLINE_DATA_LIMIT_BYTES {
            return Err(CoreError::InvalidSubagentPayload {
                reason: format!(
                    "inline data payload is {} bytes, exceeding the {INLINE_DATA_LIMIT_BYTES}-byte inline limit",
                    payload.bytes
                ),
            });
        }
        Ok(payload)
    }

    /// Borrows the underlying JSON value.
    #[must_use]
    pub const fn value(&self) -> &Value {
        &self.value
    }

    /// Consumes the inline payload and returns the underlying JSON value.
    #[must_use]
    pub fn into_value(self) -> Value {
        self.value
    }

    /// Returns the exact UTF-8 JSON byte length of `value`.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Returns the synchronized structural [`DataShape`] of `value`.
    #[must_use]
    pub const fn shape(&self) -> &DataShape {
        &self.shape
    }

    /// Mutates the underlying JSON value in place and immediately recomputes `bytes` and `shape`
    /// so metadata can never drift out of sync.
    pub fn map_value(&mut self, mutate: impl FnOnce(&mut Value)) {
        mutate(&mut self.value);
        if let Ok(encoded) = serde_json::to_vec(&self.value) {
            self.bytes = u64::try_from(encoded.len()).unwrap_or(u64::MAX);
        }
        self.shape = DataShape::from_value(&self.value);
    }
}

impl<'de> Deserialize<'de> for InlineDataPayload {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawInline {
            value: Value,
            #[serde(default)]
            bytes: Option<u64>,
            #[serde(default)]
            shape: Option<DataShape>,
        }
        let raw = RawInline::deserialize(deserializer)?;
        let built = Self::from_value(raw.value).map_err(de::Error::custom)?;
        if let Some(declared_bytes) = raw.bytes
            && declared_bytes != built.bytes
        {
            return Err(de::Error::custom(format!(
                "inline payload declared {declared_bytes} bytes but serialized value is {} bytes",
                built.bytes
            )));
        }
        if let Some(declared_shape) = raw.shape
            && declared_shape != built.shape
        {
            return Err(de::Error::custom(
                "inline payload shape does not match serialized value",
            ));
        }
        Ok(built)
    }
}

/// Reference to an arbitrary JSON-compatible Python data payload passed between parent and child.
///
/// Payloads `<= 64 KiB` serialize inline; larger payloads are stored once in the content-addressed
/// `BlobStore` and referenced by SHA-256 digest so JSONL session logs never duplicate megabytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DataPayloadRef {
    /// Small payload (`<= 64 KiB`) stored inline in the event log with synchronized metadata.
    Inline(InlineDataPayload),
    /// Large payload (`> 64 KiB`) stored once in `BlobStore`.
    Blob {
        /// Content-addressed SHA-256 digest of the UTF-8 JSON bytes.
        digest: Sha256Digest,
        /// Exact serialized UTF-8 JSON byte length (always `> 0`).
        bytes: NonZeroU64,
        /// Structural shape metadata.
        shape: DataShape,
    },
}

impl DataPayloadRef {
    /// Returns the inline JSON value when stored inline, or `None` when blob-backed.
    #[must_use]
    pub const fn inline_value(&self) -> Option<&Value> {
        match self {
            Self::Inline(inline) => Some(inline.value()),
            Self::Blob { .. } => None,
        }
    }

    /// Returns the exact serialized JSON byte length of the payload.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        match self {
            Self::Inline(inline) => inline.bytes(),
            Self::Blob { bytes, .. } => bytes.get(),
        }
    }

    /// Returns the structural shape metadata of the payload.
    #[must_use]
    pub const fn shape(&self) -> &DataShape {
        match self {
            Self::Inline(inline) => inline.shape(),
            Self::Blob { shape, .. } => shape,
        }
    }

    /// Returns `true` when the payload is stored in `BlobStore`.
    #[must_use]
    pub const fn is_blob(&self) -> bool {
        matches!(self, Self::Blob { .. })
    }

    /// Formats constant-size RLM metadata suitable for a child's initial prompt without dumping the body.
    #[must_use]
    pub fn prompt_metadata_summary(&self) -> String {
        let storage = match self {
            Self::Inline(_) => "inline",
            Self::Blob { .. } => "blob-backed",
        };
        format!(
            "{} ({} bytes, {storage})",
            self.shape().describe(),
            self.bytes()
        )
    }
}

/// Typed diff summary produced when a worktree subagent settles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeDiffSummary {
    /// Total number of modified, added, or deleted files relative to `base_commit`.
    pub files_changed: u32,
    /// Total inserted lines.
    pub insertions: u64,
    /// Total deleted lines.
    pub deletions: u64,
    /// Up to [`MAX_WORKTREE_DIFF_PATHS`] workspace-relative changed file paths.
    pub paths: Vec<PathBuf>,
}

/// Lineage metadata persisted in a child session's header (`SessionHeader::lineage`).
///
/// Grouping all child-session fields into one struct ensures root sessions (`lineage: None`)
/// cannot carry stray depth, branch, or parent fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SubagentLineage {
    /// Top-level root session that owns this subagent tree.
    pub root_session_id: SessionId,
    /// Immediate parent session that spawned this child.
    pub parent_session_id: SessionId,
    /// Nesting depth (`>= 1`).
    pub depth: SubagentDepth,
    /// Validated roster name of this child.
    pub name: SubagentName,
    /// Optional short role description of what this child owns on the peer roster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<SubagentRole>,
    /// Workspace binding (`Inherit` or isolated `Worktree`).
    pub workspace: SubagentWorkspace,
    /// Whether this child participates in the root Swarm Board.
    #[serde(default)]
    pub board: BoardParticipation,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_name_validates_syntax_and_reserved_names() {
        assert!(SubagentName::try_new("impl-1").is_ok());
        assert!(SubagentName::try_new("reviewer_a").is_ok());
        assert!(SubagentName::try_new("0worker").is_ok());
        assert!(SubagentName::try_new("").is_err());
        assert!(SubagentName::try_new("lead").is_err());
        assert!(SubagentName::try_new("all").is_err());
        assert!(SubagentName::try_new("-bad").is_err());
        assert!(SubagentName::try_new("Upper").is_err());
        assert!(SubagentName::try_new("has space").is_err());
        assert!(SubagentName::try_new("a".repeat(33)).is_err());
    }

    #[test]
    fn subagent_role_trims_caps_length_and_rejects_multiline_or_control() {
        let role = SubagentRole::try_new("  core runtime / compaction  ").expect("trimmed role");
        assert_eq!(role.as_ref(), "core runtime / compaction");
        assert!(SubagentRole::try_new("").is_err());
        assert!(SubagentRole::try_new("   \t  ").is_err());
        assert!(SubagentRole::try_new("a\nb").is_err());
        assert!(SubagentRole::try_new("trailing\n").is_err());
        assert!(SubagentRole::try_new("\nleading").is_err());
        assert!(SubagentRole::try_new("\ttabbed").is_err());
        assert!(SubagentRole::try_new("tabbed\t").is_err());
        assert!(SubagentRole::try_new("a\rb").is_err());
        assert!(SubagentRole::try_new("a\u{2028}b").is_err());
        assert!(SubagentRole::try_new("a\0b").is_err());
        assert!(SubagentRole::try_new("a\u{7f}b").is_err());
        assert!(SubagentRole::try_new("role\twith tab").is_err());

        let exactly_120 = "é".repeat(MAX_SUBAGENT_ROLE_CHARS);
        let ok = SubagentRole::try_new(format!("  {exactly_120}  ")).expect("120 chars");
        assert_eq!(ok.as_ref().chars().count(), MAX_SUBAGENT_ROLE_CHARS);
        assert!(SubagentRole::try_new("é".repeat(MAX_SUBAGENT_ROLE_CHARS + 1)).is_err());

        let lineage = SubagentLineage {
            root_session_id: SessionId::from_u128(1),
            parent_session_id: SessionId::from_u128(2),
            depth: SubagentDepth::next_from(None).unwrap(),
            name: SubagentName::try_new("impl-1").unwrap(),
            role: Some(role.clone()),
            workspace: SubagentWorkspace::Inherit,
            board: BoardParticipation::Joined,
        };
        let encoded = serde_json::to_value(&lineage).expect("serialize lineage");
        assert_eq!(
            encoded["role"],
            serde_json::json!("core runtime / compaction")
        );
        let decoded: SubagentLineage =
            serde_json::from_value(encoded).expect("deserialize lineage");
        assert_eq!(decoded, lineage);

        let no_role = SubagentLineage {
            role: None,
            ..lineage
        };
        let encoded_none = serde_json::to_value(&no_role).expect("serialize lineage without role");
        assert!(encoded_none.get("role").is_none());
        let legacy_json = serde_json::json!({
            "root_session_id": no_role.root_session_id,
            "parent_session_id": no_role.parent_session_id,
            "depth": no_role.depth,
            "name": no_role.name,
            "workspace": no_role.workspace,
            "board": no_role.board,
        });
        let from_legacy: SubagentLineage =
            serde_json::from_value(legacy_json).expect("legacy lineage without role");
        assert_eq!(from_legacy.role, None);
    }

    #[test]
    fn subagent_name_deduplicates_deterministically_with_truncation() {
        let base = SubagentName::try_new("reviewer").unwrap();
        let mut taken = std::collections::BTreeSet::new();
        let first = deduplicate_subagent_name(&base, |name| taken.contains(name));
        assert_eq!(first.as_ref(), "reviewer");
        taken.insert(first);
        let second = deduplicate_subagent_name(&base, |name| taken.contains(name));
        assert_eq!(second.as_ref(), "reviewer-2");
        taken.insert(second);
        let third = deduplicate_subagent_name(&base, |name| taken.contains(name));
        assert_eq!(third.as_ref(), "reviewer-3");

        let long = SubagentName::try_new("a".repeat(32)).unwrap();
        let mut long_taken = std::collections::BTreeSet::new();
        long_taken.insert(long.clone());
        let deduped = deduplicate_subagent_name(&long, |name| long_taken.contains(name));
        assert!(deduped.as_ref().len() <= MAX_SUBAGENT_NAME_LEN);
        assert!(deduped.as_ref().ends_with("-2"));
        assert!(SubagentName::try_new(deduped.as_ref()).is_ok());
    }

    #[test]
    fn git_branch_and_commit_oid_validate_strictly() {
        assert!(GitBranchName::try_new("harutal/019abc/impl-1").is_ok());
        assert!(GitBranchName::try_new("").is_err());
        assert!(GitBranchName::try_new("-flag").is_err());
        assert!(GitBranchName::try_new("a..b").is_err());
        assert!(GitBranchName::try_new("a b").is_err());
        assert!(GitBranchName::try_new("branch.lock").is_err());

        let oid = GitCommitOid::from_hex(&"a".repeat(40)).expect("valid 40-char lowercase hex");
        assert_eq!(oid.short_hex(), "aaaaaaaa");
        assert!(GitCommitOid::from_hex(&"A".repeat(40)).is_err());
        assert!(GitCommitOid::from_hex("abc").is_err());
    }

    #[test]
    fn data_shape_and_payload_ref_round_trip() {
        let value = serde_json::json!({"b": 1, "a": [1, 2, 3]});
        let shape = DataShape::from_value(&value);
        assert_eq!(
            shape,
            DataShape::Dict {
                len: 2,
                sample_keys: vec!["a".to_owned(), "b".to_owned()],
            }
        );
        let inline =
            DataPayloadRef::Inline(InlineDataPayload::new_bounded(value).expect("valid inline"));
        let encoded = serde_json::to_value(&inline).expect("serialize inline ref");
        assert_eq!(encoded["kind"], "inline");
        let decoded: DataPayloadRef = serde_json::from_value(encoded).expect("deserialize inline");
        assert_eq!(decoded, inline);

        // Tampering with declared byte count or shape must fail deserialization.
        let bad = serde_json::json!({
            "kind": "inline",
            "value": {"a": 1},
            "bytes": 999,
            "shape": {"kind": "dict", "len": 1, "sample_keys": ["a"]}
        });
        assert!(serde_json::from_value::<DataPayloadRef>(bad).is_err());

        let blob = DataPayloadRef::Blob {
            digest: Sha256Digest::from_bytes(b"payload"),
            bytes: NonZeroU64::new(70_000).expect("non-zero"),
            shape,
        };
        let encoded_blob = serde_json::to_value(&blob).expect("serialize blob ref");
        assert_eq!(encoded_blob["kind"], "blob");
        let decoded_blob: DataPayloadRef =
            serde_json::from_value(encoded_blob).expect("deserialize blob");
        assert_eq!(decoded_blob, blob);

        assert_eq!(SubagentDepth::next_from(None).unwrap().get(), 1);
        assert_eq!(
            SubagentDepth::next_from(Some(SubagentDepth::next_from(None).unwrap()))
                .unwrap()
                .get(),
            2
        );
    }
}
