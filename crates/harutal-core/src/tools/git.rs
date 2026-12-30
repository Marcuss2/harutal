//! Typed contracts for the read-only `git.*` host tools (ADR 0054).

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ids::MillisTimestamp;
use crate::subagent::GitCommitOid;

/// Default `limit` for `git.status`.
pub const GIT_STATUS_DEFAULT_LIMIT: u64 = 200;
/// Maximum `limit` for `git.status`.
pub const GIT_STATUS_MAX_LIMIT: u64 = 10_000;
/// Default `limit` for `git.log`.
pub const GIT_LOG_DEFAULT_LIMIT: u64 = 20;
/// Maximum `limit` for `git.log`.
pub const GIT_LOG_MAX_LIMIT: u64 = 200;
/// Default `max_bytes` for `git.diff` and `git.show` patches (256 KiB).
pub const GIT_DEFAULT_MAX_BYTES: u64 = 262_144;
/// Maximum `max_bytes` for `git.diff` and `git.show` patches (1 MiB).
pub const GIT_MAX_BYTES: u64 = 1_048_576;
/// Default `context_lines` for `git.diff`.
pub const GIT_DEFAULT_CONTEXT_LINES: u64 = 3;
/// Maximum `context_lines` for `git.diff`.
pub const GIT_MAX_CONTEXT_LINES: u64 = 20;
/// Default wall-clock timeout for one `git.*` tool call (30 s).
pub const GIT_DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Arguments for `git.status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusArgs {
    /// Whether untracked paths are listed (default `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_untracked: Option<bool>,
    /// Maximum entries per status bucket (default `200`, `1..=10_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

/// One changed path in `git.status` `staged` or `unstaged` lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusEntry {
    /// Path relative to the repository root.
    pub path: String,
    /// Single-letter git status code (`M`, `A`, `D`, `R`, `C`, `T`, `U`, ...).
    pub status: String,
}

/// Result of `git.status` (parsed from `git status --porcelain=v2 --branch -z`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusOutput {
    /// Branch short name, or `None` when HEAD is detached.
    #[serde(default)]
    pub branch: Option<String>,
    /// Full HEAD commit OID, or `None` on an unborn branch.
    #[serde(default)]
    pub head_oid: Option<GitCommitOid>,
    /// Whether HEAD is detached.
    pub detached: bool,
    /// Commits ahead of upstream when an upstream is configured.
    #[serde(default)]
    pub ahead: Option<u64>,
    /// Commits behind upstream when an upstream is configured.
    #[serde(default)]
    pub behind: Option<u64>,
    /// Index changes (`X` status column).
    pub staged: Vec<GitStatusEntry>,
    /// Worktree changes (`Y` status column).
    pub unstaged: Vec<GitStatusEntry>,
    /// Untracked paths when `include_untracked` is true.
    pub untracked: Vec<String>,
    /// Whether any bucket exceeded `limit`.
    pub truncated: bool,
}

/// Arguments for `git.diff`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiffArgs {
    /// Base revision; alone diffs `base` against the working tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Target revision; requires `base` and diffs `base..target`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Diff index against HEAD (`--cached`); mutually exclusive with `base`/`target`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged: Option<bool>,
    /// Optional non-empty workspace-confined pathspecs (always passed after `--`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// Omit `patch` and return only per-file stats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stat_only: Option<bool>,
    /// Unified diff context lines (`0..=20`, default `3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_lines: Option<u64>,
    /// Maximum patch bytes returned (`1..=1_048_576`, default `262_144`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

/// Per-file diff statistics and status shared by `git.diff` and `git.show`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiffFile {
    /// Path relative to the repository root.
    pub path: String,
    /// Single-letter git status code (`M`, `A`, `D`, `R`, `C`, `T`, ...).
    pub status: String,
    /// Added line count (`0` for binary files).
    pub insertions: u64,
    /// Deleted line count (`0` for binary files).
    pub deletions: u64,
}

/// Result of `git.diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiffOutput {
    /// Per-file status and line counts in deterministic git diff order.
    pub files: Vec<GitDiffFile>,
    /// Unified patch text (bounded by `max_bytes`), `None` when `stat_only=True`.
    #[serde(default)]
    pub patch: Option<String>,
    /// Whether patch bytes were truncated by `max_bytes`.
    pub truncated: bool,
    /// Full untruncated raw patch size in bytes.
    pub total_bytes: u64,
}

/// Arguments for `git.log`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitLogArgs {
    /// Maximum commits returned (`1..=200`, default `20`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// Optional starting revision (default `HEAD`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// Optional workspace-confined pathspec filter (passed after `--`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Include per-commit `files_changed`/`insertions`/`deletions` stats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stat: Option<bool>,
}

/// One commit entry returned by `git.log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitLogCommit {
    /// Full commit OID.
    pub oid: GitCommitOid,
    /// Abbreviated commit OID (`%h`).
    pub short_oid: String,
    /// Author name and email (`%an <%ae>`).
    pub author: String,
    /// Author timestamp (`%aI`) at millisecond precision.
    pub timestamp: MillisTimestamp,
    /// Commit subject (`%s`).
    pub subject: String,
    /// Changed file count when `stat=True`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_changed: Option<u64>,
    /// Added lines when `stat=True` (binary files contribute `0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insertions: Option<u64>,
    /// Deleted lines when `stat=True` (binary files contribute `0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u64>,
}

/// Result of `git.log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitLogOutput {
    /// Commits in git log order (newest first for default ordering).
    pub commits: Vec<GitLogCommit>,
    /// Whether more than `limit` commits matched.
    pub truncated: bool,
}

/// Arguments for `git.show`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitShowArgs {
    /// Revision to show (default `"HEAD"`, validated and peeled to a commit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// Optional workspace-confined pathspec filter (passed after `--`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Omit `patch` and return only commit metadata and per-file stats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stat_only: Option<bool>,
    /// Maximum patch bytes returned (`1..=1_048_576`, default `262_144`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

/// Result of `git.show`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitShowOutput {
    /// Full commit OID.
    pub oid: GitCommitOid,
    /// Abbreviated commit OID (`%h`).
    pub short_oid: String,
    /// Author name and email (`%an <%ae>`).
    pub author: String,
    /// Author timestamp (`%aI`) at millisecond precision.
    pub timestamp: MillisTimestamp,
    /// Commit subject (`%s`).
    pub subject: String,
    /// Commit message body (`%b`).
    pub body: String,
    /// Per-file status and line counts.
    pub files: Vec<GitDiffFile>,
    /// Unified patch text (bounded by `max_bytes`), `None` when `stat_only=True`.
    #[serde(default)]
    pub patch: Option<String>,
    /// Whether patch bytes were truncated by `max_bytes`.
    pub truncated: bool,
    /// Full untruncated raw patch size in bytes.
    pub total_bytes: u64,
}
