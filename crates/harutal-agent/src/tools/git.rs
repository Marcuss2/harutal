//! Read-only `git.*` host tools (ADR 0054).

mod parse;
mod process;
#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::path::PathBuf;

use harutal_config::schema::ShellPriority;
use harutal_core::error::ToolError;
use harutal_core::ids::ToolName;
use harutal_core::subagent::GitCommitOid;
use harutal_core::tools::{
    FieldSpec, GIT_DEFAULT_CONTEXT_LINES, GIT_DEFAULT_MAX_BYTES, GIT_DEFAULT_TIMEOUT,
    GIT_LOG_DEFAULT_LIMIT, GIT_STATUS_DEFAULT_LIMIT, GitDiffArgs, GitDiffOutput, GitLogArgs,
    GitLogOutput, GitShowArgs, GitShowOutput, GitStatusArgs, GitStatusOutput, HostToolCall,
    HostToolOutput, ParamSpec, ToolAnnotations, ToolDescriptor, ValueType,
};
use harutal_core::traits::CancelToken;
use tokio::time::{Duration, Instant};

use crate::policy::PolicyEngine;
use crate::redactor::SecretRedactor;
use crate::tools::shell::{ShellEnvironment, resolve_ionice};

use self::parse::{
    bounded_lossy_patch, bounded_redacted_bytes, bounded_str, combine_diff_files,
    parse_commit_meta, parse_log, parse_status,
};
use self::process::{GitCommandOutput, METADATA_CAP_BYTES, git_command, run_command};

/// Default timeout applied to `git.*` tool calls (ADR 0054).
pub const GIT_EXECUTOR_DEFAULT_TIMEOUT: Duration = GIT_DEFAULT_TIMEOUT;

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
    git_program: PathBuf,
    priority: ShellPriority,
    ionice: Option<PathBuf>,
}

impl GitExecutor {
    /// Creates an executor resolving git from `policy.workspace_root()` and redacting with `redactor`.
    #[must_use]
    pub fn new(policy: PolicyEngine, redactor: SecretRedactor) -> Self {
        let ionice = resolve_ionice(&ShellEnvironment::from_host());
        Self {
            policy,
            redactor,
            timeout: GIT_EXECUTOR_DEFAULT_TIMEOUT,
            git_program: PathBuf::from("git"),
            priority: ShellPriority::default(),
            ionice,
        }
    }

    /// Overrides the scheduling priority applied to `git` child process groups (ADR 0048).
    #[must_use]
    pub fn with_priority(mut self, priority: ShellPriority) -> Self {
        self.priority = priority;
        self
    }

