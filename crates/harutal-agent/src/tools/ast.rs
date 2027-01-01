//! Structural AST search and replace tools (`ast.search`, `ast.replace`) backed by `ast-grep` (ADR 0058).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use harutal_config::schema::ShellPriority;
use harutal_core::error::ToolError;
use harutal_core::ids::ToolName;
use harutal_core::tools::{
    AST_DEFAULT_LIMIT, AST_DEFAULT_TIMEOUT, AST_MAX_LIMIT, AST_MAX_PATHS, AstMatch, AstReplaceArgs,
    AstReplaceOutput, AstReplacement, AstSearchArgs, AstSearchOutput, AstStrictness, FieldSpec,
    HostToolCall, HostToolOutput, ParamSpec, ToolAnnotations, ToolDescriptor, ValueType,
};
use harutal_core::traits::CancelToken;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Child;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::policy::PolicyEngine;
use crate::redactor::SecretRedactor;
use crate::tools::shell::{KILL_GRACE, ShellEnvironment, apply_low_cpu_priority, wrap_with_ionice};

const STDOUT_CAP_BYTES: usize = 8 * 1024 * 1024;
const STDERR_CAP_BYTES: usize = 65_536;
const READ_CHUNK_BYTES: usize = 16 * 1024;
const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

static AST_GREP_BINARY: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Resolves the `ast-grep` (or verified `sg`) executable on `PATH`, cached per process.
///
/// Linux distributions often ship shadow-utils `sg` (set-group alias for `newgrp`) at
/// `/usr/bin/sg`. We check `ast-grep` first and only accept `sg` when `sg --version`
/// succeeds and contains `"ast-grep"`.
#[must_use]
pub fn resolve_ast_grep_binary() -> Option<PathBuf> {
    AST_GREP_BINARY.get_or_init(probe_ast_grep_binary).clone()
}

/// Returns whether an `ast-grep` executable is available on `PATH`.
#[must_use]
pub fn ast_grep_available() -> bool {
    resolve_ast_grep_binary().is_some()
}

