//! Read-only `git.*` host tools (ADR 0054).

use harutal_core::error::ToolError;
use harutal_core::ids::ToolName;
use harutal_core::tools::{
    FieldSpec, HostToolCall, HostToolOutput, ParamSpec, ToolAnnotations, ToolDescriptor, ValueType,
};
use harutal_core::traits::CancelToken;
use tokio::time::Duration;

use crate::policy::PolicyEngine;
use crate::redactor::SecretRedactor;

/// Default timeout applied to `git` subprocess invocations.
pub const GIT_EXECUTOR_DEFAULT_TIMEOUT: Duration = Duration::from_millis(30_000);

#[expect(
    clippy::expect_used,
    reason = "canonical git tool names are non-empty literals"
)]
fn tool_name(name: &str) -> ToolName {
    ToolName::try_new(name.to_owned()).expect("canonical git tool names are non-empty")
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

fn descriptor(
    name: &str,
    description: &str,
    params: Vec<ParamSpec>,
    returns: ValueType,
) -> ToolDescriptor {
    ToolDescriptor {
        name: tool_name(name),
        display_name: name.to_owned(),
        description: description.to_owned(),
        params,
        returns,
        annotations: ToolAnnotations {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        version: "1".to_owned(),
    }
}

fn diff_file_type() -> ValueType {
    object(
        "GitDiffFile",
        vec![
            field(
                "path",
                ValueType::Str,
                true,
                "Path relative to the repository root.",
            ),
            field(
                "status",
                ValueType::Str,
                true,
                "Single-letter git status code (M, A, D, R, C, T, ...).",
            ),
            field(
                "insertions",
                ValueType::Int,
                true,
                "Added line count (0 for binary files).",
            ),
            field(
                "deletions",
                ValueType::Int,
                true,
                "Deleted line count (0 for binary files).",
            ),
        ],
    )
}

fn descriptors_inner() -> Vec<ToolDescriptor> {
    let git_status_entry = || {
        object(
            "GitStatusEntry",
            vec![
                field(
                    "path",
                    ValueType::Str,
                    true,
                    "Path relative to repository root.",
                ),
                field(
                    "status",
                    ValueType::Str,
                    true,
                    "Single-letter git status code.",
                ),
            ],
        )
    };
    vec![
        descriptor(
            "git.status",
            "Read git branch/HEAD state and staged, unstaged, and untracked changes without modifying anything.",
            vec![
                param(
                    "include_untracked",
                    ValueType::Bool,
                    false,
                    "Whether untracked paths are listed (default True).",
                ),
                param(
                    "limit",
                    ValueType::Int,
                    false,
                    "Maximum entries per status bucket (default 200, 1..=10000).",
                ),
            ],
            object(
                "GitStatusResult",
                vec![
                    field(
                        "branch",
                        ValueType::Str,
                        false,
                        "Branch short name, or None when detached.",
                    ),
                    field(
                        "head_oid",
                        ValueType::Str,
                        false,
                        "Full HEAD commit OID, or None on an unborn branch.",
                    ),
                    field(
                        "detached",
                        ValueType::Bool,
                        true,
                        "Whether HEAD is detached.",
                    ),
                    field(
                        "ahead",
                        ValueType::Int,
                        false,
                        "Commits ahead of upstream, when configured.",
                    ),
                    field(
                        "behind",
                        ValueType::Int,
                        false,
                        "Commits behind upstream, when configured.",
                    ),
                    field("staged", list(git_status_entry()), true, "Index changes."),
                    field(
                        "unstaged",
                        list(git_status_entry()),
                        true,
                        "Worktree changes.",
                    ),
                    field("untracked", list(ValueType::Str), true, "Untracked paths."),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether any bucket exceeded limit.",
                    ),
                ],
            ),
        ),
        descriptor(
            "git.diff",
            "Read a git diff (working tree, staged index, base vs worktree, or base..target) with per-file stats and bounded patch.",
            vec![
                param(
                    "base",
                    ValueType::Str,
                    false,
                    "Base revision (mutually exclusive with staged=True).",
                ),
                param(
                    "target",
                    ValueType::Str,
                    false,
                    "Target revision for base..target (requires base).",
                ),
                param(
                    "staged",
                    ValueType::Bool,
                    false,
                    "Diff index against HEAD (default False; mutually exclusive with base/target).",
                ),
                param(
                    "paths",
                    list(ValueType::Str),
                    false,
                    "Optional non-empty workspace-confined pathspecs (passed after `--`).",
                ),
                param(
                    "stat_only",
                    ValueType::Bool,
                    false,
                    "Return per-file stats without patch text (default False).",
                ),
                param(
                    "context_lines",
                    ValueType::Int,
                    false,
                    "Unified diff context lines 0..=20 (default 3).",
                ),
                param(
                    "max_bytes",
                    ValueType::Int,
                    false,
                    "Maximum patch bytes returned, 1..=1048576 (default 262144).",
                ),
            ],
            object(
                "GitDiffResult",
                vec![
                    field(
                        "files",
                        list(diff_file_type()),
                        true,
                        "Per-file status and line counts.",
                    ),
                    field(
                        "patch",
                        ValueType::Str,
                        false,
                        "Unified patch text bounded by max_bytes, or None when stat_only=True.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether patch bytes were truncated by max_bytes.",
                    ),
                    field(
                        "total_bytes",
                        ValueType::Int,
                        true,
                        "Full untruncated raw patch size in bytes.",
                    ),
                ],
            ),
        ),
        descriptor(
            "git.log",
            "Read recent git commits with deterministic NUL/RS parsing, optional path filter, and optional stats.",
            vec![
                param(
                    "limit",
                    ValueType::Int,
                    false,
                    "Maximum commits returned (1..=200, default 20).",
                ),
                param(
                    "rev",
                    ValueType::Str,
                    false,
                    "Optional starting revision (default HEAD).",
                ),
                param(
                    "path",
                    ValueType::Str,
                    false,
                    "Optional workspace-confined path filter (passed after `--`).",
                ),
                param(
                    "stat",
                    ValueType::Bool,
                    false,
                    "Include files_changed/insertions/deletions stats (default False).",
                ),
            ],
            object(
                "GitLogResult",
                vec![
                    field(
                        "commits",
                        list(object(
                            "GitLogCommit",
                            vec![
                                field("oid", ValueType::Str, true, "Full commit OID."),
                                field("short_oid", ValueType::Str, true, "Abbreviated commit OID."),
                                field("author", ValueType::Str, true, "Author name and email."),
                                field(
                                    "timestamp",
                                    ValueType::Str,
                                    true,
                                    "Author timestamp (RFC 3339, millisecond precision).",
                                ),
                                field("subject", ValueType::Str, true, "Commit subject."),
                                field(
                                    "files_changed",
                                    ValueType::Int,
                                    false,
                                    "Changed file count when stat=True.",
                                ),
                                field(
                                    "insertions",
                                    ValueType::Int,
                                    false,
                                    "Added lines when stat=True.",
                                ),
                                field(
                                    "deletions",
                                    ValueType::Int,
                                    false,
                                    "Deleted lines when stat=True.",
                                ),
                            ],
                        )),
                        true,
                        "Commits in git log order.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether more than limit commits matched.",
                    ),
                ],
            ),
        ),
        descriptor(
            "git.show",
            "Read one git commit's metadata, message body, per-file stats, and bounded patch.",
            vec![
                param(
                    "rev",
                    ValueType::Str,
                    false,
                    "Revision to show (default HEAD, validated and peeled to a commit).",
                ),
                param(
                    "path",
                    ValueType::Str,
                    false,
                    "Optional workspace-confined path filter (passed after `--`).",
                ),
                param(
                    "stat_only",
                    ValueType::Bool,
                    false,
                    "Return metadata and stats without patch text (default False).",
                ),
                param(
                    "max_bytes",
                    ValueType::Int,
                    false,
                    "Maximum patch bytes returned, 1..=1048576 (default 262144).",
                ),
            ],
            object(
                "GitShowResult",
                vec![
                    field("oid", ValueType::Str, true, "Full commit OID."),
                    field("short_oid", ValueType::Str, true, "Abbreviated commit OID."),
                    field("author", ValueType::Str, true, "Author name and email."),
                    field(
                        "timestamp",
                        ValueType::Str,
                        true,
                        "Author timestamp (RFC 3339, millisecond precision).",
                    ),
                    field("subject", ValueType::Str, true, "Commit subject."),
                    field("body", ValueType::Str, true, "Commit message body."),
                    field(
                        "files",
                        list(diff_file_type()),
                        true,
                        "Per-file status and line counts.",
                    ),
                    field(
                        "patch",
                        ValueType::Str,
                        false,
                        "Unified patch text bounded by max_bytes, or None when stat_only=True.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether patch bytes were truncated by max_bytes.",
                    ),
                    field(
                        "total_bytes",
                        ValueType::Int,
                        true,
                        "Full untruncated raw patch size in bytes.",
                    ),
                ],
            ),
        ),
    ]
}

/// Returns the four `git.*` tool descriptors in canonical order.
#[must_use]
pub fn descriptors() -> Vec<ToolDescriptor> {
    let mut list = descriptors_inner();
    list.sort_by(|left, right| left.name.as_ref().cmp(right.name.as_ref()));
    list
}

/// Validates one revision argument against option injection and control characters.
///
/// # Errors
///
/// Returns [`ToolError::Validation`] for empty revisions, leading `-`, whitespace, NUL, or control characters.
pub(crate) fn validate_revision(name: &str, value: &str) -> Result<(), ToolError> {
    if value.is_empty() {
        return Err(ToolError::Validation {
            message: format!("git `{name}` must not be empty"),
        });
    }
    if value.starts_with('-') {
        return Err(ToolError::Validation {
            message: format!("git `{name}` must not start with `-` (option injection refused)"),
        });
    }
    if value
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '\0')
    {
        return Err(ToolError::Validation {
            message: format!("git `{name}` must not contain whitespace or control characters"),
        });
    }
    Ok(())
}

