//! Hardened `git` subprocess execution with bounded capture, timeout, and process-group kill.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use harutal_config::schema::ShellPriority;
use harutal_core::error::ToolError;
use harutal_core::traits::CancelToken;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{Child, Command};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;

use crate::redactor::SecretRedactor;
use crate::tools::shell::{KILL_GRACE, ShellEnvironment, apply_low_cpu_priority, wrap_with_ionice};

/// Hard cap on retained stderr bytes (stderr is still drained to EOF past this cap).
pub(super) const STDERR_CAP_BYTES: usize = 65_536;
/// Default metadata retention cap (8 MiB); exceeding it fails closed for metadata commands.
pub(super) const METADATA_CAP_BYTES: usize = 8 * 1024 * 1024;

const READ_CHUNK_BYTES: usize = 16 * 1024;
const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Bounded retained bytes plus exact untruncated byte count of a fully drained stream.
#[derive(Debug)]
pub(super) struct StreamCapture {
    pub total_bytes: u64,
    pub bytes: Vec<u8>,
    pub overflowed: bool,
}

/// Completed `git` child output after exit and full stdout/stderr drain.
#[derive(Debug)]
pub(super) struct GitCommandOutput {
    pub status: ExitStatus,
    pub stdout: StreamCapture,
    pub stderr: StreamCapture,
}

/// Builds a hardened non-interactive `git` command with global flags before `<sub>`.
pub(super) fn git_command(
    program: &Path,
    workspace_root: &Path,
    sub: &str,
    args: &[OsString],
    priority: ShellPriority,
    ionice: Option<&Path>,
) -> Command {
    let mut command = wrap_with_ionice(program, priority, ionice);
    command
        .current_dir(workspace_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .process_group(0)
        .kill_on_drop(true);
    for (key, value) in ShellEnvironment::from_host().variables() {
        command.env(key, value);
    }
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("LC_ALL", "C");
    // ADR 0054 (H1 Option A): stop repository discovery at workspace_root so subdirectory
    // workspaces and non-git directories inside an enclosing repo never leak parent history.
    if let Some(parent) = workspace_root.parent()
        && parent != workspace_root
    {
        command.env("GIT_CEILING_DIRECTORIES", parent);
    }

    for arg in [
        "--no-pager",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.pager=cat",
        "-c",
        "core.quotePath=true",
        "-c",
        "core.attributesFile=/dev/null",
        "-c",
        "color.ui=false",
        "-c",
        "status.relativePaths=false",
        "-c",
        "status.submoduleSummary=false",
        "-c",
        "diff.external=",
        "-c",
        "diff.relative=false",
        "-c",
        "diff.submodule=short",
        "-c",
        "log.showSignature=false",
        "-c",
        "log.follow=false",
        "-c",
        "gpg.program=/bin/false",
    ] {
        command.arg(arg);
    }
    command.arg(sub);
    command.args(args);
    command
}

/// Runs one child to completion, selecting on cancellation, deadline, exit, and stream drains.
///
/// # Errors
///
/// Returns [`ToolError::Cancelled`] on cancellation, [`ToolError::Io`] on timeout, spawn, wait, or
/// stream failure, and kills the whole process group in every non-clean-completion case (as well as
/// in `Drop` of the future via the armed guard).
#[expect(
    clippy::too_many_arguments,
    reason = "subprocess runner explicitly passes deadline, timeout label, cap, priority, redactor, and cancel token"
)]
pub(super) async fn run_command(
    command: &mut Command,
    label: &str,
    deadline: Instant,
    total_timeout: Duration,
    keep_cap: usize,
    priority: ShellPriority,
    redactor: &SecretRedactor,
    cancel: &CancelToken,
) -> Result<GitCommandOutput, ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(io_error(
            redactor,
            &format!(
                "git {label} timed out after {} ms",
                total_timeout.as_millis()
            ),
        ));
    }
    let mut child = spawn_child(command, label, redactor, cancel).await?;
    let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
    let mut guard = GroupKillGuard::new(pgid);
    apply_low_cpu_priority(priority, pgid);
    let stdout = child.stdout.take().ok_or_else(|| {
        io_error(
            redactor,
            &format!("git {label} stdout pipe was not available"),
        )
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        io_error(
            redactor,
            &format!("git {label} stderr pipe was not available"),
        )
    })?;

    let mut state = TaskState {
        stdout_task: tokio::spawn(read_stream(stdout, keep_cap)),
        stderr_task: tokio::spawn(read_stream(stderr, STDERR_CAP_BYTES)),
        stdout_out: None,
        stderr_out: None,
        wait_done: false,
        exit_status: None,
        wait_error: None,
    };
    let mut timed_out = false;
    let mut cancelled = false;
    {
        let wait = child.wait();
        tokio::pin!(wait);
        let cancelled_future = cancel.cancelled();
        tokio::pin!(cancelled_future);
        loop {
            if state.all_done() {
                break;
            }
            tokio::select! {
                biased;
                () = &mut cancelled_future => {
                    cancelled = true;
                    break;
                }
                () = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    break;
                }
                status = &mut wait, if !state.wait_done => {
                    state.wait_done = true;
                    match status {
                        Ok(status) => state.exit_status = Some(status),
                        Err(error) => state.wait_error = Some(error.to_string()),
                    }
                }
                result = &mut state.stdout_task, if state.stdout_out.is_none() => {
                    state.stdout_out = Some(map_join(result));
                }
                result = &mut state.stderr_task, if state.stderr_out.is_none() => {
                    state.stderr_out = Some(map_join(result));
                }
            }
        }
    }

    if timed_out || cancelled {
        terminate_process_group(&mut child, pgid, &mut state).await;
        guard.disarm();
        if cancelled {
            return Err(ToolError::Cancelled);
        }
        return Err(io_error(
            redactor,
            &format!(
                "git {label} timed out after {} ms",
                total_timeout.as_millis()
            ),
        ));
    }

    guard.disarm();
    if let Some(error) = state.wait_error.take() {
        return Err(io_error(
            redactor,
            &format!("failed to wait for git {label}: {error}"),
        ));
    }
    let status = state.exit_status.take().ok_or_else(|| {
        io_error(
            redactor,
            &format!("git {label} finished without an exit status"),
        )
    })?;
    let stdout = take_capture(state.stdout_out.take(), "stdout", label, redactor)?;
    let stderr = take_capture(state.stderr_out.take(), "stderr", label, redactor)?;
    Ok(GitCommandOutput {
        status,
        stdout,
        stderr,
    })
}