fn probe_ast_grep_binary() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("ast-grep");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("sg");
        if is_executable_file(&candidate) && is_ast_grep_sg(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_ast_grep_sg(candidate: &Path) -> bool {
    let Ok(output) = StdCommand::new(candidate)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.to_ascii_lowercase().contains("ast-grep")
}

#[expect(
    clippy::expect_used,
    reason = "canonical ast tool names are non-empty literals"
)]
fn tool_name(name: &str) -> ToolName {
    ToolName::try_new(name.to_owned()).expect("canonical ast tool names are non-empty")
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

fn strictness_type() -> ValueType {
    ValueType::Literal(
        ["cst", "smart", "ast", "relaxed", "signature", "template"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    )
}

/// Returns the tool descriptors for `ast.search` and `ast.replace`.
#[must_use]
pub fn descriptors() -> Vec<ToolDescriptor> {
    let ast_match = ValueType::Object {
        name: "AstMatch".to_owned(),
        fields: vec![
            field(
                "path",
                ValueType::Str,
                true,
                "Workspace-relative file path.",
            ),
            field("line", ValueType::Int, true, "1-based start line."),
            field("end_line", ValueType::Int, true, "1-based end line."),
            field("column", ValueType::Int, true, "1-based start column."),
            field("end_column", ValueType::Int, true, "1-based end column."),
            field("text", ValueType::Str, true, "Matched source text."),
            field("language", ValueType::Str, true, "Detected language name."),
            field(
                "metavars",
                ValueType::Dict(Box::new(ValueType::Str)),
                true,
                "Captured $VAR and $$$VAR metavariables.",
            ),
        ],
    };
    let ast_replacement = ValueType::Object {
        name: "AstReplacement".to_owned(),
        fields: vec![
            field(
                "path",
                ValueType::Str,
                true,
                "Workspace-relative file path.",
            ),
            field("line", ValueType::Int, true, "1-based start line."),
            field("end_line", ValueType::Int, true, "1-based end line."),
            field("before", ValueType::Str, true, "Original matched text."),
            field("after", ValueType::Str, true, "Rewritten text."),
        ],
    };
    vec![
        ToolDescriptor {
            name: tool_name("ast.search"),
            display_name: "ast.search".to_owned(),
            description: "Search source files by Tree-sitter AST pattern via ast-grep (ignores comments/strings unless matched; $VAR matches one node, $$$VAR matches zero or more).".to_owned(),
            params: vec![
                param(
                    "pattern",
                    ValueType::Str,
                    true,
                    "AST pattern that parses cleanly in the target language ($A, $$$ARGS).",
                ),
                param(
                    "lang",
                    ValueType::Str,
                    false,
                    "Optional language name (for example rust, python, ts, js). Auto-detected when omitted.",
                ),
                param(
                    "path",
                    ValueType::Str,
                    false,
                    "Optional workspace-confined file or directory (mutually exclusive with paths).",
                ),
                param(
                    "paths",
                    ValueType::List(Box::new(ValueType::Str)),
                    false,
                    "Optional list of up to 64 workspace-confined paths (mutually exclusive with path).",
                ),
                param(
                    "glob",
                    ValueType::Str,
                    false,
                    "Optional file filter glob passed to ast-grep --globs.",
                ),
                param(
                    "strictness",
                    strictness_type(),
                    false,
                    "Optional matching strictness: cst, smart, ast, relaxed, signature, or template.",
                ),
                param(
                    "selector",
                    ValueType::Str,
                    false,
                    "Optional sub-node kind selector passed to ast-grep --selector.",
                ),
                param(
                    "limit",
                    ValueType::Int,
                    false,
                    "Maximum matches returned (default 100, range 1..=1000).",
                ),
            ],
            returns: ValueType::Object {
                name: "AstSearchResult".to_owned(),
                fields: vec![
                    field(
                        "matches",
                        ValueType::List(Box::new(ast_match)),
                        true,
                        "AST matches up to limit.",
                    ),
                    field(
                        "total_matches",
                        ValueType::Int,
                        true,
                        "Total matches observed before truncation.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether matches were truncated.",
                    ),
                ],
            },
            annotations: ToolAnnotations {
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: tool_name("ast.replace"),
            display_name: "ast.replace".to_owned(),
            description: "Syntax-aware structural rewrite across files via ast-grep. Pass dry_run=True to preview exact before/after changes without modifying files.".to_owned(),
            params: vec![
                param(
                    "pattern",
                    ValueType::Str,
                    true,
                    "AST pattern that parses cleanly in the target language ($A, $$$ARGS).",
                ),
                param(
                    "rewrite",
                    ValueType::Str,
                    true,
                    "Replacement template using captured metavariables (for example new_fn($B, $A)).",
                ),
                param(
                    "lang",
                    ValueType::Str,
                    false,
                    "Optional language name (for example rust, python, ts, js). Auto-detected when omitted.",
                ),
                param(
                    "path",
                    ValueType::Str,
                    false,
                    "Optional workspace-confined file or directory (mutually exclusive with paths).",
                ),
                param(
                    "paths",
                    ValueType::List(Box::new(ValueType::Str)),
                    false,
                    "Optional list of up to 64 workspace-confined paths (mutually exclusive with path).",
                ),
                param(
                    "glob",
                    ValueType::Str,
                    false,
                    "Optional file filter glob passed to ast-grep --globs.",
                ),
                param(
                    "strictness",
                    strictness_type(),
                    false,
                    "Optional matching strictness: cst, smart, ast, relaxed, signature, or template.",
                ),
                param(
                    "selector",
                    ValueType::Str,
                    false,
                    "Optional sub-node kind selector passed to ast-grep --selector.",
                ),
                param(
                    "dry_run",
                    ValueType::Bool,
                    false,
                    "When True, preview changes without writing files (default False).",
                ),
                param(
                    "limit",
                    ValueType::Int,
                    false,
                    "Maximum preview entries returned (default 100, range 1..=1000).",
                ),
            ],
            returns: ValueType::Object {
                name: "AstReplaceResult".to_owned(),
                fields: vec![
                    field(
                        "dry_run",
                        ValueType::Bool,
                        true,
                        "Whether changes were only previewed.",
                    ),
                    field(
                        "files_changed",
                        ValueType::Int,
                        true,
                        "Number of unique files matched/modified.",
                    ),
                    field(
                        "replacements",
                        ValueType::Int,
                        true,
                        "Total matched/replaced occurrences.",
                    ),
                    field(
                        "changes",
                        ValueType::List(Box::new(ast_replacement)),
                        true,
                        "Preview replacement entries up to limit.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether changes were truncated.",
                    ),
                ],
            },
            annotations: ToolAnnotations {
                read_only: false,
                destructive: true,
                idempotent: false,
                open_world: false,
            },
            version: "1".to_owned(),
        },
    ]
}

/// Validates structural arguments for `ast.search` / `ast.replace`.
pub(crate) fn validate_ast_call(call: &HostToolCall) -> Result<(), ToolError> {
    match call {
        HostToolCall::AstSearch(args) => {
            validate_common(
                "ast.search",
                &args.pattern,
                args.path.as_deref(),
                args.paths.as_deref(),
                args.limit,
            )?;
            Ok(())
        }
        HostToolCall::AstReplace(args) => {
            validate_common(
                "ast.replace",
                &args.pattern,
                args.path.as_deref(),
                args.paths.as_deref(),
                args.limit,
            )?;
            Ok(())
        }
        _ => Err(ToolError::Validation {
            message: "expected an ast.* tool call".to_owned(),
        }),
    }
}

fn validate_common(
    tool: &str,
    pattern: &str,
    path: Option<&str>,
    paths: Option<&[String]>,
    limit: Option<u64>,
) -> Result<u64, ToolError> {
    if pattern.is_empty() {
        return Err(ToolError::Validation {
            message: format!("{tool} `pattern` must not be empty"),
        });
    }
    if path.is_some() && paths.is_some() {
        return Err(ToolError::Validation {
            message: format!("{tool} accepts either `path` or `paths`, not both"),
        });
    }
    if let Some(list) = paths {
        if list.is_empty() {
            return Err(ToolError::Validation {
                message: format!("{tool} `paths` must not be empty"),
            });
        }
        if list.len() > AST_MAX_PATHS {
            return Err(ToolError::Validation {
                message: format!(
                    "{tool} `paths` accepts at most {AST_MAX_PATHS} entries; got {}",
                    list.len()
                ),
            });
        }
    }
    let resolved_limit = limit.unwrap_or(AST_DEFAULT_LIMIT);
    if !(1..=AST_MAX_LIMIT).contains(&resolved_limit) {
        return Err(ToolError::Validation {
            message: format!(
                "{tool} `limit` must be between 1 and {AST_MAX_LIMIT}; got {resolved_limit}"
            ),
        });
    }
    Ok(resolved_limit)
}

/// Hardened subprocess executor for `ast.search` and `ast.replace` (ADR 0058).
#[derive(Clone)]
pub struct AstExecutor {
    policy: PolicyEngine,
    redactor: SecretRedactor,
    binary: Option<PathBuf>,
    priority: ShellPriority,
    ionice: Option<PathBuf>,
    timeout: Duration,
}

impl AstExecutor {
    /// Creates an executor using the process-cached `ast-grep` binary from `PATH`.
    #[must_use]
    pub fn new(policy: PolicyEngine, redactor: SecretRedactor) -> Self {
        Self {
            policy,
            redactor,
            binary: resolve_ast_grep_binary(),
            priority: ShellPriority::default(),
            ionice: crate::tools::shell::resolve_ionice(&ShellEnvironment::from_host()),
            timeout: AST_DEFAULT_TIMEOUT,
        }
    }

    /// Overrides the `ast-grep` executable path (used by deterministic tests).
    #[must_use]
    pub fn with_binary(mut self, binary: PathBuf) -> Self {
        self.binary = Some(binary);
        self
    }

    /// Sets the configured OS scheduling priority for subprocess calls.
    #[must_use]
    pub fn with_priority(mut self, priority: ShellPriority) -> Self {
        self.priority = priority;
        self.ionice = crate::tools::shell::resolve_ionice(&ShellEnvironment::from_host());
        self
    }

    /// Sets the per-call wall-clock timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Executes one validated `ast.search` or `ast.replace` call.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Cancelled`], [`ToolError::Validation`], [`ToolError::PermissionDenied`],
    /// or [`ToolError::Io`] on failure.
    pub async fn execute(
        &self,
        call: HostToolCall,
        cancel: &CancelToken,
    ) -> Result<HostToolOutput, ToolError> {
        let Some(binary) = self.binary.as_deref() else {
            return Err(ToolError::Validation {
                message: "ast-grep binary was not found on PATH".to_owned(),
            });
        };
        match call {
            HostToolCall::AstSearch(args) => self
                .execute_search(binary, args, cancel)
                .await
                .map(HostToolOutput::AstSearch),
            HostToolCall::AstReplace(args) => self
                .execute_replace(binary, args, cancel)
                .await
                .map(HostToolOutput::AstReplace),
            _ => Err(ToolError::Validation {
                message: "AstExecutor received a non-ast tool call".to_owned(),
            }),
        }
    }

    async fn execute_search(
        &self,
        binary: &Path,
        args: AstSearchArgs,
        cancel: &CancelToken,
    ) -> Result<AstSearchOutput, ToolError> {
        let limit = validate_common(
            "ast.search",
            &args.pattern,
            args.path.as_deref(),
            args.paths.as_deref(),
            args.limit,
        )?;
        let targets = self.resolve_targets(
            &tool_name("ast.search"),
            args.path.as_deref(),
            args.paths.as_deref(),
        )?;
        let cli_args = build_run_args(
            &args.pattern,
            None,
            args.lang.as_deref(),
            args.glob.as_deref(),
            args.strictness,
            args.selector.as_deref(),
            OutputMode::JsonStream,
            &targets,
        );
        let output = self.run_subprocess(binary, &cli_args, cancel).await?;
        let text = check_exit_and_decode(&output, &self.redactor)?;
        let Some(stdout) = text else {
            return Ok(AstSearchOutput {
                matches: Vec::new(),
                total_matches: 0,
                truncated: false,
            });
        };
        parse_search_stream(
            &stdout,
            self.policy.workspace_root(),
            limit,
            output.stdout_overflowed,
            &self.redactor,
        )
    }

    async fn execute_replace(
        &self,
        binary: &Path,
        args: AstReplaceArgs,
        cancel: &CancelToken,
    ) -> Result<AstReplaceOutput, ToolError> {
        let limit = validate_common(
            "ast.replace",
            &args.pattern,
            args.path.as_deref(),
            args.paths.as_deref(),
            args.limit,
        )?;
        let dry_run = args.dry_run.unwrap_or(false);
        let targets = self.resolve_targets(
            &tool_name("ast.replace"),
            args.path.as_deref(),
            args.paths.as_deref(),
        )?;
        // Phase 1: always run a non-mutating JSON preview pass first.
        let preview_args = build_run_args(
            &args.pattern,
            Some(&args.rewrite),
            args.lang.as_deref(),
            args.glob.as_deref(),
            args.strictness,
            args.selector.as_deref(),
            OutputMode::JsonStream,
            &targets,
        );
        let preview_output = self.run_subprocess(binary, &preview_args, cancel).await?;
        let Some(stdout) = check_exit_and_decode(&preview_output, &self.redactor)? else {
            return Ok(AstReplaceOutput {
                dry_run,
                files_changed: 0,
                replacements: 0,
                changes: Vec::new(),
                truncated: false,
            });
        };
        let parsed = parse_replace_stream(
            &stdout,
            self.policy.workspace_root(),
            dry_run,
            limit,
            preview_output.stdout_overflowed,
            &self.redactor,
        )?;
        if dry_run || parsed.replacements == 0 {
            return Ok(parsed);
        }
        // Phase 2: apply rewrites only after preview succeeded and cancellation has not fired.
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let apply_args = build_run_args(
            &args.pattern,
            Some(&args.rewrite),
            args.lang.as_deref(),
            args.glob.as_deref(),
            args.strictness,
            args.selector.as_deref(),
            OutputMode::UpdateAll,
            &targets,
        );
        let apply_output = self.run_subprocess(binary, &apply_args, cancel).await?;
        let _ = check_exit_and_decode(&apply_output, &self.redactor)?;
        Ok(parsed)
    }

    fn resolve_targets(
        &self,
        tool: &ToolName,
        path: Option<&str>,
        paths: Option<&[String]>,
    ) -> Result<Vec<OsString>, ToolError> {
        let workspace = self.policy.workspace_root();
        let raw_paths: Vec<&str> = match (path, paths) {
            (Some(single), None) => vec![single],
            (None, Some(many)) => many.iter().map(String::as_str).collect(),
            _ => vec!["."],
        };
        let mut resolved = Vec::with_capacity(raw_paths.len());
        for raw in raw_paths {
            let canonical = self.policy.resolve_confined_path(tool, raw)?;
            let rel = canonical.strip_prefix(workspace).unwrap_or(&canonical);
            if rel.as_os_str().is_empty() {
                resolved.push(OsString::from("."));
            } else {
                resolved.push(rel.as_os_str().to_owned());
            }
        }
        Ok(resolved)
    }

    async fn run_subprocess(
        &self,
        binary: &Path,
        args: &[OsString],
        cancel: &CancelToken,
    ) -> Result<SubprocessOutput, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let deadline = Instant::now() + self.timeout;
        let mut command = wrap_with_ionice(binary, self.priority, self.ionice.as_deref());
        command
            .current_dir(self.policy.workspace_root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .process_group(0)
            .kill_on_drop(true);
        for (key, value) in ShellEnvironment::from_host().variables() {
            command.env(key, value);
        }
        command.env("LC_ALL", "C");
        command.args(args);

        let mut child = command.spawn().map_err(|error| ToolError::Io {
            message: self
                .redactor
                .redact(&format!("failed to spawn ast-grep: {error}")),
        })?;
        let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
        let mut guard = GroupKillGuard::new(pgid);
        apply_low_cpu_priority(self.priority, pgid);

        let stdout = child.stdout.take().ok_or_else(|| ToolError::Io {
            message: "ast-grep stdout pipe was unavailable".to_owned(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| ToolError::Io {
            message: "ast-grep stderr pipe was unavailable".to_owned(),
        })?;

        let mut stdout_task: JoinHandle<io::Result<StreamCapture>> =
            tokio::spawn(read_stream(stdout, STDOUT_CAP_BYTES));
        let mut stderr_task: JoinHandle<io::Result<StreamCapture>> =
            tokio::spawn(read_stream(stderr, STDERR_CAP_BYTES));
        let mut stdout_out = None;
        let mut stderr_out = None;
        let mut exit_status: Option<ExitStatus> = None;
        let mut wait_done = false;
        let mut wait_error: Option<String> = None;
        let mut timed_out = false;
        let mut cancelled = false;

        {
            let wait = child.wait();
            tokio::pin!(wait);
            let cancel_fut = cancel.cancelled();
            tokio::pin!(cancel_fut);
            loop {
                if wait_done && stdout_out.is_some() && stderr_out.is_some() {
                    break;
                }
                tokio::select! {
                    biased;
                    () = &mut cancel_fut => {
                        cancelled = true;
                        break;
                    }
                    () = tokio::time::sleep_until(deadline) => {
                        timed_out = true;
                        break;
                    }
                    status = &mut wait, if !wait_done => {
                        wait_done = true;
                        match status {
                            Ok(status) => exit_status = Some(status),
                            Err(error) => wait_error = Some(error.to_string()),
                        }
                    }
                    result = &mut stdout_task, if stdout_out.is_none() => {
                        stdout_out = Some(result.map_err(|error| io::Error::other(error.to_string())).and_then(|r| r));
                    }
                    result = &mut stderr_task, if stderr_out.is_none() => {
                        stderr_out = Some(result.map_err(|error| io::Error::other(error.to_string())).and_then(|r| r));
                    }
                }
            }
        }

        if timed_out || cancelled {
            terminate_process_group(&mut child, pgid).await;
            stdout_task.abort();
            stderr_task.abort();
            guard.disarm();
            if cancelled {
                return Err(ToolError::Cancelled);
            }
            return Err(ToolError::Io {
                message: format!("ast-grep timed out after {} ms", self.timeout.as_millis()),
            });
        }
        guard.disarm();

        if let Some(error) = wait_error {
            return Err(ToolError::Io {
                message: self
                    .redactor
                    .redact(&format!("failed waiting for ast-grep: {error}")),
            });
        }
        let status = exit_status.ok_or_else(|| ToolError::Io {
            message: "ast-grep exited without status".to_owned(),
        })?;
        let stdout_cap = stdout_out
            .transpose()
            .map_err(|error| ToolError::Io {
                message: self
                    .redactor
                    .redact(&format!("ast-grep stdout read failed: {error}")),
            })?
            .ok_or_else(|| ToolError::Io {
                message: "ast-grep stdout missing".to_owned(),
            })?;
        let stderr_cap = stderr_out
            .transpose()
            .map_err(|error| ToolError::Io {
                message: self
                    .redactor
                    .redact(&format!("ast-grep stderr read failed: {error}")),
            })?
            .ok_or_else(|| ToolError::Io {
                message: "ast-grep stderr missing".to_owned(),
            })?;

        Ok(SubprocessOutput {
            status,
            stdout: stdout_cap.bytes,
            stdout_overflowed: stdout_cap.overflowed,
            stderr: stderr_cap.bytes,
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum OutputMode {
    JsonStream,
    UpdateAll,
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps every typed ast-grep CLI option explicitly"
)]
fn build_run_args(
    pattern: &str,
    rewrite: Option<&str>,
    lang: Option<&str>,
    glob: Option<&str>,
    strictness: Option<AstStrictness>,
    selector: Option<&str>,
    mode: OutputMode,
    targets: &[OsString],
) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("run"),
        OsString::from(format!("--pattern={pattern}")),
    ];
    if let Some(rewrite) = rewrite {
        args.push(OsString::from(format!("--rewrite={rewrite}")));
    }
    if let Some(lang) = lang {
        args.push(OsString::from(format!("--lang={lang}")));
    }
    if let Some(glob) = glob {
        args.push(OsString::from(format!("--globs={glob}")));
    }
    if let Some(strictness) = strictness {
        args.push(OsString::from(format!(
            "--strictness={}",
            strictness.as_str()
        )));
    }
    if let Some(selector) = selector {
        args.push(OsString::from(format!("--selector={selector}")));
    }
    match mode {
        OutputMode::JsonStream => args.push(OsString::from("--json=stream")),
        OutputMode::UpdateAll => args.push(OsString::from("--update-all")),
    }
    args.push(OsString::from("--color=never"));
    args.push(OsString::from("--"));
    args.extend(targets.iter().cloned());
    args
}

struct SubprocessOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stdout_overflowed: bool,
    stderr: Vec<u8>,
}

fn check_exit_and_decode(
    output: &SubprocessOutput,
    redactor: &SecretRedactor,
) -> Result<Option<String>, ToolError> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr_trimmed = stderr.trim();
    if output.status.code() == Some(1) && stderr_trimmed.is_empty() && output.stdout.is_empty() {
        // ast-grep exits 1 when there are zero matches.
        return Ok(None);
    }
    if !output.status.success() {
        let message = if stderr_trimmed.is_empty() {
            format!("ast-grep exited with status {}", output.status)
        } else {
            format!("ast-grep error: {stderr_trimmed}")
        };
        return Err(ToolError::Validation {
            message: redactor.redact(&message),
        });
    }
    Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
}

#[derive(Debug, Deserialize)]
struct SgStreamMatch {
    text: String,
    file: String,
    range: SgRange,
    #[serde(default)]
    language: String,
    #[serde(default)]
    replacement: Option<String>,
    #[serde(default, rename = "metaVariables")]
    meta_variables: SgMetaVariables,
}

#[derive(Debug, Deserialize)]
struct SgRange {
    start: SgPosition,
    end: SgPosition,
}

#[derive(Debug, Deserialize)]
struct SgPosition {
    line: u64,
    column: u64,
}

#[derive(Debug, Default, Deserialize)]
struct SgMetaVariables {
    #[serde(default)]
    single: BTreeMap<String, SgMetaSingle>,
    #[serde(default)]
    multi: BTreeMap<String, Vec<SgMetaSingle>>,
}

#[derive(Debug, Deserialize)]
struct SgMetaSingle {
    text: String,
}

fn normalize_rel_path(file: &str, workspace_root: &Path) -> String {
    let path = Path::new(file);
    let rel = path.strip_prefix(workspace_root).unwrap_or(path);
    let text = rel.to_string_lossy().replace('\\', "/");
    text.strip_prefix("./").unwrap_or(&text).to_owned()
}

fn extract_metavars(meta: SgMetaVariables, redactor: &SecretRedactor) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (name, single) in meta.single {
        map.insert(name, redactor.redact(&single.text));
    }
    for (name, items) in meta.multi {
        let joined = items
            .into_iter()
            .map(|item| item.text)
            .collect::<Vec<_>>()
            .join(", ");
        map.insert(name, redactor.redact(&joined));
    }
    map
}

fn parse_search_stream(
    stdout: &str,
    workspace_root: &Path,
    limit: u64,
    overflowed: bool,
    redactor: &SecretRedactor,
) -> Result<AstSearchOutput, ToolError> {
    let mut matches = Vec::new();
    let mut total_matches = 0_u64;
    let mut truncated = overflowed;
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let item: SgStreamMatch = match serde_json::from_str(line) {
            Ok(parsed) => parsed,
            Err(_err) if overflowed => {
                // Final line may have been cut off by STDOUT_CAP_BYTES.
                truncated = true;
                break;
            }
            Err(error) => {
                return Err(ToolError::Io {
                    message: redactor.redact(&format!("failed to parse ast-grep JSON: {error}")),
                });
            }
        };
        total_matches = total_matches.saturating_add(1);
        if (matches.len() as u64) < limit {
            matches.push(AstMatch {
                path: redactor.redact(&normalize_rel_path(&item.file, workspace_root)),
                line: item.range.start.line.saturating_add(1),
                end_line: item.range.end.line.saturating_add(1),
                column: item.range.start.column.saturating_add(1),
                end_column: item.range.end.column.saturating_add(1),
                text: redactor.redact(&item.text),
                language: item.language,
                metavars: extract_metavars(item.meta_variables, redactor),
            });
        } else {
            truncated = true;
        }
    }
    Ok(AstSearchOutput {
        matches,
        total_matches,
        truncated,
    })
}

fn parse_replace_stream(
    stdout: &str,
    workspace_root: &Path,
    dry_run: bool,
    limit: u64,
    overflowed: bool,
    redactor: &SecretRedactor,
) -> Result<AstReplaceOutput, ToolError> {
    let mut changes = Vec::new();
    let mut files: BTreeSet<String> = BTreeSet::new();
    let mut replacements = 0_u64;
    let mut truncated = overflowed;
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let item: SgStreamMatch = match serde_json::from_str(line) {
            Ok(parsed) => parsed,
            Err(_err) if overflowed => {
                truncated = true;
                break;
            }
            Err(error) => {
                return Err(ToolError::Io {
                    message: redactor.redact(&format!("failed to parse ast-grep JSON: {error}")),
                });
            }
        };
        let rel_path = normalize_rel_path(&item.file, workspace_root);
        let after = item.replacement.unwrap_or_else(|| item.text.clone());
        files.insert(rel_path.clone());
        replacements = replacements.saturating_add(1);
        if (changes.len() as u64) < limit {
            changes.push(AstReplacement {
                path: redactor.redact(&rel_path),
                line: item.range.start.line.saturating_add(1),
                end_line: item.range.end.line.saturating_add(1),
                before: redactor.redact(&item.text),
                after: redactor.redact(&after),
            });
        } else {
            truncated = true;
        }
    }
    Ok(AstReplaceOutput {
        dry_run,
        files_changed: files.len() as u64,
        replacements,
        changes,
        truncated,
    })
}

struct StreamCapture {
    bytes: Vec<u8>,
    overflowed: bool,
}

async fn read_stream<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> io::Result<StreamCapture> {
    let mut bytes = Vec::new();
    let mut overflowed = false;
    let mut buf = [0_u8; READ_CHUNK_BYTES];
    loop {
        let read = reader.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        let remaining = cap.saturating_sub(bytes.len());
        if remaining > 0 {
            let take = read.min(remaining);
            bytes.extend_from_slice(&buf[..take]);
            if take < read {
                overflowed = true;
            }
        } else {
            overflowed = true;
        }
    }
    Ok(StreamCapture { bytes, overflowed })
}

struct GroupKillGuard {
    pgid: Option<i32>,
}

impl GroupKillGuard {
    const fn new(pgid: Option<i32>) -> Self {
        Self { pgid }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for GroupKillGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid {
            let _ignored = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
        }
    }
}

async fn terminate_process_group(child: &mut Child, pgid: Option<i32>) {
    if let Some(pgid) = pgid {
        let _ignored = killpg(Pid::from_raw(pgid), Signal::SIGTERM);
    }
    if tokio::time::timeout(KILL_GRACE, child.wait()).await.is_ok() {
        return;
    }
    if let Some(pgid) = pgid {
        let _ignored = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
    }
    let _ignored = child.start_kill();
    let _ignored = tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait()).await;
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::policy::{PolicyEngine, SessionGrantStore};

    fn test_executor(root: &Path) -> AstExecutor {
        let policy = PolicyEngine::with_protected_paths(root, Vec::<PathBuf>::new()).unwrap();
        AstExecutor::new(policy, SecretRedactor::default())
    }

    #[test]
    fn validates_common_argument_invariants() {
        assert!(validate_common("ast.search", "", None, None, None).is_err());
        assert!(
            validate_common(
                "ast.search",
                "foo()",
                Some("src"),
                Some(&["src".to_owned()]),
                None,
            )
            .is_err()
        );
        assert!(validate_common("ast.search", "foo()", None, Some(&[]), None).is_err());
        assert!(validate_common("ast.search", "foo()", None, None, Some(0)).is_err());
        assert!(validate_common("ast.search", "foo()", None, None, Some(1001)).is_err());
        assert_eq!(
            validate_common("ast.search", "foo()", Some("src"), None, Some(25)).unwrap(),
            25
        );
    }

    #[tokio::test]
    async fn real_ast_grep_search_dry_run_replace_and_leading_hyphen() {
        if !ast_grep_available() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("lib.rs");
        std::fs::write(
            &file,
            "// legacy_emit(a, b)\npub fn run() {\n    let s = \"legacy_emit(x, y)\";\n    let _ = s;\n    legacy_emit(tag(1), \"hello\");\n    legacy_emit(a, b);\n}\n",
        )
        .unwrap();
        let ex = test_executor(dir.path());

        // Search finds only real call sites (2), ignoring comment and string literal.
        let search_out = ex
            .execute(
                HostToolCall::AstSearch(AstSearchArgs {
                    pattern: "legacy_emit($A, $B)".to_owned(),
                    lang: Some("rust".to_owned()),
                    path: Some("src".to_owned()),
                    paths: None,
                    glob: None,
                    strictness: None,
                    selector: None,
                    limit: None,
                }),
                &CancelToken::new(),
            )
            .await
            .unwrap();
        let HostToolOutput::AstSearch(search) = search_out else {
            panic!("expected AstSearch");
        };
        assert_eq!(search.total_matches, 2);
        assert_eq!(search.matches[0].line, 5);
        assert_eq!(search.matches[0].path, "src/lib.rs");
        assert_eq!(
            search.matches[0].metavars.get("A").map(String::as_str),
            Some("tag(1)")
        );
        assert_eq!(
            search.matches[0].metavars.get("B").map(String::as_str),
            Some("\"hello\"")
        );

        // Zero matches (exit 1) returns empty Ok.
        let empty_out = ex
            .execute(
                HostToolCall::AstSearch(AstSearchArgs {
                    pattern: "nonexistent_call($A)".to_owned(),
                    lang: Some("rust".to_owned()),
                    path: Some("src".to_owned()),
                    paths: None,
                    glob: None,
                    strictness: None,
                    selector: None,
                    limit: None,
                }),
                &CancelToken::new(),
            )
            .await
            .unwrap();
        let HostToolOutput::AstSearch(empty) = empty_out else {
            panic!("expected AstSearch");
        };
        assert_eq!(empty.total_matches, 0);
        assert!(empty.matches.is_empty());

        // Leading-hyphen pattern does not trigger flag injection.
        let hyphen_out = ex
            .execute(
                HostToolCall::AstSearch(AstSearchArgs {
                    pattern: "-$X".to_owned(),
                    lang: Some("rust".to_owned()),
                    path: Some("src".to_owned()),
                    paths: None,
                    glob: None,
                    strictness: None,
                    selector: None,
                    limit: None,
                }),
                &CancelToken::new(),
            )
            .await
            .unwrap();
        assert!(matches!(hyphen_out, HostToolOutput::AstSearch(_)));

        // Invalid language fails cleanly with Validation error.
        let bad_lang = ex
            .execute(
                HostToolCall::AstSearch(AstSearchArgs {
                    pattern: "foo()".to_owned(),
                    lang: Some("not_a_real_lang".to_owned()),
                    path: Some("src".to_owned()),
                    paths: None,
                    glob: None,
                    strictness: None,
                    selector: None,
                    limit: None,
                }),
                &CancelToken::new(),
            )
            .await;
        assert!(matches!(bad_lang, Err(ToolError::Validation { .. })));

        // dry_run=true previews without altering file.
        let preview_out = ex
            .execute(
                HostToolCall::AstReplace(AstReplaceArgs {
                    pattern: "legacy_emit($A, $B)".to_owned(),
                    rewrite: "structured_emit($B, $A)".to_owned(),
                    lang: Some("rust".to_owned()),
                    path: Some("src".to_owned()),
                    paths: None,
                    glob: None,
                    strictness: None,
                    selector: None,
                    dry_run: Some(true),
                    limit: None,
                }),
                &CancelToken::new(),
            )
            .await
            .unwrap();
        let HostToolOutput::AstReplace(preview) = preview_out else {
            panic!("expected AstReplace");
        };
        assert!(preview.dry_run);
        assert_eq!(preview.files_changed, 1);
        assert_eq!(preview.replacements, 2);
        assert_eq!(
            preview.changes[0].after,
            "structured_emit(\"hello\", tag(1))"
        );
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .contains("legacy_emit(tag(1)")
        );

        // dry_run=false rewrites only real AST calls, preserving comment & string literal.
        let apply_out = ex
            .execute(
                HostToolCall::AstReplace(AstReplaceArgs {
                    pattern: "legacy_emit($A, $B)".to_owned(),
                    rewrite: "structured_emit($B, $A)".to_owned(),
                    lang: Some("rust".to_owned()),
                    path: Some("src".to_owned()),
                    paths: None,
                    glob: None,
                    strictness: None,
                    selector: None,
                    dry_run: Some(false),
                    limit: None,
                }),
                &CancelToken::new(),
            )
            .await
            .unwrap();
        let HostToolOutput::AstReplace(applied) = apply_out else {
            panic!("expected AstReplace");
        };
        assert!(!applied.dry_run);
        assert_eq!(applied.replacements, 2);
        let updated = std::fs::read_to_string(&file).unwrap();
        assert!(updated.contains("// legacy_emit(a, b)"));
        assert!(updated.contains("\"legacy_emit(x, y)\""));
        assert!(updated.contains("structured_emit(\"hello\", tag(1));"));
        assert!(updated.contains("structured_emit(b, a);"));
    }

    #[tokio::test]
    async fn path_escape_and_protected_file_are_rejected() {
        if !ast_grep_available() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let secret = dir.path().join("creds.toml");
        std::fs::write(&secret, "token = \"secret\"\n").unwrap();
        let policy = PolicyEngine::with_protected_paths(dir.path(), vec![secret]).unwrap();
        let ex = AstExecutor::new(policy, SecretRedactor::default());

        let escape = ex
            .execute(
                HostToolCall::AstSearch(AstSearchArgs {
                    pattern: "foo()".to_owned(),
                    lang: Some("rust".to_owned()),
                    path: Some("../outside".to_owned()),
                    paths: None,
                    glob: None,
                    strictness: None,
                    selector: None,
                    limit: None,
                }),
                &CancelToken::new(),
            )
            .await;
        assert!(matches!(escape, Err(ToolError::PathEscape { .. })));

        let protected = ex
            .execute(
                HostToolCall::AstSearch(AstSearchArgs {
                    pattern: "foo()".to_owned(),
                    lang: Some("toml".to_owned()),
                    path: Some("creds.toml".to_owned()),
                    paths: None,
                    glob: None,
                    strictness: None,
                    selector: None,
                    limit: None,
                }),
                &CancelToken::new(),
            )
            .await;
        assert!(matches!(protected, Err(ToolError::PermissionDenied { .. })));
    }

    #[test]
    fn policy_treats_dry_run_replace_as_read_and_mutating_replace_as_write() {
        use harutal_core::policy::{PermissionMode, PolicyDecision};

        let dir = TempDir::new().unwrap();
        let policy = PolicyEngine::with_protected_paths(dir.path(), Vec::<PathBuf>::new()).unwrap();
        let grants = SessionGrantStore::new();

        let search = HostToolCall::AstSearch(AstSearchArgs {
            pattern: "foo()".to_owned(),
            lang: None,
            path: None,
            paths: None,
            glob: None,
            strictness: None,
            selector: None,
            limit: None,
        });
        assert!(matches!(
            policy
                .evaluate(&search, PermissionMode::ReadOnly, &grants)
                .unwrap(),
            PolicyDecision::Allow
        ));

        let dry = HostToolCall::AstReplace(AstReplaceArgs {
            pattern: "foo()".to_owned(),
            rewrite: "bar()".to_owned(),
            lang: None,
            path: None,
            paths: None,
            glob: None,
            strictness: None,
            selector: None,
            dry_run: Some(true),
            limit: None,
        });
        assert!(matches!(
            policy
                .evaluate(&dry, PermissionMode::ReadOnly, &grants)
                .unwrap(),
            PolicyDecision::Allow
        ));

        let mutating = HostToolCall::AstReplace(AstReplaceArgs {
            pattern: "foo()".to_owned(),
            rewrite: "bar()".to_owned(),
            lang: None,
            path: None,
            paths: None,
            glob: None,
            strictness: None,
            selector: None,
            dry_run: Some(false),
            limit: None,
        });
        assert!(matches!(
            policy
                .evaluate(&mutating, PermissionMode::ReadOnly, &grants)
                .unwrap(),
            PolicyDecision::Deny { .. }
        ));
    }
}