fn git_tool_name(name: &str) -> ToolName {
    tool_name(name)
}

fn validate_confined_path(policy: &PolicyEngine, tool: &str, raw: &str) -> Result<(), ToolError> {
    policy.resolve_confined_path(&git_tool_name(tool), raw)?;
    Ok(())
}

/// Validates git argument bounds, conflicts, revision safety, and workspace path confinement.
///
/// # Errors
///
/// Returns [`ToolError::Validation`] for invalid bounds, conflicting arguments, or unsafe
/// revisions; [`ToolError::PathEscape`] or [`ToolError::PermissionDenied`] for path confinement
/// violations; other non-git calls return `Ok(())`.
///
/// Called both before policy evaluation in `ToolPipeline::validate_typed_call` and inside
/// [`GitExecutor::execute`] so direct executor callers receive identical validation.
pub(crate) fn validate_call_args(
    policy: &PolicyEngine,
    call: &HostToolCall,
) -> Result<(), ToolError> {
    use harutal_core::tools::{
        GIT_DEFAULT_CONTEXT_LINES, GIT_DEFAULT_MAX_BYTES, GIT_LOG_DEFAULT_LIMIT, GIT_LOG_MAX_LIMIT,
        GIT_MAX_BYTES, GIT_MAX_CONTEXT_LINES, GIT_STATUS_DEFAULT_LIMIT, GIT_STATUS_MAX_LIMIT,
    };
    match call {
        HostToolCall::GitStatus(args) => {
            let limit = args.limit.unwrap_or(GIT_STATUS_DEFAULT_LIMIT);
            if !(1..=GIT_STATUS_MAX_LIMIT).contains(&limit) {
                return Err(ToolError::Validation {
                    message: format!(
                        "git.status `limit` must be between 1 and {GIT_STATUS_MAX_LIMIT}; got {limit}"
                    ),
                });
            }
        }
        HostToolCall::GitDiff(args) => {
            let staged = args.staged.unwrap_or(false);
            if staged && (args.base.is_some() || args.target.is_some()) {
                return Err(ToolError::Validation {
                    message: "git.diff `staged=True` is mutually exclusive with `base`/`target`"
                        .to_owned(),
                });
            }
            if args.target.is_some() && args.base.is_none() {
                return Err(ToolError::Validation {
                    message: "git.diff `target` requires `base`".to_owned(),
                });
            }
            if let Some(base) = &args.base {
                validate_revision("base", base)?;
            }
            if let Some(target) = &args.target {
                validate_revision("target", target)?;
            }
            let context_lines = args.context_lines.unwrap_or(GIT_DEFAULT_CONTEXT_LINES);
            if context_lines > GIT_MAX_CONTEXT_LINES {
                return Err(ToolError::Validation {
                    message: format!(
                        "git.diff `context_lines` must be between 0 and {GIT_MAX_CONTEXT_LINES}; got {context_lines}"
                    ),
                });
            }
            let max_bytes = args.max_bytes.unwrap_or(GIT_DEFAULT_MAX_BYTES);
            if !(1..=GIT_MAX_BYTES).contains(&max_bytes) {
                return Err(ToolError::Validation {
                    message: format!(
                        "git.diff `max_bytes` must be between 1 and {GIT_MAX_BYTES}; got {max_bytes}"
                    ),
                });
            }
            if let Some(paths) = &args.paths {
                if paths.is_empty() {
                    return Err(ToolError::Validation {
                        message: "git.diff `paths` must not be empty when supplied".to_owned(),
                    });
                }
                for path in paths {
                    validate_confined_path(policy, "git.diff", path)?;
                }
            }
        }
        HostToolCall::GitLog(args) => {
            let limit = args.limit.unwrap_or(GIT_LOG_DEFAULT_LIMIT);
            if !(1..=GIT_LOG_MAX_LIMIT).contains(&limit) {
                return Err(ToolError::Validation {
                    message: format!(
                        "git.log `limit` must be between 1 and {GIT_LOG_MAX_LIMIT}; got {limit}"
                    ),
                });
            }
            if let Some(rev) = &args.rev {
                validate_revision("rev", rev)?;
            }
            if let Some(path) = &args.path {
                validate_confined_path(policy, "git.log", path)?;
            }
        }
        HostToolCall::GitShow(args) => {
            validate_revision("rev", args.rev.as_deref().unwrap_or("HEAD"))?;
            if let Some(path) = &args.path {
                validate_confined_path(policy, "git.show", path)?;
            }
            let max_bytes = args.max_bytes.unwrap_or(GIT_DEFAULT_MAX_BYTES);
            if !(1..=GIT_MAX_BYTES).contains(&max_bytes) {
                return Err(ToolError::Validation {
                    message: format!(
                        "git.show `max_bytes` must be between 1 and {GIT_MAX_BYTES}; got {max_bytes}"
                    ),
                });
            }
        }
        _ => {}
    }
    Ok(())
}

