//! Profile-free process-group shell execution with bounded output and immediate Stop.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use harutal_config::schema::ShellPriority;
use harutal_core::error::ToolError;
use harutal_core::ids::ToolName;
use harutal_core::policy::ToolContext;
use harutal_core::tools::{
    DEFAULT_SHELL_TIMEOUT_MS, FieldSpec, MAX_SHELL_TIMEOUT_MS, ParamSpec, ShellExecArgs,
    ShellExecOutput, ToolAnnotations, ToolDescriptor, ValueType,
};
use harutal_core::traits::CancelToken;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::redactor::SecretRedactor;

/// Maximum captured bytes for one shell stream (1 MiB), including the truncation marker.
pub const SHELL_OUTPUT_CAP_BYTES: usize = 1_048_576;

/// Grace period between `SIGTERM` and `SIGKILL` on timeout or Stop.
pub const KILL_GRACE: Duration = Duration::from_millis(350);

/// Nice value applied to `shell.exec` child process groups under `ShellPriority::Low` (ADR 0048).
///
/// `nice +10` is a share of the CPU under contention, not an idle class: a build still makes
/// progress when the machine is busy, and finishes at nearly the same wall-clock time when the
/// machine is idle.
pub const LOW_PRIORITY_NICE: i32 = 10;

/// Linux best-effort I/O class and priority for `ShellPriority::Low` (`ionice -c 2 -n 7 -t`).
pub const LOW_PRIORITY_IO_CLASS: &str = "2";
/// Linux best-effort I/O priority level for `ShellPriority::Low`.
pub const LOW_PRIORITY_IO_LEVEL: &str = "7";

/// Absolute paths searched for the Linux `ionice` helper before the child `PATH` is consulted.
const IONICE_CANDIDATES: &[&str] = &["/usr/bin/ionice", "/bin/ionice"];

/// The shell binary every `shell.exec` command runs under.
const SHELL_PATH: &str = "/bin/bash";
const TRUNCATION_MARKER_RESERVE_BYTES: usize = 128;
const READ_CHUNK_BYTES: usize = 8_192;
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const DEFAULT_HOME: &str = "/";
const DEFAULT_USER: &str = "user";
const DEFAULT_LANG: &str = "C.UTF-8";
const DEFAULT_TMPDIR: &str = "/tmp";

/// The minimal non-interactive environment passed to `shell.exec` children.
///
/// Only the named variables required by the v1 security specification are ever exported:
/// `PATH`, `HOME`, `USER`, `LANG`, `TMPDIR`, `SHELL`, `TERM=dumb`, `NO_COLOR=1`, `PAGER=cat`,
/// `GIT_PAGER=cat`, `GIT_EDITOR=true`, and `GIT_TERMINAL_PROMPT=0`, plus optional
/// `CARGO_TARGET_DIR` and `RUSTC_WRAPPER` (`sccache`) injected by Harutal for isolated git
/// worktree subagents (ADR 0049).
/// No other host environment variable (in particular credentials) is inherited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellEnvironment {
    path: OsString,
    home: OsString,
    user: OsString,
    lang: OsString,
    tmpdir: OsString,
    cargo_target_dir: Option<PathBuf>,
    rustc_wrapper: Option<PathBuf>,
}

impl ShellEnvironment {
    /// Builds the minimal environment from the current host environment.
    #[must_use]
    pub fn from_host() -> Self {
        Self::from_lookup(|name| std::env::var_os(name))
    }

    /// Builds the minimal environment from an injected variable lookup.
    ///
    /// Only the named allowlisted variables are read from `lookup`; every other variable the
    /// lookup could return is ignored. This keeps tests deterministic and environment-free.
    #[must_use]
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Self {
        let get =
            |name: &str, default: &str| lookup(name).unwrap_or_else(|| OsString::from(default));
        Self {
            path: get("PATH", DEFAULT_PATH),
            home: get("HOME", DEFAULT_HOME),
            user: get("USER", DEFAULT_USER),
            lang: get("LANG", DEFAULT_LANG),
            tmpdir: get("TMPDIR", DEFAULT_TMPDIR),
            cargo_target_dir: None,
            rustc_wrapper: None,
        }
    }

