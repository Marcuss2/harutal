//! Profile-free process-group shell execution with bounded output and immediate Stop.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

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

const TRUNCATION_MARKER_RESERVE_BYTES: usize = 128;
const READ_CHUNK_BYTES: usize = 8_192;
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const DEFAULT_HOME: &str = "/";
const DEFAULT_USER: &str = "user";
const DEFAULT_LANG: &str = "C.UTF-8";
const DEFAULT_TMPDIR: &str = "/tmp";
const LF_CODE: u32 = 0x0a;
const CR_CODE: u32 = 0x0d;
const ESC_CODE: u32 = 0x1b;
const BEL_CODE: u32 = 0x07;
const BACKSLASH_CODE: u32 = 0x5c;
const CSI_OPEN_CODE: u32 = 0x5b;
const OSC_OPEN_CODE: u32 = 0x5d;
const ST_STRING_CODES: [u32; 4] = [0x50, 0x58, 0x5e, 0x5f];
const REPLACEMENT_CHAR: char = char::from_u32(0xFFFD).unwrap();

/// The minimal non-interactive environment passed to `shell.exec` children.
///
/// Only the named variables required by the v1 security specification are ever exported:
/// `PATH`, `HOME`, `USER`, `LANG`, `TMPDIR`, `SHELL`, `TERM=dumb`, `NO_COLOR=1`, `PAGER=cat`,
/// `GIT_PAGER=cat`, `GIT_EDITOR=true`, and `GIT_TERMINAL_PROMPT=0`. No other host environment
/// variable (in particular credentials) is inherited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellEnvironment {
    path: OsString,
    home: OsString,
    user: OsString,
    lang: OsString,
    tmpdir: OsString,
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
        }
    }

    /// Returns the exact ordered `(name, value)` pairs exported to the child process.
    #[must_use]
    pub fn variables(&self) -> Vec<(&'static str, OsString)> {
        vec![
            ("PATH", self.path.clone()),
            ("HOME", self.home.clone()),
            ("USER", self.user.clone()),
            ("LANG", self.lang.clone()),
            ("TMPDIR", self.tmpdir.clone()),
            ("SHELL", OsString::from("/bin/bash")),
            ("TERM", OsString::from("dumb")),
            ("NO_COLOR", OsString::from("1")),
            ("PAGER", OsString::from("cat")),
            ("GIT_PAGER", OsString::from("cat")),
            ("GIT_EDITOR", OsString::from("true")),
            ("GIT_TERMINAL_PROMPT", OsString::from("0")),
        ]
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
        description: "Run a shell command with `/bin/bash --noprofile --norc`.".to_owned(),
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
}

impl ShellExecutor {
    /// Creates an executor using the host environment allowlist.
    #[must_use]
    pub fn new(redactor: SecretRedactor) -> Self {
        Self {
            redactor,
            environment: ShellEnvironment::from_host(),
        }
    }

    /// Creates an executor with an explicit minimal environment.
    #[must_use]
    pub fn with_environment(redactor: SecretRedactor, environment: ShellEnvironment) -> Self {
        Self {
            redactor,
            environment,
        }
    }

    /// Returns the deterministic `shell.exec` descriptor.
    #[must_use]
    pub fn descriptor() -> ToolDescriptor {
        shell_descriptor()
    }