/// Async executor for the four read-only `git.*` tools.
#[derive(Debug, Clone)]
pub struct GitExecutor {
    policy: PolicyEngine,
    redactor: SecretRedactor,
    timeout: Duration,
}

impl GitExecutor {
    /// Creates an executor resolving git from `policy.workspace_root()` and redacting with `redactor`.
    #[must_use]
    pub fn new(policy: PolicyEngine, redactor: SecretRedactor) -> Self {
        Self {
            policy,
            redactor,
            timeout: GIT_EXECUTOR_DEFAULT_TIMEOUT,
        }
    }

    /// Overrides the per-command timeout (used by deterministic tests).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Returns the git descriptors.
    #[must_use]
    pub fn descriptors(&self) -> Vec<ToolDescriptor> {
        descriptors()
    }

    /// Executes one of the four `git.*` calls, returning a typed `HostToolOutput` variant.
    ///
    /// # Errors
    ///
    /// Returns typed validation, path-confinement, cancellation, or I/O errors.
    pub async fn execute(
        &self,
        call: HostToolCall,
        _cancel: &CancelToken,
    ) -> Result<HostToolOutput, ToolError> {
        tokio::task::yield_now().await;
        validate_call_args(&self.policy, &call)?;
        let _ = &self.redactor;
        Err(ToolError::Io {
            message: "git tools implementation pending".to_owned(),
        })
    }
}
