//! Unit tests for `shell`.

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

#[cfg(unix)]
fn host_nice() -> i32 {
    rustix::process::getpriority_process(None).unwrap_or(0)
}

fn parse_nice(output: &str) -> Vec<i32> {
    output
        .lines()
        .map(|line| {
            line.trim()
                .parse::<i32>()
                .unwrap_or_else(|_error| panic!("expected a nice value, got `{line}`"))
        })
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn low_priority_raises_child_niceness_and_children_inherit_it() {
    let executor = ShellExecutor::new(SecretRedactor::empty());
    assert_eq!(
        executor.priority(),
        ShellPriority::Low,
        "low priority is the default"
    );
    let workspace = workspace();
    let ctx = context(workspace.path());
    let host = host_nice();
    let expected = host.max(LOW_PRIORITY_NICE);
    // The shell sleeps first so the host's post-spawn `setpriority_pgrp` lands before the shell
    // and its grandchild report their own nice values.
    let output = run(
        &executor,
        &ctx,
        r#"sleep 0.2; ps -o ni= -p $$; /bin/sh -c 'ps -o ni= -p $$'"#,
    )
    .await;
    assert_eq!(output.exit_code, Some(0), "stderr: {}", output.stderr);
    let values = parse_nice(&output.stdout);
    assert_eq!(
        values.len(),
        2,
        "the shell and its grandchild both report a nice value: {:?}",
        output.stdout
    );
    for value in &values {
        assert!(
            *value >= expected,
            "nice {value} must be at least {expected} (host nice {host})"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn normal_priority_preserves_host_niceness_without_ionice_wrapping() {
    let executor = ShellExecutor::new(SecretRedactor::empty()).with_priority(ShellPriority::Normal);
    assert_eq!(executor.priority(), ShellPriority::Normal);
    assert!(
        executor.ionice_wrapper().is_none(),
        "normal priority never wraps the shell in ionice"
    );
    let workspace = workspace();
    let ctx = context(workspace.path());
    let output = run(&executor, &ctx, r#"sleep 0.2; ps -o ni= -p $$"#).await;
    assert_eq!(output.exit_code, Some(0), "stderr: {}", output.stderr);
    assert_eq!(
        parse_nice(&output.stdout),
        vec![host_nice()],
        "normal priority leaves the child at the host's nice value"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn low_priority_sets_linux_io_priority_and_missing_ionice_still_runs() {
    let workspace = workspace();
    let ctx = context(workspace.path());
    let low = ShellExecutor::new(SecretRedactor::empty());
    let normal = ShellExecutor::new(SecretRedactor::empty()).with_priority(ShellPriority::Normal);
    let without_ionice = ShellExecutor::new(SecretRedactor::empty()).with_ionice(None);
    assert!(
        without_ionice.ionice_wrapper().is_none(),
        "an explicitly disabled ionice helper is never used"
    );

    // Probe whether this environment permits `ioprio_set` at all; containers and sandboxes
    // frequently deny it with EPERM.
    let probe = run(
        &normal,
        &ctx,
        r#"ionice -c 2 -n 7 -t /bin/bash --noprofile --norc -c 'ionice -p $$'"#,
    )
    .await;
    let io_priority_supported =
        probe.exit_code == Some(0) && probe.stdout.contains("best-effort: prio 7");

    if low.ionice_wrapper().is_none() {
        let output = run(&low, &ctx, "printf ok").await;
        assert_eq!(output.exit_code, Some(0), "stderr: {}", output.stderr);
        assert_eq!(
            output.stdout, "ok",
            "a host without ionice still runs commands"
        );
    } else {
        let output = run(&low, &ctx, r#"sleep 0.2; ionice -p $$"#).await;
        assert_eq!(output.exit_code, Some(0), "stderr: {}", output.stderr);
        if io_priority_supported {
            assert!(
                output.stdout.contains("best-effort: prio 7"),
                "expected best-effort I/O priority 7, got `{}`",
                output.stdout.trim()
            );
        }
    }

    let fallback = run(&without_ionice, &ctx, r#"sleep 0.2; printf ok"#).await;
    assert_eq!(fallback.exit_code, Some(0), "stderr: {}", fallback.stderr);
    assert_eq!(
        fallback.stdout, "ok",
        "a missing ionice path falls back to /bin/bash"
    );
}

#[tokio::test]
async fn low_priority_still_terminates_the_whole_process_group_on_timeout_and_stop() {
    let workspace = workspace();
    let executor = ShellExecutor::new(SecretRedactor::empty()).with_priority(ShellPriority::Low);
    let ctx = context(workspace.path());

    let command = r#"sleep 60 & echo $! > grandchild.pid; sleep 60"#;
    let started = Instant::now();
    let timed_out = executor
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
        "low-priority timeout returns promptly"
    );
    assert!(timed_out.timed_out, "timed_out is set");
    assert_eq!(timed_out.exit_code, None);
    let pid: u32 = std::fs::read_to_string(workspace.path().join("grandchild.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_process_gone(pid).await;

    let cancel = CancelToken::new();
    let cancel_task = cancel.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel_task.cancel();
    });
    let started = Instant::now();
    let stopped = executor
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
    assert!(matches!(stopped, Err(ToolError::Cancelled)));
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "low-priority Stop settles promptly"
    );
    let pid: u32 = std::fs::read_to_string(workspace.path().join("grandchild.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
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

#[test]
fn environment_exports_rustc_wrapper_only_when_configured_and_keeps_secrets_out() {
    let base = ShellEnvironment::from_lookup(|name| match name {
        "PATH" => Some(OsString::from("/bin")),
        "AWS_SECRET_ACCESS_KEY" => Some(OsString::from("canary")),
        _ => None,
    });
    assert!(
        base.variables()
            .iter()
            .all(|(name, _)| *name != "RUSTC_WRAPPER")
    );
    let wrapped = base.with_rustc_wrapper(Some(PathBuf::from("/usr/bin/sccache")));
    let vars = wrapped.variables();
    assert!(
        vars.iter()
            .any(|(name, value)| *name == "RUSTC_WRAPPER" && value == "/usr/bin/sccache")
    );
    assert!(vars.iter().all(|(_, value)| value != "canary"));
}