    /// Sets an optional `CARGO_TARGET_DIR` override exported to child shells (ADR 0049).
    #[must_use]
    pub fn with_cargo_target_dir(mut self, cargo_target_dir: Option<PathBuf>) -> Self {
        self.cargo_target_dir = cargo_target_dir;
        self
    }

    /// Returns the configured `CARGO_TARGET_DIR` override, if any.
    #[must_use]
    pub fn cargo_target_dir(&self) -> Option<&Path> {
        self.cargo_target_dir.as_deref()
    }

    /// Sets an optional `RUSTC_WRAPPER` (for example detected `sccache`) exported to child shells
    /// (ADR 0049).
    #[must_use]
    pub fn with_rustc_wrapper(mut self, rustc_wrapper: Option<PathBuf>) -> Self {
        self.rustc_wrapper = rustc_wrapper;
        self
    }

    /// Returns the configured `RUSTC_WRAPPER` override, if any.
    #[must_use]
    pub fn rustc_wrapper(&self) -> Option<&Path> {
        self.rustc_wrapper.as_deref()
    }

    /// Returns the exact ordered `(name, value)` pairs exported to the child process.
    #[must_use]
    pub fn variables(&self) -> Vec<(&'static str, OsString)> {
        let mut vars = vec![
            ("PATH", self.path.clone()),
            ("HOME", self.home.clone()),
            ("USER", self.user.clone()),
            ("LANG", self.lang.clone()),
            ("TMPDIR", self.tmpdir.clone()),
            ("SHELL", OsString::from(SHELL_PATH)),
            ("TERM", OsString::from("dumb")),
            ("NO_COLOR", OsString::from("1")),
            ("PAGER", OsString::from("cat")),
            ("GIT_PAGER", OsString::from("cat")),
            ("GIT_EDITOR", OsString::from("true")),
            ("GIT_TERMINAL_PROMPT", OsString::from("0")),
        ];
        if let Some(target_dir) = &self.cargo_target_dir {
            vars.push(("CARGO_TARGET_DIR", target_dir.clone().into_os_string()));
        }
        if let Some(wrapper) = &self.rustc_wrapper {
            vars.push(("RUSTC_WRAPPER", wrapper.clone().into_os_string()));
        }
        vars
    }
}

/// Validates a shell timeout in milliseconds and returns the effective duration.
///
/// The default is 300,000 ms and the ceiling is 600,000 ms.
///
/// # Errors
///
/// Returns [`ToolError::Validation`] when `timeout_ms` is zero or above the ceiling.
pub fn resolve_timeout(timeout_ms: Option<u64>) -> Result<Duration, ToolError> {
    let timeout_ms = timeout_ms.unwrap_or(DEFAULT_SHELL_TIMEOUT_MS);
    if timeout_ms == 0 || timeout_ms > MAX_SHELL_TIMEOUT_MS {
        return Err(ToolError::Validation {
            message: format!(
                "shell timeout_ms must be between 1 and {MAX_SHELL_TIMEOUT_MS}; got {timeout_ms}"
            ),
        });
    }
    Ok(Duration::from_millis(timeout_ms))
}

#[expect(
    clippy::expect_used,
    reason = "canonical tool-name literals are non-empty"
)]
fn canonical_tool_name(name: &str) -> ToolName {
    ToolName::try_new(name).expect("canonical tool name literal is non-empty")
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

/// Returns the deterministic `shell.exec` tool descriptor.
#[must_use]
pub fn shell_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: canonical_tool_name("shell.exec"),
        display_name: "shell.exec".to_owned(),
        description: "Run bash (/bin/bash --noprofile --norc; timeout 300s default, 600s max). Chain fmt/test/lint with &&; filter noisy output (| tail -N / | grep).".to_owned(),
        params: vec![
            param(
                "command",
                ValueType::Str,
                true,
                "Exact command string passed to `bash -c`.",
            ),
            param(
                "cwd",
                ValueType::Str,
                false,
                "Optional working directory (defaults to the workspace).",
            ),
            param(
                "timeout_ms",
                ValueType::Int,
                false,
                "Optional timeout in milliseconds (default 300000, max 600000).",
            ),
        ],
        returns: ValueType::Object {
            name: "ShellExecResult".to_owned(),
            fields: vec![
                field(
                    "exit_code",
                    ValueType::Int,
                    false,
                    "Exit code, or `None` when terminated by a signal or timeout.",
                ),
                field("stdout", ValueType::Str, true, "Captured standard output."),
                field("stderr", ValueType::Str, true, "Captured standard error."),
                field(
                    "timed_out",
                    ValueType::Bool,
                    true,
                    "Whether the command timed out.",
                ),
            ],
        },
        annotations: ToolAnnotations {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        version: "1".to_owned(),
    }
}