    /// Overrides the per-call wall-clock timeout (used by deterministic tests).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Overrides the `git` executable (used by hermetic process-group, env, and argv tests).
    #[must_use]
    pub fn with_git_program(mut self, program: PathBuf) -> Self {
        self.git_program = program;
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
    /// Returns [`ToolError::Validation`] for invalid arguments, non-git workspaces, or non-zero
    /// git exits (with redacted bounded stderr); [`ToolError::PathEscape`] or
    /// [`ToolError::PermissionDenied`] for path confinement violations; [`ToolError::Cancelled`]
    /// on Stop; [`ToolError::Io`] on timeout, spawn/wait failure, or malformed metadata.
    pub async fn execute(
        &self,
        call: HostToolCall,
        cancel: &CancelToken,
    ) -> Result<HostToolOutput, ToolError> {
        validate_call_args(&self.policy, &call)?;
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let deadline = Instant::now() + self.timeout;
        self.ensure_repo(deadline, cancel).await?;
        match call {
            HostToolCall::GitStatus(args) => self
                .status(args, deadline, cancel)
                .await
                .map(HostToolOutput::GitStatus),
            HostToolCall::GitDiff(args) => self
                .diff(args, deadline, cancel)
                .await
                .map(HostToolOutput::GitDiff),
            HostToolCall::GitLog(args) => self
                .log(args, deadline, cancel)
                .await
                .map(HostToolOutput::GitLog),
            HostToolCall::GitShow(args) => self
                .show(args, deadline, cancel)
                .await
                .map(HostToolOutput::GitShow),
            _ => Err(ToolError::Validation {
                message: "GitExecutor received a non-git tool call".to_owned(),
            }),
        }
    }

    fn pathspecs(&self, tool: &str, raw: &[&str]) -> Result<Vec<OsString>, ToolError> {
        let tool_name = git_tool_name(tool);
        raw.iter()
            .map(|path| {
                self.policy
                    .resolve_confined_path(&tool_name, path)
                    .map(PathBuf::into_os_string)
            })
            .collect()
    }

    async fn run_raw(
        &self,
        sub: &str,
        args: Vec<OsString>,
        keep_cap: usize,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<GitCommandOutput, ToolError> {
        let mut command = git_command(
            &self.git_program,
            self.policy.workspace_root(),
            sub,
            &args,
            self.priority,
            self.ionice.as_deref(),
        );
        run_command(
            &mut command,
            sub,
            deadline,
            self.timeout,
            keep_cap,
            self.priority,
            &self.redactor,
            cancel,
        )
        .await
    }

    async fn run_metadata(
        &self,
        sub: &str,
        args: Vec<OsString>,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<Vec<u8>, ToolError> {
        let out = self
            .run_raw(sub, args, METADATA_CAP_BYTES, deadline, cancel)
            .await?;
        check_success(sub, &out, &self.redactor)?;
        if out.stdout.overflowed {
            return Err(ToolError::Io {
                message: self.redactor.redact(&format!(
                    "git {sub} metadata output exceeded {METADATA_CAP_BYTES} bytes"
                )),
            });
        }
        Ok(out.stdout.bytes)
    }

    async fn run_patch(
        &self,
        sub: &str,
        args: Vec<OsString>,
        max_bytes: usize,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<(Vec<u8>, u64), ToolError> {
        // Retain up to 3 extra bytes so `bounded_lossy_patch` can distinguish a split valid UTF-8
        // sequence crossing `max_bytes` from an invalid byte sequence.
        let keep_cap = max_bytes.saturating_add(3);
        let out = self.run_raw(sub, args, keep_cap, deadline, cancel).await?;
        check_success(sub, &out, &self.redactor)?;
        Ok((out.stdout.bytes, out.stdout.total_bytes))
    }

    async fn ensure_repo(&self, deadline: Instant, cancel: &CancelToken) -> Result<(), ToolError> {
        let args = vec![OsString::from("--is-inside-work-tree")];
        let out = self
            .run_raw("rev-parse", args, 64 * 1024, deadline, cancel)
            .await?;
        let stdout_text = String::from_utf8_lossy(&out.stdout.bytes);
        let inside = out.status.success() && !out.stdout.overflowed && stdout_text.trim() == "true";
        if inside {
            return Ok(());
        }
        let stderr = bounded_redacted_bytes(&out.stderr.bytes, &self.redactor);
        let base = "workspace is not inside a git repository";
        let message = if stderr.trim().is_empty() {
            base.to_owned()
        } else {
            format!("{base}: {stderr}")
        };
        Err(ToolError::Validation { message })
    }

    async fn resolve_commit_oid(
        &self,
        rev: &str,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<GitCommitOid, ToolError> {
        let peeled = format!("{rev}^{{commit}}");
        let argv = vec![
            OsString::from("--verify"),
            OsString::from("--end-of-options"),
            OsString::from(peeled),
        ];
        let out = self
            .run_raw("rev-parse", argv, 64 * 1024, deadline, cancel)
            .await?;
        check_success("rev-parse", &out, &self.redactor)?;
        let raw = String::from_utf8_lossy(&out.stdout.bytes);
        let trimmed = raw.trim();
        GitCommitOid::from_hex(trimmed).map_err(|_error| ToolError::Validation {
            message: format!(
                "git.show `rev` did not resolve to a single commit OID: {}",
                self.redactor.redact(&bounded_str(trimmed, 128))
            ),
        })
    }

    async fn status(
        &self,
        args: GitStatusArgs,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<GitStatusOutput, ToolError> {
        let include_untracked = args.include_untracked.unwrap_or(true);
        let limit = args.limit.unwrap_or(GIT_STATUS_DEFAULT_LIMIT);
        let untracked_flag = if include_untracked {
            "--untracked-files=normal"
        } else {
            "--untracked-files=no"
        };
        let argv = vec![
            OsString::from("--porcelain=v2"),
            OsString::from("--branch"),
            OsString::from("-z"),
            OsString::from(untracked_flag),
        ];
        let bytes = self.run_metadata("status", argv, deadline, cancel).await?;
        parse_status(
            &bytes,
            usize::try_from(limit).unwrap_or(usize::MAX),
            &self.redactor,
        )
    }

    async fn diff(
        &self,
        args: GitDiffArgs,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<GitDiffOutput, ToolError> {
        let staged = args.staged.unwrap_or(false);
        let stat_only = args.stat_only.unwrap_or(false);
        let context_lines = args.context_lines.unwrap_or(GIT_DEFAULT_CONTEXT_LINES);
        let max_bytes_u64 = args.max_bytes.unwrap_or(GIT_DEFAULT_MAX_BYTES);
        let max_bytes = usize::try_from(max_bytes_u64).unwrap_or(usize::MAX);

        let mut common_opts = vec![
            OsString::from("--no-color"),
            OsString::from("--no-ext-diff"),
            OsString::from("--no-textconv"),
            OsString::from(format!("--unified={context_lines}")),
        ];
        if staged {
            // `--cached` is a flag and must precede `--end-of-options` (`--` then treats it as a rev).
            common_opts.push(OsString::from("--cached"));
        }

        let mut rev_args = Vec::new();
        if !staged && let Some(base) = &args.base {
            if let Some(target) = &args.target {
                rev_args.push(OsString::from(format!("{base}..{target}")));
            } else {
                rev_args.push(OsString::from(base.as_str()));
            }
        }

        let path_args = if let Some(paths) = &args.paths {
            let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
            self.pathspecs("git.diff", &refs)?
        } else {
            Vec::new()
        };

        let mut tail = Vec::new();
        tail.push(OsString::from("--end-of-options"));
        tail.extend(rev_args);
        tail.push(OsString::from("--"));
        tail.extend(path_args);

        let mut name_argv = common_opts.clone();
        name_argv.push(OsString::from("--name-status"));
        name_argv.push(OsString::from("-z"));
        name_argv.extend_from_slice(&tail);
        let name_bytes = self
            .run_metadata("diff", name_argv, deadline, cancel)
            .await?;

        let mut num_argv = common_opts;
        num_argv.push(OsString::from("--numstat"));
        num_argv.push(OsString::from("-z"));
        num_argv.extend_from_slice(&tail);
        let num_bytes = self
            .run_metadata("diff", num_argv, deadline, cancel)
            .await?;

        let files = combine_diff_files(&name_bytes, &num_bytes, &self.redactor);
        if stat_only {
            return Ok(GitDiffOutput {
                files,
                patch: None,
                truncated: false,
                total_bytes: 0,
            });
        }

        let mut patch_opts = vec![
            OsString::from("--patch"),
            OsString::from("--no-color"),
            OsString::from("--no-ext-diff"),
            OsString::from("--no-textconv"),
            OsString::from(format!("--unified={context_lines}")),
        ];
        if staged {
            patch_opts.push(OsString::from("--cached"));
        }
        patch_opts.extend_from_slice(&tail);
        let (raw_patch, total_bytes) = self
            .run_patch("diff", patch_opts, max_bytes, deadline, cancel)
            .await?;
        let (patch_text, lossy_truncated) = bounded_lossy_patch(&raw_patch, max_bytes);
        let truncated = total_bytes > max_bytes_u64 || lossy_truncated;
        let patch = self.redactor.redact(&patch_text);
        Ok(GitDiffOutput {
            files,
            patch: Some(patch),
            truncated,
            total_bytes,
        })
    }

    async fn log(
        &self,
        args: GitLogArgs,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<GitLogOutput, ToolError> {
        let limit = args.limit.unwrap_or(GIT_LOG_DEFAULT_LIMIT);
        let stat = args.stat.unwrap_or(false);
        let mut argv = vec![
            OsString::from("--no-show-signature"),
            OsString::from("--format=%x1e%H%x00%h%x00%an <%ae>%x00%aI%x00%s%x00"),
            OsString::from("--encoding=UTF-8"),
            OsString::from("-n"),
            OsString::from((limit + 1).to_string()),
        ];
        if stat {
            for flag in ["--no-ext-diff", "--no-textconv", "--numstat"] {
                argv.push(OsString::from(flag));
            }
        } else {
            argv.push(OsString::from("--no-patch"));
        }
        argv.push(OsString::from("--end-of-options"));
        if let Some(rev) = &args.rev {
            argv.push(OsString::from(rev.as_str()));
        }
        argv.push(OsString::from("--"));
        if let Some(path) = args.path.as_deref() {
            let path_args = self.pathspecs("git.log", &[path])?;
            argv.extend(path_args);
        }

        let out = self
            .run_raw("log", argv, METADATA_CAP_BYTES, deadline, cancel)
            .await?;
        if !out.status.success()
            && String::from_utf8_lossy(&out.stderr.bytes).contains("does not have any commits yet")
        {
            // Unborn HEAD (`git log` exit 128 before any commit) returns an empty history.
            return Ok(GitLogOutput {
                commits: Vec::new(),
                truncated: false,
            });
        }
        check_success("log", &out, &self.redactor)?;
        if out.stdout.overflowed {
            return Err(ToolError::Io {
                message: self.redactor.redact(&format!(
                    "git log metadata output exceeded {METADATA_CAP_BYTES} bytes"
                )),
            });
        }
        parse_log(&out.stdout.bytes, limit, stat, &self.redactor)
    }

    async fn show(
        &self,
        args: GitShowArgs,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<GitShowOutput, ToolError> {
        let rev = args.rev.as_deref().unwrap_or("HEAD");
        let oid = self.resolve_commit_oid(rev, deadline, cancel).await?;
        let oid_str = oid.to_hex();
        let stat_only = args.stat_only.unwrap_or(false);
        let max_bytes_u64 = args.max_bytes.unwrap_or(GIT_DEFAULT_MAX_BYTES);
        let max_bytes = usize::try_from(max_bytes_u64).unwrap_or(usize::MAX);

        let meta_tail = [
            OsString::from("--end-of-options"),
            OsString::from(&oid_str),
            OsString::from("--"),
        ];
        let mut path_tail = meta_tail.to_vec();
        if let Some(path) = args.path.as_deref() {
            let path_args = self.pathspecs("git.show", &[path])?;
            path_tail.extend(path_args);
        }

        // ADR 0054 (H3): omit pathspecs from metadata so commits that did not touch `path` still
        // return valid commit metadata with empty `files` and `patch`.
        let mut meta_argv = vec![
            OsString::from("--no-color"),
            OsString::from("--no-show-signature"),
            OsString::from("--format=%H%x00%h%x00%an <%ae>%x00%aI%x00%s%x00%b%x00"),
            OsString::from("--no-patch"),
            OsString::from("--encoding=UTF-8"),
        ];
        meta_argv.extend_from_slice(&meta_tail);
        let meta_bytes = self
            .run_metadata("show", meta_argv, deadline, cancel)
            .await?;
        let meta = parse_commit_meta(&meta_bytes, &self.redactor)?;

        let mut name_argv = vec![
            OsString::from("--no-color"),
            OsString::from("--no-ext-diff"),
            OsString::from("--no-textconv"),
            OsString::from("--format="),
            OsString::from("--name-status"),
            OsString::from("-z"),
        ];
        name_argv.extend_from_slice(&path_tail);
        let name_bytes = self
            .run_metadata("show", name_argv, deadline, cancel)
            .await?;

        let mut num_argv = vec![
            OsString::from("--no-color"),
            OsString::from("--no-ext-diff"),
            OsString::from("--no-textconv"),
            OsString::from("--format="),
            OsString::from("--numstat"),
            OsString::from("-z"),
        ];
        num_argv.extend_from_slice(&path_tail);
        let num_bytes = self
            .run_metadata("show", num_argv, deadline, cancel)
            .await?;
        let files = combine_diff_files(&name_bytes, &num_bytes, &self.redactor);

        let (patch, truncated, total_bytes) = if stat_only {
            (None, false, 0)
        } else {
            let mut patch_argv = vec![
                OsString::from("--format="),
                OsString::from("--patch"),
                OsString::from("--no-color"),
                OsString::from("--no-ext-diff"),
                OsString::from("--no-textconv"),
                OsString::from("--unified=3"),
            ];
            patch_argv.extend_from_slice(&path_tail);
            let (raw_patch, total_bytes) = self
                .run_patch("show", patch_argv, max_bytes, deadline, cancel)
                .await?;
            let (patch_text, lossy_truncated) = bounded_lossy_patch(&raw_patch, max_bytes);
            let truncated = total_bytes > max_bytes_u64 || lossy_truncated;
            let text = self.redactor.redact(&patch_text);
            (Some(text), truncated, total_bytes)
        };

        Ok(GitShowOutput {
            oid: meta.oid,
            short_oid: meta.short_oid,
            author: meta.author,
            timestamp: meta.timestamp,
            subject: meta.subject,
            body: meta.body,
            files,
            patch,
            truncated,
            total_bytes,
        })
    }
}

fn check_success(
    sub: &str,
    out: &GitCommandOutput,
    redactor: &SecretRedactor,
) -> Result<(), ToolError> {
    if out.status.success() {
        return Ok(());
    }
    let stderr = bounded_redacted_bytes(&out.stderr.bytes, redactor);
    let detail = if stderr.trim().is_empty() {
        bounded_redacted_bytes(&out.stdout.bytes, redactor)
    } else {
        stderr
    };
    let detail = bounded_str(&detail, 16 * 1024);
    let code = out
        .status
        .code()
        .map_or_else(|| "signal".to_owned(), |code| code.to_string());
    Err(ToolError::Validation {
        message: format!("git {sub} failed (exit {code}): {detail}"),
    })
}