struct TaskState {
    stdout_task: JoinHandle<io::Result<StreamCapture>>,
    stderr_task: JoinHandle<io::Result<StreamCapture>>,
    stdout_out: Option<io::Result<StreamCapture>>,
    stderr_out: Option<io::Result<StreamCapture>>,
    wait_done: bool,
    exit_status: Option<ExitStatus>,
    wait_error: Option<String>,
}

impl TaskState {
    fn all_done(&self) -> bool {
        self.wait_done && self.stdout_out.is_some() && self.stderr_out.is_some()
    }

    fn abort_tasks(&self) {
        self.stdout_task.abort();
        self.stderr_task.abort();
    }
}

impl Drop for TaskState {
    fn drop(&mut self) {
        self.abort_tasks();
    }
}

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

async fn spawn_child(
    command: &mut Command,
    label: &str,
    redactor: &SecretRedactor,
    cancel: &CancelToken,
) -> Result<Child, ToolError> {
    // Concurrent `fork`+`exec` in another thread can briefly hold a write fd open to a freshly
    // created script (`ETXTBSY`); retry transient executable-busy errors like Rust std does.
    let mut attempts = 0_u32;
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy && attempts < 20 => {
                attempts += 1;
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => {
                return Err(io_error(
                    redactor,
                    &format!("failed to spawn git {label}: {error}"),
                ));
            }
        }
    }
}