/// Executes `shell.exec` commands with bounded output, minimal environment, and process groups.
#[derive(Debug, Clone)]
pub struct ShellExecutor {
    redactor: SecretRedactor,
    environment: ShellEnvironment,
    priority: ShellPriority,
    ionice: Option<PathBuf>,
}

impl ShellExecutor {
    /// Creates an executor using the host environment allowlist.
    ///
    /// Child process groups run at [`ShellPriority::Low`] unless [`ShellExecutor::with_priority`]
    /// overrides it (ADR 0048).
    #[must_use]
    pub fn new(redactor: SecretRedactor) -> Self {
        let environment = ShellEnvironment::from_host();
        let ionice = resolve_ionice(&environment);
        Self {
            redactor,
            environment,
            priority: ShellPriority::Low,
            ionice,
        }
    }

    /// Creates an executor with an explicit minimal environment.
    #[must_use]
    pub fn with_environment(redactor: SecretRedactor, environment: ShellEnvironment) -> Self {
        let ionice = resolve_ionice(&environment);
        Self {
            redactor,
            environment,
            priority: ShellPriority::Low,
            ionice,
        }
    }

    /// Sets the scheduling priority applied to child process groups (ADR 0048).
    #[must_use]
    pub fn with_priority(mut self, priority: ShellPriority) -> Self {
        self.priority = priority;
        self
    }

    /// Sets an optional `CARGO_TARGET_DIR` exported to child shells (ADR 0049).
    #[must_use]
    pub fn with_cargo_target_dir(mut self, cargo_target_dir: Option<PathBuf>) -> Self {
        self.environment = self.environment.with_cargo_target_dir(cargo_target_dir);
        self
    }

    /// Sets an optional `RUSTC_WRAPPER` (`sccache`) exported to child shells (ADR 0049).
    #[must_use]
    pub fn with_rustc_wrapper(mut self, rustc_wrapper: Option<PathBuf>) -> Self {
        self.environment = self.environment.with_rustc_wrapper(rustc_wrapper);
        self
    }

    /// Overrides the resolved `ionice` helper path (`None` disables the Linux I/O wrapper).
    ///
    /// The default resolution probes `/usr/bin/ionice`, `/bin/ionice`, then the child `PATH`.
    #[must_use]
    pub fn with_ionice(mut self, ionice: Option<PathBuf>) -> Self {
        self.ionice = ionice;
        self
    }

    /// Returns the scheduling priority applied to child process groups.
    #[must_use]
    pub fn priority(&self) -> ShellPriority {
        self.priority
    }

    /// Returns the `ionice` helper wrapping the shell under [`ShellPriority::Low`], if any.
    ///
    /// I/O priority is Linux-only, so other Unix hosts only lower the CPU nice value.
    fn ionice_wrapper(&self) -> Option<&Path> {
        if !cfg!(target_os = "linux") || !self.priority.is_low() {
            return None;
        }
        self.ionice.as_deref()
    }

    /// Returns the deterministic `shell.exec` descriptor.
    #[must_use]
    pub fn descriptor() -> ToolDescriptor {
        shell_descriptor()
    }

