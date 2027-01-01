//! Typed contracts for the `ast.search` and `ast.replace` host tools (ADR 0058).

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Default maximum matches/changes returned by `ast.search` and `ast.replace`.
pub const AST_DEFAULT_LIMIT: u64 = 100;
/// Hard maximum `limit` allowed for `ast.search` and `ast.replace`.
pub const AST_MAX_LIMIT: u64 = 1_000;
/// Maximum number of explicit paths accepted in `paths`.
pub const AST_MAX_PATHS: usize = 64;
/// Default wall-clock timeout for one `ast.*` subprocess call (30 s).
pub const AST_DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Pattern-matching strictness level accepted by `ast-grep`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AstStrictness {
    /// Match all CST nodes exactly.
    Cst,
    /// Match all nodes except source-trivial tokens (default in `ast-grep`).
    Smart,
    /// Match only AST nodes.
    Ast,
    /// Match AST nodes ignoring comments.
    Relaxed,
    /// Match AST node signatures ignoring comments and text.
    Signature,
    /// Match text only, ignoring node kinds.
    Template,
}

impl AstStrictness {
    /// Returns the canonical CLI flag value for `--strictness=...`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cst => "cst",
            Self::Smart => "smart",
            Self::Ast => "ast",
            Self::Relaxed => "relaxed",
            Self::Signature => "signature",
            Self::Template => "template",
        }
    }
}

/// Arguments for `ast.search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AstSearchArgs {
    /// Structural `ast-grep` pattern (`$VAR` single node, `$$$VAR` variadic nodes).
    pub pattern: String,
    /// Optional language override passed as `--lang=<lang>` (auto-detected from file extension when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    /// Optional single workspace-confined file or directory path (mutually exclusive with `paths`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Optional list of up to 64 workspace-confined paths (mutually exclusive with `path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// Optional file filter glob passed as `--globs=<glob>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    /// Optional matching strictness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strictness: Option<AstStrictness>,
    /// Optional sub-node kind selector (`--selector=<kind>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// Maximum matches returned (default `100`, `1..=1_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

/// One structural AST match returned by `ast.search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AstMatch {
    /// Workspace-relative forward-slash path.
    pub path: String,
    /// 1-based start line.
    pub line: u64,
    /// 1-based end line.
    pub end_line: u64,
    /// 1-based start column.
    pub column: u64,
    /// 1-based end column.
    pub end_column: u64,
    /// Matched source text.
    pub text: String,
    /// Detected or requested language name.
    pub language: String,
    /// Captured metavariables (`$NAME` / `$$$NAME`) in deterministic key order.
    #[serde(default)]
    pub metavars: BTreeMap<String, String>,
}

/// Result of `ast.search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AstSearchOutput {
    /// Matching AST nodes up to `limit`.
    pub matches: Vec<AstMatch>,
    /// Total matches observed in the stream before truncation.
    pub total_matches: u64,
    /// Whether `matches` was capped by `limit` or output buffer limits.
    pub truncated: bool,
}

/// Arguments for `ast.replace`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AstReplaceArgs {
    /// Structural `ast-grep` pattern (`$VAR` single node, `$$$VAR` variadic nodes).
    pub pattern: String,
    /// Replacement template referencing captured metavariables (for example `new_fn($B, $A)`).
    pub rewrite: String,
    /// Optional language override passed as `--lang=<lang>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    /// Optional single workspace-confined file or directory path (mutually exclusive with `paths`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Optional list of up to 64 workspace-confined paths (mutually exclusive with `path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// Optional file filter glob passed as `--globs=<glob>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    /// Optional matching strictness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strictness: Option<AstStrictness>,
    /// Optional sub-node kind selector (`--selector=<kind>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// When `true`, preview replacements without modifying any files (default `false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
    /// Maximum preview changes returned (default `100`, `1..=1_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

/// One structural replacement preview recorded by `ast.replace`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AstReplacement {
    /// Workspace-relative forward-slash path.
    pub path: String,
    /// 1-based start line.
    pub line: u64,
    /// 1-based end line.
    pub end_line: u64,
    /// Original matched source text.
    pub before: String,
    /// Rewritten source text.
    pub after: String,
}

/// Result of `ast.replace`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AstReplaceOutput {
    /// Whether this call only previewed changes without writing files.
    pub dry_run: bool,
    /// Number of unique files matched/modified.
    pub files_changed: u64,
    /// Total matched/replaced occurrences.
    pub replacements: u64,
    /// Preview entries up to `limit`.
    pub changes: Vec<AstReplacement>,
    /// Whether `changes` was capped by `limit` or output buffer limits.
    pub truncated: bool,
}