    /// Runs one command with `/bin/bash --noprofile --norc -c <command>`.
    ///
    /// The child runs in its own Linux process group with `stdin` attached to `/dev/null` and the
    /// minimal non-interactive environment. `stdout` and `stderr` are drained concurrently past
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
        let mut command = Command::new("/bin/bash");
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
            message: format!("failed to spawn /bin/bash: {error}"),
        })?;
        let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscapeState {
    Normal,
    Escape,
    Csi,
    Osc,
    OscEscape,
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
                floor_char_boundary(text, remaining)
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

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn line_bounded_prefix_end(text: &str, budget: usize) -> usize {
    let index = floor_char_boundary(text, budget);
    if let Some(position) = text[..index].rfind('\n') {
        return position + 1;
    }
    index
}

fn line_bounded_suffix_start(text: &str, budget: usize) -> usize {
    let raw_start = text.len().saturating_sub(budget);
    let start = ceil_char_boundary(text, raw_start);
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

#[derive(Debug)]
struct OutputSink {
    capture: StreamCapture,
    line: String,
    overflow: Option<CaptureSnapshot>,
    line_overflowed: bool,
    pending_cr: bool,
    escape: EscapeState,
    utf8_pending: Vec<u8>,
}

impl OutputSink {
    fn new(cap: usize) -> Self {
        Self {
            capture: StreamCapture::new(cap),
            line: String::new(),
            overflow: None,
            line_overflowed: false,
            pending_cr: false,
            escape: EscapeState::Normal,
            utf8_pending: Vec::new(),
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        self.utf8_pending.extend_from_slice(bytes);
        loop {
            let decoded = match std::str::from_utf8(&self.utf8_pending) {
                Ok(valid) => Ok(valid.to_owned()),
                Err(error) => Err((error.valid_up_to(), error.error_len())),
            };
            match decoded {
                Ok(valid) => {
                    self.utf8_pending.clear();
                    if !valid.is_empty() {
                        self.process_text(&valid);
                    }
                    break;
                }
                Err((valid_up_to, error_len)) => {
                    if valid_up_to > 0 {
                        let text =
                            String::from_utf8_lossy(&self.utf8_pending[..valid_up_to]).into_owned();
                        self.utf8_pending.drain(..valid_up_to);
                        self.process_text(&text);
                    }
                    match error_len {
                        Some(invalid_len) => {
                            self.utf8_pending.drain(..invalid_len);
                            self.process_char(REPLACEMENT_CHAR);
                        }
                        None => break,
                    }
                }
            }
        }
    }

    fn process_text(&mut self, text: &str) {
        for ch in text.chars() {
            self.process_char(ch);
        }
    }

    fn process_char(&mut self, ch: char) {
        match self.escape {
            EscapeState::Normal => self.process_normal(ch),
            EscapeState::Escape => {
                let code = ch as u32;
                if code == CSI_OPEN_CODE {
                    self.escape = EscapeState::Csi;
                } else if code == OSC_OPEN_CODE || ST_STRING_CODES.contains(&code) {
                    self.escape = EscapeState::Osc;
                } else {
                    self.escape = EscapeState::Normal;
                    if !(0x20..=0x7e).contains(&code) {
                        self.process_normal(ch);
                    }
                }
            }
            EscapeState::Csi => {
                let code = ch as u32;
                if (0x40..=0x7e).contains(&code) {
                    self.escape = EscapeState::Normal;
                } else if !(0x20..=0x3f).contains(&code) {
                    self.escape = EscapeState::Normal;
                    self.process_normal(ch);
                }
            }
            EscapeState::Osc => {
                let code = ch as u32;
                if code == BEL_CODE {
                    self.escape = EscapeState::Normal;
                } else if code == ESC_CODE {
                    self.escape = EscapeState::OscEscape;
                }
            }
            EscapeState::OscEscape => {
                let code = ch as u32;
                if code == BACKSLASH_CODE {
                    self.escape = EscapeState::Normal;
                } else if code != ESC_CODE {
                    self.escape = EscapeState::Osc;
                }
            }
        }
    }

    fn process_normal(&mut self, ch: char) {
        if self.pending_cr {
            self.pending_cr = false;
            if (ch as u32) == LF_CODE {
                self.emit_line_end();
                return;
            }
            self.clear_line();
        }
        let code = ch as u32;
        if code == ESC_CODE {
            self.escape = EscapeState::Escape;
        } else if code == CR_CODE {
            self.pending_cr = true;
        } else if code == LF_CODE {
            self.emit_line_end();
        } else {
            self.push_line_char(ch);
        }
    }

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

    fn finish(mut self) -> String {
        if !self.utf8_pending.is_empty() {
            let text = String::from_utf8_lossy(&self.utf8_pending).into_owned();
            self.utf8_pending.clear();
            self.process_text(&text);
        }
        self.pending_cr = false;
        if !self.line_overflowed {
            let line = std::mem::take(&mut self.line);
            self.capture.push_str(&line);
        }
        self.capture.finalize()
    }
}

#[cfg(test)]
mod tests {
    use harutal_core::policy::PermissionMode;
    use tempfile::TempDir;

    use super::*;

    fn workspace() -> TempDir {
        tempfile::tempdir().unwrap()
    }

    fn context(root: &Path) -> ToolContext {
        ToolContext {
            session_id: "00000000-0000-7000-8000-000000000001".parse().unwrap(),
            workspace_root: root.to_path_buf(),
            permission_mode: PermissionMode::DangerFullAccess,
        }
    }

    fn host_path() -> String {
        std::env::var("PATH").unwrap_or_else(|_| DEFAULT_PATH.to_owned())
    }

    fn test_environment(home: &Path) -> ShellEnvironment {
        let path = host_path();
        let home = home.to_path_buf();
        ShellEnvironment::from_lookup(move |name| match name {
            "PATH" => Some(OsString::from(&path)),
            "HOME" => Some(OsString::from(home.as_os_str())),
            "USER" => Some(OsString::from("harutal-test")),
            "LANG" => Some(OsString::from("C.UTF-8")),
            "TMPDIR" => Some(OsString::from("/tmp")),
            "HARUTAL_SECRET" => Some(OsString::from("super-secret-canary")),
            _ => None,
        })
    }

    async fn run(executor: &ShellExecutor, ctx: &ToolContext, command: &str) -> ShellExecOutput {
        executor
            .execute(
                ctx,
                ShellExecArgs {
                    command: command.to_owned(),
                    cwd: None,
                    timeout_ms: Some(20_000),
                },
                &CancelToken::new(),
            )
            .await
            .unwrap()
    }

    fn parse_marker(output: &str) -> (usize, usize, String, String) {
        let marker_start = output.find("[truncated: ").expect("marker present");
        let marker_end = marker_start + output[marker_start..].find(']').expect("marker end") + 1;
        let marker = output[marker_start..marker_end].to_owned();
        let inner = &marker["[truncated: ".len()..marker.len() - 1];
        let (lines_part, bytes_part) = inner.split_once(" lines / ").expect("lines separator");
        let bytes_part = bytes_part
            .strip_suffix(" bytes omitted")
            .expect("bytes suffix");
        let omitted_lines = lines_part.parse::<usize>().unwrap();
        let omitted_bytes = bytes_part.parse::<usize>().unwrap();
        let head = output[..marker_start].to_owned();
        let tail = output[marker_end..]
            .strip_prefix('\n')
            .unwrap_or_else(|| &output[marker_end..])
            .to_owned();
        (omitted_lines, omitted_bytes, head, tail)
    }

    #[test]
    fn descriptor_and_timeout_validation_match_the_v1_contract() {
        assert_eq!(
            resolve_timeout(None).unwrap(),
            Duration::from_millis(300_000)
        );
        assert_eq!(
            resolve_timeout(Some(600_000)).unwrap(),
            Duration::from_millis(600_000)
        );
        assert!(matches!(
            resolve_timeout(Some(0)),
            Err(ToolError::Validation { .. })
        ));
        assert!(matches!(
            resolve_timeout(Some(600_001)),
            Err(ToolError::Validation { .. })
        ));
        let descriptor = shell_descriptor();
        assert_eq!(descriptor.name.to_string(), "shell.exec");
        let params: Vec<&str> = descriptor.params.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(params, vec!["command", "cwd", "timeout_ms"]);
        assert!(descriptor.params[0].required, "command is required");
        assert!(!descriptor.annotations.read_only, "shell is not read-only");
    }

    #[tokio::test]
    async fn minimal_environment_has_no_host_secrets_and_no_profile_sourcing() {
        let home = workspace();
        std::fs::write(
            home.path().join(".bashrc"),
            "export HARUTAL_PROFILE_MARKER=sourced\nexport HARUTAL_SECRET=sourced\n",
        )
        .unwrap();
        std::fs::write(
            home.path().join(".profile"),
            "export HARUTAL_PROFILE_MARKER=sourced\n",
        )
        .unwrap();
        let environment = test_environment(home.path());
        let executor = ShellExecutor::with_environment(SecretRedactor::empty(), environment);
        let workspace = workspace();
        let ctx = context(workspace.path());
        let output = run(
            &executor,
            &ctx,
            r#"printf "%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s" "$PATH" "$HOME" "$USER" "$LANG" "$TMPDIR" "$SHELL" "$TERM" "$NO_COLOR" "$PAGER" "$GIT_PAGER" "$GIT_EDITOR" "$GIT_TERMINAL_PROMPT""#,
        )
        .await;
        assert_eq!(output.exit_code, Some(0));
        assert!(!output.timed_out, "command completes");
        let parts: Vec<&str> = output.stdout.split('|').collect();
        assert_eq!(parts.len(), 12, "all twelve named variables are exported");
        assert_eq!(parts[5], "/bin/bash", "SHELL is /bin/bash");
        assert_eq!(parts[6], "dumb", "TERM is dumb");
        assert_eq!(parts[7], "1", "NO_COLOR is 1");
        assert_eq!(parts[8], "cat", "PAGER is cat");
        assert_eq!(parts[9], "cat", "GIT_PAGER is cat");
        assert_eq!(parts[10], "true", "GIT_EDITOR is true");
        assert_eq!(parts[11], "0", "GIT_TERMINAL_PROMPT is 0");
        let markers = run(
            &executor,
            &ctx,
            r#"printf "%s|%s|%s" "${HARUTAL_SECRET-unset}" "${HARUTAL_PROFILE_MARKER-unset}" "$(shopt -q login_shell; echo $?)""#,
        )
        .await;
        assert_eq!(markers.stdout, "unset|unset|1");
        let env_output = run(&executor, &ctx, "env").await;
        assert!(
            !env_output.stdout.contains("super-secret-canary"),
            "host secret must not leak into the shell environment"
        );
        let mut names: Vec<String> = env_output
            .stdout
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name.to_owned()))
            .collect();
        names.sort();
        for name in &names {
            assert!(
                matches!(
                    name.as_str(),
                    "PATH"
                        | "HOME"
                        | "USER"
                        | "LANG"
                        | "TMPDIR"
                        | "SHELL"
                        | "TERM"
                        | "NO_COLOR"
                        | "PAGER"
                        | "GIT_PAGER"
                        | "GIT_EDITOR"
                        | "GIT_TERMINAL_PROMPT"
                        | "PWD"
                        | "SHLVL"
                        | "_"
                ),
                "unexpected environment variable {name}"
            );
        }
    }

    #[tokio::test]
    async fn stdin_is_dev_null_so_interactive_prompts_fail_fast() {
        let executor = ShellExecutor::new(SecretRedactor::empty());
        let workspace = workspace();
        let ctx = context(workspace.path());
        let started = Instant::now();
        let output = executor
            .execute(
                &ctx,
                ShellExecArgs {
                    command: r#"read -r answer; echo "rc=$?""#.to_owned(),
                    cwd: None,
                    timeout_ms: Some(5_000),
                },
                &CancelToken::new(),
            )
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "read must not hang"
        );
        assert!(!output.timed_out, "read reached EOF instead of timing out");
        assert_eq!(output.stdout, "rc=1\n");
        let cat = run(&executor, &ctx, "cat").await;
        assert_eq!(cat.exit_code, Some(0));
        assert!(cat.stdout.is_empty(), "cat saw EOF on stdin");
    }

    #[tokio::test]
    async fn heavy_concurrent_stdout_and_stderr_drain_without_deadlock() {
        let executor = ShellExecutor::new(SecretRedactor::empty());
        let workspace = workspace();
        let ctx = context(workspace.path());
        let command = r#"i=0; while [ "$i" -lt 20000 ]; do printf "out-%s\n" "$i"; printf "err-%s\n" "$i" >&2; i=$((i+1)); done"#;
        let output = run(&executor, &ctx, command).await;
        assert_eq!(output.exit_code, Some(0));
        assert!(!output.timed_out, "heavy output completes");
        assert_eq!(output.stdout.lines().count(), 20_000);
        assert_eq!(output.stderr.lines().count(), 20_000);
        assert!(
            output.stdout.starts_with("out-0\n"),
            "stdout begins in order"
        );
        assert!(
            output.stdout.ends_with("out-19999\n"),
            "stdout ends in order"
        );
        assert!(
            output.stderr.ends_with("err-19999\n"),
            "stderr ends in order"
        );
    }

    #[tokio::test]
    async fn heavy_output_past_cap_is_drained_and_truncated_exactly() {
        let executor = ShellExecutor::new(SecretRedactor::empty());
        let workspace = workspace();
        let ctx = context(workspace.path());
        let command = r#"seq 1 250000 | tee /dev/stderr"#;
        let output = run(&executor, &ctx, command).await;
        assert_eq!(output.exit_code, Some(0));
        assert!(
            !output.timed_out,
            "large output completes without pipe deadlock"
        );
        let mut original = String::new();
        for value in 1..=250_000u64 {
            original.push_str(&format!("{value}\n"));
        }
        assert!(output.stdout.len() <= SHELL_OUTPUT_CAP_BYTES);
        let (omitted_lines, omitted_bytes, head, tail) = parse_marker(&output.stdout);
        assert!(head.ends_with('\n'), "head ends on a line boundary");
        assert!(original.starts_with(&head), "head is the exact prefix");
        assert!(original.ends_with(&tail), "tail is the exact suffix");
        let expected_bytes = original.len() - head.len() - tail.len();
        let expected_lines = 250_000 - head.lines().count() - tail.lines().count();
        assert_eq!(omitted_bytes, expected_bytes, "exact omitted bytes");
        assert_eq!(omitted_lines, expected_lines, "exact omitted lines");
        assert!(tail.len() > head.len(), "2/3 tail is larger than 1/3 head");
        assert!(output.stderr.len() <= SHELL_OUTPUT_CAP_BYTES);
        assert!(
            output.stderr.contains("[truncated: "),
            "stderr is bounded too"
        );
    }

    #[tokio::test]
    async fn cr_progress_frames_and_ansi_sequences_are_cleaned() {
        let executor = ShellExecutor::new(SecretRedactor::empty());
        let workspace = workspace();
        let ctx = context(workspace.path());
        let progress = run(&executor, &ctx, r#"printf "10%%\r20%%\r100%%\n""#).await;
        assert_eq!(progress.stdout, "100%\n");
        let colored = run(&executor, &ctx, r#"printf "\033[31mred\033[0m plain\n""#).await;
        assert_eq!(colored.stdout, "red plain\n");
        let osc = run(&executor, &ctx, r#"printf "\033]0;window title\007body\n""#).await;
        assert_eq!(osc.stdout, "body\n");
        let crlf = run(&executor, &ctx, r#"printf "a\r\nb\r\n""#).await;
        assert_eq!(crlf.stdout, "a\nb\n");
        let mixed = run(&executor, &ctx, r#"printf "a\033[1mb\033[0m\rx\n""#).await;
        assert_eq!(mixed.stdout, "x\n");
    }

    #[test]
    fn cleaner_handles_chunk_splits_escape_sequences_and_carriage_returns() {
        let esc = char::from(0x1b);
        let bel = char::from(0x07);
        let input =
            format!("{esc}[31mhi{esc}[0m\r12%\r99%\n{esc}]0;t{bel}z\n{esc}P1;2qdata{esc}\\after\n");
        let mut sink = OutputSink::new(64 * 1024);
        for byte in input.as_bytes() {
            sink.push_bytes(&[*byte]);
        }
        let output = sink.finish();
        assert_eq!(output, "99%\nz\nafter\n");
    }

    #[test]
    fn lossy_utf8_decoder_handles_split_sequences_and_invalid_bytes() {
        let mut sink = OutputSink::new(1024);
        let bytes = "th\u{e9} \u{4e2d}\u{6587} \u{1f600}".as_bytes();
        for byte in bytes {
            sink.push_bytes(&[*byte]);
        }
        let output = sink.finish();
        assert_eq!(output, "th\u{e9} \u{4e2d}\u{6587} \u{1f600}");

        let mut invalid = OutputSink::new(1024);
        invalid.push_bytes(&[0xff, 0xfe, b'o', b'k', b'\n']);
        let lossy = invalid.finish();
        assert_eq!(lossy, "\u{fffd}\u{fffd}ok\n");
    }

    #[tokio::test]
    async fn lossy_decode_applies_to_shell_output() {
        let executor = ShellExecutor::new(SecretRedactor::empty());
        let workspace = workspace();
        let ctx = context(workspace.path());
        let output = run(&executor, &ctx, r#"printf "\377\376ok\n""#).await;
        assert_eq!(output.stdout, "\u{fffd}\u{fffd}ok\n");
    }

    #[test]
    fn truncation_is_line_bounded_one_third_head_two_thirds_tail() {
        let mut original = String::new();
        for index in 0..400u64 {
            original.push_str(&format!("line {index} with payload\n"));
        }
        let cap = 1024usize;
        let mut sink = OutputSink::new(cap);
        sink.push_bytes(original.as_bytes());
        let output = sink.finish();
        assert!(output.len() <= cap, "output fits the cap");
        let (omitted_lines, omitted_bytes, head, tail) = parse_marker(&output);
        assert!(head.ends_with('\n'), "head is line-bounded");
        assert!(original.starts_with(&head), "head is a prefix");
        assert!(original.ends_with(&tail), "tail is a suffix");
        assert_eq!(omitted_bytes, original.len() - head.len() - tail.len());
        assert_eq!(
            omitted_lines,
            400 - head.lines().count() - tail.lines().count()
        );
        assert!(
            tail.len() > head.len(),
            "tail budget is twice the head budget"
        );
        let marker = output.find("[truncated: ").unwrap();
        assert!(
            output[..marker].ends_with('\n'),
            "marker follows a complete line"
        );
        assert!(
            output[marker..].contains("]\n"),
            "marker ends with a newline before the tail"
        );
    }

    #[test]
    fn truncation_handles_giant_single_line_utf8() {
        let original = "\u{e9}".repeat(4_000);
        let cap = 512usize;
        let mut sink = OutputSink::new(cap);
        sink.push_bytes(original.as_bytes());
        let output = sink.finish();
        assert!(output.len() <= cap, "giant line output fits the cap");
        assert!(
            output.contains("[truncated: "),
            "giant line carries a marker"
        );
        assert!(
            output.chars().all(|ch| ch == '\u{e9}' || ch.is_ascii()),
            "no replacement characters or broken UTF-8 appear"
        );
    }

    #[tokio::test]
    async fn timeout_returns_partial_output_and_kills_grandchildren() {
        let workspace = workspace();
        let executor = ShellExecutor::new(SecretRedactor::empty());
        let ctx = context(workspace.path());
        let command =
            r#"printf "before\n"; sleep 60 & echo $! > grandchild.pid; sleep 60; printf "after\n""#;
        let started = Instant::now();
        let output = executor
            .execute(
                &ctx,
                ShellExecArgs {
                    command: command.to_owned(),
                    cwd: None,
                    timeout_ms: Some(300),
                },
                &CancelToken::new(),
            )
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "timeout returns promptly"
        );
        assert!(output.timed_out, "timed_out is set");
        assert_eq!(output.exit_code, None);
        assert_eq!(output.stdout, "before\n");
        let pid_text = std::fs::read_to_string(workspace.path().join("grandchild.pid")).unwrap();
        let pid: u32 = pid_text.trim().parse().unwrap();
        assert_process_gone(pid).await;
    }

    #[tokio::test]
    async fn stop_cancellation_kills_child_and_grandchild_process_tree() {
        let workspace = workspace();
        let executor = ShellExecutor::new(SecretRedactor::empty());
        let ctx = context(workspace.path());
        let command = r#"sleep 60 & echo $! > grandchild.pid; sleep 60"#;
        let cancel = CancelToken::new();
        let cancel_task = cancel.clone();
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel_task.cancel();
        });
        let started = Instant::now();
        let result = executor
            .execute(
                &ctx,
                ShellExecArgs {
                    command: command.to_owned(),
                    cwd: None,
                    timeout_ms: Some(20_000),
                },
                &cancel,
            )
            .await;
        canceller.await.unwrap();
        assert!(matches!(result, Err(ToolError::Cancelled)));
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "Stop settles promptly"
        );
        let pid_text = std::fs::read_to_string(workspace.path().join("grandchild.pid")).unwrap();
        let pid: u32 = pid_text.trim().parse().unwrap();
        assert_process_gone(pid).await;
    }

    async fn assert_process_gone(pid: u32) {
        let proc_path = format!("/proc/{pid}");
        for _ in 0..100 {
            if !Path::new(&proc_path).exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !Path::new(&proc_path).exists(),
            "process {pid} must not survive process-group termination"
        );
    }

    #[tokio::test]
    async fn cwd_defaults_to_workspace_and_resolves_relative_subdirectories() {
        let workspace = workspace();
        std::fs::create_dir_all(workspace.path().join("sub")).unwrap();
        let canonical_root = std::fs::canonicalize(workspace.path()).unwrap();
        let executor = ShellExecutor::new(SecretRedactor::empty());
        let ctx = context(workspace.path());
        let default_cwd = run(&executor, &ctx, "pwd").await;
        assert_eq!(
            default_cwd.stdout.trim_end(),
            canonical_root.to_string_lossy(),
            "default cwd is the workspace root"
        );
        let relative = executor
            .execute(
                &ctx,
                ShellExecArgs {
                    command: "pwd".to_owned(),
                    cwd: Some("sub".to_owned()),
                    timeout_ms: Some(5_000),
                },
                &CancelToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            relative.stdout.trim_end(),
            canonical_root.join("sub").to_string_lossy(),
            "relative cwd resolves inside the workspace"
        );
        let missing = executor
            .execute(
                &ctx,
                ShellExecArgs {
                    command: "pwd".to_owned(),
                    cwd: Some("missing".to_owned()),
                    timeout_ms: Some(5_000),
                },
                &CancelToken::new(),
            )
            .await;
        assert!(matches!(missing, Err(ToolError::Io { .. })));
        let nul = executor
            .execute(
                &ctx,
                ShellExecArgs {
                    command: "pwd".to_owned(),
                    cwd: Some("bad\0path".to_owned()),
                    timeout_ms: Some(5_000),
                },
                &CancelToken::new(),
            )
            .await;
        assert!(matches!(nul, Err(ToolError::Validation { .. })));
    }

    #[tokio::test]
    async fn output_is_redacted_after_capture() {
        let redactor = SecretRedactor::new(["canary-secret-123"]).unwrap();
        let executor = ShellExecutor::new(redactor);
        let workspace = workspace();
        let ctx = context(workspace.path());
        let output = run(
            &executor,
            &ctx,
            r#"printf "canary-secret-123\n"; printf "err canary-secret-123\n" >&2"#,
        )
        .await;
        assert_eq!(output.stdout, "[REDACTED]\n");
        assert_eq!(output.stderr, "err [REDACTED]\n");
        assert!(!output.stdout.contains("canary-secret-123"));
        assert!(!output.stderr.contains("canary-secret-123"));
    }

    #[tokio::test]
    async fn exit_codes_and_signals_are_reported() {
        let executor = ShellExecutor::new(SecretRedactor::empty());
        let workspace = workspace();
        let ctx = context(workspace.path());
        let success = run(&executor, &ctx, "exit 0").await;
        assert_eq!(success.exit_code, Some(0));
        assert!(!success.timed_out, "exit 0 is not a timeout");
        let failure = run(&executor, &ctx, "exit 7").await;
        assert_eq!(failure.exit_code, Some(7));
        let signaled = run(&executor, &ctx, "kill -TERM $$").await;
        assert_eq!(signaled.exit_code, None);
        assert!(!signaled.timed_out, "signal exit is not a timeout");
    }

    #[tokio::test]
    async fn cancel_before_start_never_spawns_a_command() {
        let workspace = workspace();
        let executor = ShellExecutor::new(SecretRedactor::empty());
        let ctx = context(workspace.path());
        let cancel = CancelToken::new();
        cancel.cancel();
        let result = executor
            .execute(
                &ctx,
                ShellExecArgs {
                    command: "touch marker".to_owned(),
                    cwd: None,
                    timeout_ms: Some(5_000),
                },
                &cancel,
            )
            .await;
        assert!(matches!(result, Err(ToolError::Cancelled)));
        assert!(!workspace.path().join("marker").exists(), "no command ran");
    }

    #[test]
    fn environment_lookup_ignores_arbitrary_variables() {
        let env = ShellEnvironment::from_lookup(|name| match name {
            "PATH" => Some(OsString::from("/bin")),
            "AWS_SECRET_ACCESS_KEY" | "GITHUB_TOKEN" => Some(OsString::from("canary")),
            _ => None,
        });
        let names: Vec<&'static str> = env.variables().into_iter().map(|(name, _)| name).collect();
        assert_eq!(
            names,
            vec![
                "PATH",
                "HOME",
                "USER",
                "LANG",
                "TMPDIR",
                "SHELL",
                "TERM",
                "NO_COLOR",
                "PAGER",
                "GIT_PAGER",
                "GIT_EDITOR",
                "GIT_TERMINAL_PROMPT",
            ]
        );
        assert!(
            env.variables().iter().all(|(_, value)| value != "canary"),
            "arbitrary host variables are never exported"
        );
    }
}