    /// Runs one command with `/bin/bash --noprofile --norc -c <command>`.
    ///
    /// The child runs in its own process group with `stdin` attached to `/dev/null` and the
    /// minimal non-interactive environment. Under [`ShellPriority::Low`] (the default) the group
    /// is reniced to [`LOW_PRIORITY_NICE`] right after spawn and, on Linux, wrapped in
    /// `ionice -c 2 -n 7 -t` when an `ionice` helper is available (ADR 0048); priority handling is
    /// best-effort and never fails the call. `stdout` and `stderr` are drained concurrently past
    /// the 1 MiB cap, lossily decoded as UTF-8, cleaned of `\r` progress frames and ANSI CSI/OSC
    /// sequences, and bounded 1/3 head + 2/3 tail on line boundaries with an exact omitted
    /// lines/bytes marker. On timeout the whole process group receives `SIGTERM`, then `SIGKILL`
    /// after [`KILL_GRACE`], and partial output is returned with `timed_out: true`. On Stop the
    /// group is terminated the same way and [`ToolError::Cancelled`] is returned.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Validation`] for an invalid timeout or NUL cwd, [`ToolError::Io`] when
    /// the cwd cannot be resolved or the process cannot be spawned or waited, and
    /// [`ToolError::Cancelled`] when Stop cancels the call.
    pub async fn execute(
        &self,
        ctx: &ToolContext,
        args: ShellExecArgs,
        cancel: &CancelToken,
    ) -> Result<ShellExecOutput, ToolError> {
        let timeout = resolve_timeout(args.timeout_ms)?;
        let cwd = resolve_cwd(ctx, args.cwd.as_deref()).await?;
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let mut command = match self.ionice_wrapper() {
            Some(ionice) => {
                // `ionice -c 2 -n 7 -t` sets best-effort I/O priority 7 and `exec`s bash in place,
                // so the child pid stays the process-group id (ADR 0048).
                let mut command = Command::new(ionice);
                command
                    .arg("-c")
                    .arg(LOW_PRIORITY_IO_CLASS)
                    .arg("-n")
                    .arg(LOW_PRIORITY_IO_LEVEL)
                    .arg("-t")
                    .arg(SHELL_PATH);
                command
            }
            None => Command::new(SHELL_PATH),
        };
        command
            .arg("--noprofile")
            .arg("--norc")
            .arg("-c")
            .arg(&args.command)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .process_group(0)
            .kill_on_drop(true);
        for (key, value) in self.environment.variables() {
            command.env(key, value);
        }
        let mut child = command.spawn().map_err(|error| ToolError::Io {
            message: format!("failed to spawn {SHELL_PATH}: {error}"),
        })?;
        let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
        apply_low_cpu_priority(self.priority, pgid);
        let mut guard = GroupKillGuard::new(pgid);
        let stdout = child.stdout.take().ok_or_else(|| ToolError::Io {
            message: "shell stdout pipe was not available".to_owned(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| ToolError::Io {
            message: "shell stderr pipe was not available".to_owned(),
        })?;
        let mut stdout_task: JoinHandle<String> =
            tokio::spawn(read_stream(stdout, SHELL_OUTPUT_CAP_BYTES));
        let mut stderr_task: JoinHandle<String> =
            tokio::spawn(read_stream(stderr, SHELL_OUTPUT_CAP_BYTES));
        let deadline = Instant::now() + timeout;
        let mut exit_status = None;
        let mut wait_done = false;
        let mut wait_error = None;
        let mut stdout_text = None;
        let mut stderr_text = None;
        let mut timed_out = false;
        let mut cancelled = false;
        {
            let wait = child.wait();
            tokio::pin!(wait);
            let cancelled_future = cancel.cancelled();
            tokio::pin!(cancelled_future);
            loop {
                if wait_done && stdout_text.is_some() && stderr_text.is_some() {
                    break;
                }
                tokio::select! {
                    biased;
                    () = &mut cancelled_future, if !cancelled => {
                        cancelled = true;
                        break;
                    }
                    () = tokio::time::sleep_until(deadline), if !timed_out => {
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
                    result = &mut stdout_task, if stdout_text.is_none() => {
                        stdout_text = Some(result.unwrap_or_else(|_| String::new()));
                    }
                    result = &mut stderr_task, if stderr_text.is_none() => {
                        stderr_text = Some(result.unwrap_or_else(|_| String::new()));
                    }
                }
            }
        }
        if timed_out || cancelled {
            terminate_process_group(
                &mut child,
                pgid,
                &mut wait_done,
                &mut exit_status,
                &mut wait_error,
                &mut stdout_task,
                &mut stderr_task,
                &mut stdout_text,
                &mut stderr_text,
            )
            .await;
            guard.disarm();
            if cancelled {
                return Err(ToolError::Cancelled);
            }
            let stdout = self.redactor.redact(&stdout_text.unwrap_or_default());
            let stderr = self.redactor.redact(&stderr_text.unwrap_or_default());
            return Ok(ShellExecOutput {
                exit_code: None,
                stdout,
                stderr,
                timed_out: true,
            });
        }
        guard.disarm();
        if let Some(message) = wait_error {
            return Err(ToolError::Io {
                message: format!("failed to wait for /bin/bash: {message}"),
            });
        }
        let exit_code = exit_status.and_then(|status| status.code());
        let stdout = self.redactor.redact(&stdout_text.unwrap_or_default());
        let stderr = self.redactor.redact(&stderr_text.unwrap_or_default());
        Ok(ShellExecOutput {
            exit_code,
            stdout,
            stderr,
            timed_out: false,
        })
    }
}

#[derive(Debug)]
struct GroupKillGuard {
    pgid: Option<i32>,
    armed: bool,
}

impl GroupKillGuard {
    fn new(pgid: Option<i32>) -> Self {
        Self { pgid, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for GroupKillGuard {
    fn drop(&mut self) {
        if self.armed
            && let Some(pgid) = self.pgid
        {
            signal_group(pgid, Signal::SIGKILL);
        }
    }
}

fn signal_group(pgid: i32, signal: Signal) -> bool {
    killpg(Pid::from_raw(pgid), signal).is_ok()
}

/// Resolves the Linux `ionice` helper from the fixed candidate paths, then the child `PATH`.
pub(crate) fn resolve_ionice(environment: &ShellEnvironment) -> Option<PathBuf> {
    IONICE_CANDIDATES
        .iter()
        .map(PathBuf::from)
        .chain(std::env::split_paths(&environment.path).map(|dir| dir.join("ionice")))
        .find(|candidate| is_executable_file(candidate))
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

/// Wraps a subprocess executable with Linux `ionice -c 2 -n 7 -t` under [`ShellPriority::Low`].
pub(crate) fn wrap_with_ionice(
    program: &Path,
    priority: ShellPriority,
    ionice: Option<&Path>,
) -> Command {
    if cfg!(target_os = "linux")
        && priority.is_low()
        && let Some(ionice) = ionice
    {
        // `ionice -c 2 -n 7 -t` sets best-effort I/O priority 7 and `exec`s the program in place,
        // so the child pid stays the process-group id (ADR 0048).
        let mut command = Command::new(ionice);
        command
            .arg("-c")
            .arg(LOW_PRIORITY_IO_CLASS)
            .arg("-n")
            .arg(LOW_PRIORITY_IO_LEVEL)
            .arg("-t")
            .arg(program);
        command
    } else {
        Command::new(program)
    }
}

/// Applies the configured scheduling priority to a freshly spawned child process group.
pub(crate) fn apply_low_cpu_priority(priority: ShellPriority, pgid: Option<i32>) {
    if !priority.is_low() {
        return;
    }
    let Some(pgid) = pgid else {
        return;
    };
    lower_process_group_nice(pgid);
}

/// Lowers one process group's CPU nice value to [`LOW_PRIORITY_NICE`] (ADR 0048).
///
/// The group is reniced only when the host process itself runs at a lower nice value, so a
/// process that is already at or below [`LOW_PRIORITY_NICE`] never has its priority raised
/// (`setpriority` would need `CAP_SYS_NICE` to do that anyway). The adjustment is best-effort:
/// `ESRCH` (a fast command that already exited) and `EPERM` (a restricted container or sandbox)
/// are ignored so priority handling can never break `shell.exec`.
#[cfg(unix)]
fn lower_process_group_nice(pgid: i32) {
    let Some(pid) = rustix::process::Pid::from_raw(pgid) else {
        return;
    };
    let current_nice = rustix::process::getpriority_process(None).unwrap_or(0);
    if current_nice >= LOW_PRIORITY_NICE {
        return;
    }
    let _ignored = rustix::process::setpriority_pgrp(Some(pid), LOW_PRIORITY_NICE);
}

#[cfg(not(unix))]
fn lower_process_group_nice(_pgid: i32) {}

#[expect(
    clippy::too_many_arguments,
    reason = "the process-group cleanup coordinates the child and both drain tasks"
)]
async fn terminate_process_group(
    child: &mut Child,
    pgid: Option<i32>,
    wait_done: &mut bool,
    exit_status: &mut Option<std::process::ExitStatus>,
    wait_error: &mut Option<String>,
    stdout_task: &mut JoinHandle<String>,
    stderr_task: &mut JoinHandle<String>,
    stdout_text: &mut Option<String>,
    stderr_text: &mut Option<String>,
) {
    if let Some(pgid) = pgid {
        signal_group(pgid, Signal::SIGTERM);
    } else if let Err(error) = child.start_kill() {
        wait_error.get_or_insert(error.to_string());
    }
    let grace_deadline = Instant::now() + KILL_GRACE;
    {
        let wait = child.wait();
        tokio::pin!(wait);
        loop {
            if *wait_done && stdout_text.is_some() && stderr_text.is_some() {
                break;
            }
            if Instant::now() >= grace_deadline {
                break;
            }
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(grace_deadline) => { break; }
                status = &mut wait, if !*wait_done => {
                    *wait_done = true;
                    if let Ok(status) = status {
                        *exit_status = Some(status);
                    }
                }
                result = &mut *stdout_task, if stdout_text.is_none() => {
                    *stdout_text = Some(result.unwrap_or_else(|_| String::new()));
                }
                result = &mut *stderr_task, if stderr_text.is_none() => {
                    *stderr_text = Some(result.unwrap_or_else(|_| String::new()));
                }
            }
        }
    }
    if let Some(pgid) = pgid {
        signal_group(pgid, Signal::SIGKILL);
    } else if let Err(error) = child.start_kill() {
        wait_error.get_or_insert(error.to_string());
    }
    let kill_deadline = Instant::now() + Duration::from_secs(2);
    {
        let wait = child.wait();
        tokio::pin!(wait);
        loop {
            if *wait_done && stdout_text.is_some() && stderr_text.is_some() {
                break;
            }
            if Instant::now() >= kill_deadline {
                break;
            }
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(kill_deadline) => { break; }
                status = &mut wait, if !*wait_done => {
                    *wait_done = true;
                    if let Ok(status) = status {
                        *exit_status = Some(status);
                    }
                }
                result = &mut *stdout_task, if stdout_text.is_none() => {
                    *stdout_text = Some(result.unwrap_or_else(|_| String::new()));
                }
                result = &mut *stderr_task, if stderr_text.is_none() => {
                    *stderr_text = Some(result.unwrap_or_else(|_| String::new()));
                }
            }
        }
    }
    if !*wait_done {
        if let Err(error) = child.kill().await {
            *wait_error = Some(error.to_string());
        }
        *wait_done = true;
    }
    stdout_task.abort();
    stderr_task.abort();
}

async fn resolve_cwd(ctx: &ToolContext, raw: Option<&str>) -> Result<PathBuf, ToolError> {
    let raw = raw.unwrap_or(".");
    if raw.as_bytes().contains(&0) {
        return Err(ToolError::Validation {
            message: "shell cwd contains a NUL byte".to_owned(),
        });
    }
    let requested = Path::new(raw);
    let joined = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        ctx.workspace_root.join(requested)
    };
    let canonical = tokio::fs::canonicalize(&joined)
        .await
        .map_err(|error| ToolError::Io {
            message: format!("cannot resolve shell cwd {}: {error}", joined.display()),
        })?;
    let metadata = tokio::fs::metadata(&canonical)
        .await
        .map_err(|error| ToolError::Io {
            message: format!("cannot inspect shell cwd {}: {error}", canonical.display()),
        })?;
    if !metadata.is_dir() {
        return Err(ToolError::Io {
            message: format!("shell cwd {} is not a directory", canonical.display()),
        });
    }
    Ok(canonical)
}

async fn read_stream<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> String {
    let mut sink = OutputSink::new(cap);
    let mut buffer = [0u8; READ_CHUNK_BYTES];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => sink.push_bytes(&buffer[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    sink.finish()
}

#[derive(Debug)]
struct CaptureSnapshot {
    head_len: usize,
    tail: VecDeque<u8>,
    total_bytes: u64,
    total_newlines: u64,
}

#[derive(Debug)]
struct StreamCapture {
    cap: usize,
    head: String,
    tail: VecDeque<u8>,
    total_bytes: u64,
    total_newlines: u64,
}

impl StreamCapture {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            head: String::new(),
            tail: VecDeque::new(),
            total_bytes: 0,
            total_newlines: 0,
        }
    }

    fn push_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(text.len() as u64);
        let newlines = text.bytes().filter(|byte| *byte == b'\n').count() as u64;
        self.total_newlines = self.total_newlines.saturating_add(newlines);
        if self.head.len() < self.cap {
            let remaining = self.cap - self.head.len();
            let end = if text.len() <= remaining {
                text.len()
            } else {
                text.floor_char_boundary(remaining)
            };
            self.head.push_str(&text[..end]);
        }
        self.tail.extend(text.as_bytes());
        if self.tail.len() > self.cap {
            let excess = self.tail.len() - self.cap;
            for _ in 0..excess {
                self.tail.pop_front();
            }
        }
    }

    fn snapshot(&self) -> CaptureSnapshot {
        CaptureSnapshot {
            head_len: self.head.len(),
            tail: self.tail.clone(),
            total_bytes: self.total_bytes,
            total_newlines: self.total_newlines,
        }
    }

    fn restore(&mut self, snapshot: CaptureSnapshot) {
        self.head.truncate(snapshot.head_len);
        self.tail = snapshot.tail;
        self.total_bytes = snapshot.total_bytes;
        self.total_newlines = snapshot.total_newlines;
    }

    fn finalize(&self) -> String {
        let cap = self.cap;
        let total = usize::try_from(self.total_bytes).unwrap_or(usize::MAX);
        if total <= cap {
            return self.head.clone();
        }
        let content_budget = cap.saturating_sub(TRUNCATION_MARKER_RESERVE_BYTES);
        let head_budget = content_budget / 3;
        let mut tail_budget = content_budget - head_budget;
        let head_end = line_bounded_prefix_end(&self.head, head_budget);
        loop {
            let tail_bytes: Vec<u8> = self.tail.iter().copied().collect();
            let tail_start = tail_char_boundary(&tail_bytes);
            let tail_text = std::str::from_utf8(&tail_bytes[tail_start..]).unwrap_or("");
            let tail_start_rel = line_bounded_suffix_start(tail_text, tail_budget);
            let tail_abs = self
                .total_bytes
                .saturating_sub((tail_bytes.len() - tail_start) as u64);
            let tail_start_abs = tail_abs.saturating_add(tail_start_rel as u64);
            let omitted_bytes = tail_start_abs.saturating_sub(head_end as u64);
            let head_newlines = self.head[..head_end]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count() as u64;
            let tail_newlines = tail_text[tail_start_rel..]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count() as u64;
            let omitted_newlines = self
                .total_newlines
                .saturating_sub(head_newlines)
                .saturating_sub(tail_newlines);
            let ends_with_newline =
                tail_start_rel > 0 && tail_text.as_bytes().get(tail_start_rel - 1) == Some(&b'\n');
            let omitted_lines = if omitted_bytes == 0 || ends_with_newline {
                omitted_newlines
            } else {
                omitted_newlines.saturating_add(1)
            };
            let head_part = &self.head[..head_end];
            let needs_newline = !head_part.is_empty() && !head_part.ends_with('\n');
            let marker =
                format!("[truncated: {omitted_lines} lines / {omitted_bytes} bytes omitted]");
            let tail_part = &tail_text[tail_start_rel..];
            let output_len =
                head_end + usize::from(needs_newline) + marker.len() + 1 + tail_part.len();
            if output_len <= cap || tail_budget == 0 {
                let mut out = String::with_capacity(output_len);
                out.push_str(head_part);
                if needs_newline {
                    out.push('\n');
                }
                out.push_str(&marker);
                out.push('\n');
                out.push_str(tail_part);
                return out;
            }
            let excess = output_len - cap;
            tail_budget = tail_budget.saturating_sub(excess.max(1));
        }
    }
}

fn line_bounded_prefix_end(text: &str, budget: usize) -> usize {
    let index = text.floor_char_boundary(budget);
    if let Some(position) = text[..index].rfind('\n') {
        return position + 1;
    }
    index
}

fn line_bounded_suffix_start(text: &str, budget: usize) -> usize {
    let raw_start = text.len().saturating_sub(budget);
    let start = text.ceil_char_boundary(raw_start);
    if start == 0 {
        return 0;
    }
    if text.as_bytes()[start - 1] == b'\n' {
        return start;
    }
    if let Some(offset) = text[start..].find('\n') {
        return start + offset + 1;
    }
    start
}

fn tail_char_boundary(bytes: &[u8]) -> usize {
    for skip in 0..=bytes.len().min(3) {
        if std::str::from_utf8(&bytes[skip..]).is_ok() {
            return skip;
        }
    }
    0
}

struct OutputSinkState {
    capture: StreamCapture,
    line: String,
    overflow: Option<CaptureSnapshot>,
    line_overflowed: bool,
    pending_cr: bool,
}

impl OutputSinkState {
    fn emit_line_end(&mut self) {
        if self.line_overflowed {
            self.line_overflowed = false;
            self.overflow = None;
            self.capture.push_str("\n");
        } else {
            let mut line = std::mem::take(&mut self.line);
            line.push('\n');
            self.capture.push_str(&line);
        }
    }