fn io_error(redactor: &SecretRedactor, message: &str) -> ToolError {
    ToolError::Io {
        message: redactor.redact(message),
    }
}

fn map_join(result: Result<io::Result<StreamCapture>, JoinError>) -> io::Result<StreamCapture> {
    result.unwrap_or_else(|error| Err(io::Error::other(error)))
}

fn take_capture(
    capture: Option<io::Result<StreamCapture>>,
    stream: &str,
    label: &str,
    redactor: &SecretRedactor,
) -> Result<StreamCapture, ToolError> {
    match capture {
        Some(Ok(capture)) => Ok(capture),
        Some(Err(error)) => Err(io_error(
            redactor,
            &format!("failed to drain git {label} {stream}: {error}"),
        )),
        None => Err(io_error(
            redactor,
            &format!("git {label} {stream} drain did not finish"),
        )),
    }
}

async fn read_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    keep_cap: usize,
) -> io::Result<StreamCapture> {
    let mut retained = Vec::with_capacity(keep_cap.min(64 * 1024));
    let mut total_bytes = 0_u64;
    let mut buffer = [0_u8; READ_CHUNK_BYTES];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => {
                total_bytes = total_bytes.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
                let remaining = keep_cap.saturating_sub(retained.len());
                let keep = read.min(remaining);
                retained.extend_from_slice(&buffer[..keep]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let retained_len = u64::try_from(retained.len()).unwrap_or(u64::MAX);
    Ok(StreamCapture {
        total_bytes,
        bytes: retained,
        overflowed: retained_len < total_bytes,
    })
}

async fn terminate_process_group(child: &mut Child, pgid: Option<i32>, state: &mut TaskState) {
    if let Some(pgid) = pgid {
        signal_group(pgid, Signal::SIGTERM);
    } else if let Err(error) = child.start_kill() {
        state.wait_error.get_or_insert_with(|| error.to_string());
    }

    let grace_deadline = Instant::now() + KILL_GRACE;
    {
        let wait = child.wait();
        tokio::pin!(wait);
        loop {
            if state.all_done() || Instant::now() >= grace_deadline {
                break;
            }
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(grace_deadline) => { break; }
                status = &mut wait, if !state.wait_done => {
                    state.wait_done = true;
                    match status {
                        Ok(status) => state.exit_status = Some(status),
                        Err(error) => {
                            state.wait_error.get_or_insert_with(|| error.to_string());
                        }
                    }
                }
                result = &mut state.stdout_task, if state.stdout_out.is_none() => {
                    state.stdout_out = Some(map_join(result));
                }
                result = &mut state.stderr_task, if state.stderr_out.is_none() => {
                    state.stderr_out = Some(map_join(result));
                }
            }
        }
    }

    if state.all_done() {
        return;
    }

    if !state.wait_done {
        if let Some(pgid) = pgid {
            signal_group(pgid, Signal::SIGKILL);
        }
        if let Err(error) = child.start_kill() {
            state.wait_error.get_or_insert_with(|| error.to_string());
        }
    }

    let kill_deadline = Instant::now() + KILL_WAIT_TIMEOUT;
    {
        let wait = child.wait();
        tokio::pin!(wait);
        loop {
            if state.all_done() || Instant::now() >= kill_deadline {
                break;
            }
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(kill_deadline) => { break; }
                status = &mut wait, if !state.wait_done => {
                    state.wait_done = true;
                    match status {
                        Ok(status) => state.exit_status = Some(status),
                        Err(error) => {
                            state.wait_error.get_or_insert_with(|| error.to_string());
                        }
                    }
                }
                result = &mut state.stdout_task, if state.stdout_out.is_none() => {
                    state.stdout_out = Some(map_join(result));
                }
                result = &mut state.stderr_task, if state.stderr_out.is_none() => {
                    state.stderr_out = Some(map_join(result));
                }
            }
        }
    }

    if !state.wait_done {
        if let Err(error) = child.kill().await {
            state.wait_error.get_or_insert_with(|| error.to_string());
        }
        state.wait_done = true;
    }
    state.abort_tasks();
}