    fn clear_line(&mut self) {
        if self.line_overflowed {
            self.line_overflowed = false;
            if let Some(snapshot) = self.overflow.take() {
                self.capture.restore(snapshot);
            }
        }
        self.line.clear();
    }

    fn push_line_char(&mut self, ch: char) {
        if self.line_overflowed {
            let mut buffer = [0u8; 4];
            self.capture.push_str(ch.encode_utf8(&mut buffer));
            return;
        }
        self.line.push(ch);
        if self.line.len() >= self.capture.cap {
            let snapshot = self.capture.snapshot();
            let line = std::mem::take(&mut self.line);
            self.capture.push_str(&line);
            self.overflow = Some(snapshot);
            self.line_overflowed = true;
        }
    }
}

impl vte::Perform for OutputSinkState {
    fn print(&mut self, ch: char) {
        if self.pending_cr {
            self.pending_cr = false;
            self.clear_line();
        }
        self.push_line_char(ch);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\r' => {
                self.pending_cr = true;
            }
            b'\n' => {
                self.pending_cr = false;
                self.emit_line_end();
            }
            b'\t' => {
                if self.pending_cr {
                    self.pending_cr = false;
                    self.clear_line();
                }
                self.push_line_char('\t');
            }
            _ => {}
        }
    }
}

struct OutputSink {
    parser: vte::Parser,
    state: OutputSinkState,
}

impl OutputSink {
    fn new(cap: usize) -> Self {
        Self {
            parser: vte::Parser::new(),
            state: OutputSinkState {
                capture: StreamCapture::new(cap),
                line: String::new(),
                overflow: None,
                line_overflowed: false,
                pending_cr: false,
            },
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.state, bytes);
    }

    fn finish(mut self) -> String {
        // Flush any dangling partial UTF-8 sequence at EOF into U+FFFD without emitting text.
        self.parser.advance(&mut self.state, &[0x1b]);
        self.state.pending_cr = false;
        if !self.state.line_overflowed {
            let line = std::mem::take(&mut self.state.line);
            self.state.capture.push_str(&line);
        }
        self.state.capture.finalize()
    }
}

#[cfg(test)]
mod tests;
