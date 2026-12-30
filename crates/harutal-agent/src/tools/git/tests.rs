//! Deterministic offline tests for the ADR 0054 read-only `git.*` engine.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use harutal_config::schema::ShellPriority;
use harutal_core::error::ToolError;
use harutal_core::events::SessionEvent;
use harutal_core::ids::{CallId, Seq, SessionId};
use harutal_core::policy::{ApprovalDecision, ApprovalPrompt, PermissionMode};
use harutal_core::subagent::GitCommitOid;
use harutal_core::tools::{
    GIT_DEFAULT_MAX_BYTES, GIT_STATUS_DEFAULT_LIMIT, GitDiffArgs, GitLogArgs, GitShowArgs,
    GitStatusArgs,
};
use harutal_core::tools::{HostToolCall, HostToolOutput};
use harutal_core::traits::{BindingHost, CancelToken};
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use tempfile::TempDir;

use super::parse::{
    bounded_lossy_patch, combine_diff_files, parse_commit_meta, parse_log, parse_status,
};
use super::{GIT_EXECUTOR_DEFAULT_TIMEOUT, GitExecutor, validate_call_args};
use crate::policy::PolicyEngine;
use crate::redactor::SecretRedactor;
use crate::tools::context_read::ContextBudget;
use crate::tools::fs::FsExecutor;
use crate::tools::pipeline::{
    ApprovalChannel, ApprovalOutcome, EventSink, FsToolHandler, StepContext, ToolPipeline,
    ToolPipelineConfig,
};

fn run_git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn git setup command");
    assert!(
        output.status.success(),
        "git setup command {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_repo() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    run_git(dir.path(), &["init", "-b", "main"]);
    dir
}

fn write_file(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn commit_all(root: &Path, subject: &str) -> String {
    commit_all_message(root, subject, "", None)
}

fn commit_all_message(root: &Path, subject: &str, body: &str, author: Option<&str>) -> String {
    run_git(root, &["add", "-A"]);
    let mut args = vec!["commit", "--allow-empty", "--no-gpg-sign", "-m", subject];
    if !body.is_empty() {
        args.push("-m");
        args.push(body);
    }
    if let Some(author) = author {
        args.push("--author");
        args.push(author);
    }
    run_git(root, &args);
    run_git(root, &["rev-parse", "HEAD"])
}

fn oid(hex: &str) -> GitCommitOid {
    GitCommitOid::from_hex(hex).unwrap()
}

fn policy_for(root: &Path) -> PolicyEngine {
    PolicyEngine::with_protected_paths(root, Vec::<PathBuf>::new()).unwrap()
}

fn executor_for(root: &Path) -> GitExecutor {
    GitExecutor::new(policy_for(root), SecretRedactor::empty())
}

async fn call_status(
    ex: &GitExecutor,
    args: GitStatusArgs,
) -> harutal_core::tools::GitStatusOutput {
    match ex
        .execute(HostToolCall::GitStatus(args), &CancelToken::new())
        .await
        .unwrap()
    {
        HostToolOutput::GitStatus(out) => out,
        other => panic!("expected GitStatus output, got {other:?}"),
    }
}

async fn call_diff(ex: &GitExecutor, args: GitDiffArgs) -> harutal_core::tools::GitDiffOutput {
    match ex
        .execute(HostToolCall::GitDiff(args), &CancelToken::new())
        .await
        .unwrap()
    {
        HostToolOutput::GitDiff(out) => out,
        other => panic!("expected GitDiff output, got {other:?}"),
    }
}

async fn call_log(ex: &GitExecutor, args: GitLogArgs) -> harutal_core::tools::GitLogOutput {
    match ex
        .execute(HostToolCall::GitLog(args), &CancelToken::new())
        .await
        .unwrap()
    {
        HostToolOutput::GitLog(out) => out,
        other => panic!("expected GitLog output, got {other:?}"),
    }
}

async fn call_show(ex: &GitExecutor, args: GitShowArgs) -> harutal_core::tools::GitShowOutput {
    match ex
        .execute(HostToolCall::GitShow(args), &CancelToken::new())
        .await
        .unwrap()
    {
        HostToolOutput::GitShow(out) => out,
        other => panic!("expected GitShow output, got {other:?}"),
    }
}

async fn call_err(ex: &GitExecutor, call: HostToolCall) -> ToolError {
    ex.execute(call, &CancelToken::new())
        .await
        .expect_err("expected git tool call to fail")
}

fn assert_validation(err: &ToolError) {
    assert!(
        matches!(err, ToolError::Validation { .. }),
        "expected Validation error, got {err:?}"
    );
}

fn assert_confinement_error(err: &ToolError) {
    assert!(
        matches!(
            err,
            ToolError::PathEscape { .. } | ToolError::Validation { .. }
        ),
        "expected confinement error, got {err:?}"
    );
}

fn make_worktree(repo: &Path, parent: &TempDir, branch: &str) -> PathBuf {
    let wt_path = parent.path().join("checkout");
    let wt_str = wt_path.to_str().unwrap().to_owned();
    run_git(repo, &["worktree", "add", &wt_str, "-b", branch]);
    wt_path
}

fn remove_worktree(repo: &Path, wt_path: &Path) {
    run_git(
        repo,
        &["worktree", "remove", "--force", &wt_path.to_string_lossy()],
    );
}

// ---------- Pure parser unit tests ----------

#[test]
fn parser_status_parses_headers_renames_unmerged_spaces_and_limits() {
    let h1 = "1111111111111111111111111111111111111111";
    let h2 = "2222222222222222222222222222222222222222";
    let oid_hex = "abcdef0123456789abcdef0123456789abcdef01";
    let raw = format!(
        "# branch.oid {oid_hex}\0# branch.head main\0# branch.ab +2 -3\0\
         2 RM N... 100644 100644 100644 {h1} {h2} R100 c d.txt\0a b.txt\0\
         1 M. N... 100644 100644 100644 {h1} {h2} staged file.txt\0\
         1 .M N... 100644 100644 100644 {h1} {h2} unstaged\nname.txt\0\
         u UU N... 100644 100644 100644 100644 {h1} {h2} {h2} conflict file.txt\0\
         ? untracked space.txt\0! ignored.txt\0"
    );
    let out = parse_status(raw.as_bytes(), 100, &SecretRedactor::empty()).unwrap();
    assert_eq!(out.branch.as_deref(), Some("main"));
    assert_eq!(out.head_oid, Some(oid(oid_hex)));
    assert!(!out.detached);
    assert_eq!(out.ahead, Some(2));
    assert_eq!(out.behind, Some(3));
    assert!(!out.truncated);
    assert_eq!(out.untracked, vec!["untracked space.txt".to_owned()]);
    assert!(
        !out.staged.iter().any(|e| e.path == "a b.txt")
            && !out.unstaged.iter().any(|e| e.path == "a b.txt"),
        "origPath token after rename must be consumed and skipped: {out:?}"
    );
    assert!(
        out.staged
            .iter()
            .any(|e| e.path == "c d.txt" && e.status == "R")
    );
    assert!(
        out.unstaged
            .iter()
            .any(|e| e.path == "c d.txt" && e.status == "M")
    );
    assert!(
        out.staged
            .iter()
            .any(|e| e.path == "staged file.txt" && e.status == "M")
    );
    assert!(
        out.unstaged
            .iter()
            .any(|e| e.path == "unstaged\nname.txt" && e.status == "M")
    );
    assert!(
        out.staged
            .iter()
            .any(|e| e.path == "conflict file.txt" && e.status == "U")
    );
    assert!(
        out.unstaged
            .iter()
            .any(|e| e.path == "conflict file.txt" && e.status == "U")
    );

    // Unborn and detached headers.
    let unborn = parse_status(
        b"# branch.oid (initial)\0# branch.head main\0",
        10,
        &SecretRedactor::empty(),
    )
    .unwrap();
    assert_eq!(unborn.head_oid, None);
    assert_eq!(unborn.branch.as_deref(), Some("main"));
    let detached = parse_status(
        format!("# branch.oid {oid_hex}\0# branch.head (detached)\0").as_bytes(),
        10,
        &SecretRedactor::empty(),
    )
    .unwrap();
    assert!(detached.detached);
    assert_eq!(detached.branch, None);
    assert_eq!(detached.head_oid, Some(oid(oid_hex)));
    assert_eq!(detached.ahead, None);
    assert_eq!(detached.behind, None);

    // Independent bucket limits.
    let capped = parse_status(raw.as_bytes(), 1, &SecretRedactor::empty()).unwrap();
    assert_eq!(capped.untracked.len(), 1);
    assert!(capped.staged.len() <= 1);
    assert!(capped.truncated);
}

#[test]
fn parser_status_malformed_oid_is_io_error() {
    let err = parse_status(
        b"# branch.oid not-a-hex-oid\0# branch.head main\0",
        10,
        &SecretRedactor::empty(),
    )
    .unwrap_err();
    assert!(matches!(err, ToolError::Io { .. }));
}

#[test]
fn parser_diff_files_combines_rename_binary_and_missing_numstat() {
    let name_status = b"R100\0old name.txt\0new name.txt\0M\0bin.dat\0M\0missing-stat.txt\0";
    let numstat = b"4\t2\t\x00old name.txt\x00new name.txt\x00-\t-\tbin.dat\x00";
    let files = combine_diff_files(name_status, numstat, &SecretRedactor::empty());
    assert_eq!(files.len(), 3);
    assert_eq!(files[0].path, "new name.txt");
    assert_eq!(files[0].status, "R");
    assert_eq!(files[0].insertions, 4);
    assert_eq!(files[0].deletions, 2);
    assert_eq!(files[1].path, "bin.dat");
    assert_eq!(files[1].status, "M");
    assert_eq!(files[1].insertions, 0);
    assert_eq!(files[1].deletions, 0);
    assert_eq!(files[2].path, "missing-stat.txt");
    assert_eq!(files[2].insertions, 0);
    assert_eq!(files[2].deletions, 0);
}

#[test]
fn parser_log_and_meta_fields_and_errors() {
    let raw = b"\x1e1111111111111111111111111111111111111111\x001111111\x00A <a@b>\x002024-01-02T03:04:05+00:00\x00subj one\x00\n\n3\t1\tfoo.rs\n-\t-\timg.png\n\
                \x1e2222222222222222222222222222222222222222\x002222222\x00B <b@c>\x002024-01-03T03:04:05+02:00\x00subj two\x00\n";
    let log = parse_log(raw, 1, true, &SecretRedactor::empty()).unwrap();
    assert!(log.truncated);
    assert_eq!(log.commits.len(), 1);
    assert_eq!(log.commits[0].subject, "subj one");
    assert_eq!(log.commits[0].files_changed, Some(2));
    assert_eq!(log.commits[0].insertions, Some(3));
    assert_eq!(log.commits[0].deletions, Some(1));
    assert_eq!(
        log.commits[0].timestamp.to_string(),
        "2024-01-02T03:04:05.000Z"
    );

    let log_no_stat = parse_log(raw, 20, false, &SecretRedactor::empty()).unwrap();
    assert!(!log_no_stat.truncated);
    assert_eq!(log_no_stat.commits.len(), 2);
    assert_eq!(log_no_stat.commits[1].files_changed, None);

    let meta = b"1111111111111111111111111111111111111111\0short\0Name <n@e>\x002024-05-06T07:08:09Z\0subject\0line1\nline2\n\0\n";
    let meta = parse_commit_meta(meta, &SecretRedactor::empty()).unwrap();
    assert_eq!(meta.body, "line1\nline2\n");
    assert_eq!(meta.subject, "subject");

    let bad_meta = b"bad-oid\0short\0author\0bad-ts\0subj\0body\0\n";
    assert!(matches!(
        parse_commit_meta(bad_meta, &SecretRedactor::empty()),
        Err(ToolError::Io { .. })
    ));
    let bad_ts = b"1111111111111111111111111111111111111111\0short\0author\0bad-ts\0subj\0body\0\n";
    assert!(matches!(
        parse_commit_meta(bad_ts, &SecretRedactor::empty()),
        Err(ToolError::Io { .. })
    ));
}

#[test]
fn parser_patch_truncation_respects_utf8_and_max_bytes() {
    let text = "é🦀abcé🦀abcé🦀abc".as_bytes();
    for max_bytes in 1..=text.len() {
        let (patch, truncated) = bounded_lossy_patch(text, max_bytes);
        assert!(
            patch.len() <= max_bytes,
            "len {} > {max_bytes}",
            patch.len()
        );
        assert_eq!(truncated, max_bytes < text.len(), "max_bytes={max_bytes}");
        assert!(
            !patch.contains('\u{FFFD}'),
            "valid UTF-8 split produced U+FFFD at max_bytes={max_bytes}: {patch:?}"
        );
    }
    let invalid = b"ab\xff\xfe\xe2\x82acdef";
    let (patch, truncated) = bounded_lossy_patch(invalid, 6);
    assert!(patch.len() <= 6);
    assert!(truncated);

    // M2: 7 ASCII + 4-byte emoji (11 bytes) cut at max_bytes = 10 trims the split emoji cleanly.
    let emoji = "aaaaaaa😀".as_bytes();
    let (patch, truncated) = bounded_lossy_patch(emoji, 10);
    assert_eq!(patch, "aaaaaaa");
    assert!(truncated);
    assert!(!patch.contains('\u{FFFD}'));

    // M2: 10 Latin-1 bytes (raw len <= max_bytes) expand to 30 bytes and report truncated=true.
    let latin1 = vec![0xE9_u8; 10];
    let (patch, truncated) = bounded_lossy_patch(&latin1, 10);
    assert!(patch.len() <= 10);
    assert!(truncated);
}

#[test]
fn parser_patch_truncation_dense_invalid_utf8_is_single_pass_bounded() {
    // Dense 3-byte UTF-8 replacement expansion would make byte-by-byte re-decoding O(n^2).
    let dense_invalid = vec![0xE9_u8; 1_048_576];
    for max_bytes in [1_usize, 2, 3, 4, 65_535, 65_536, 262_144, 1_048_576] {
        let (patch, truncated) = bounded_lossy_patch(&dense_invalid, max_bytes);
        assert!(
            patch.len() <= max_bytes,
            "len {} > {max_bytes}",
            patch.len()
        );
        assert!(truncated);
        if max_bytes >= 3 {
            assert!(!patch.is_empty());
        }
    }

    let mixed: Vec<u8> = std::iter::repeat_n(0xFF_u8, 200_000)
        .chain(
            "tail with valid UTF-8 \u{1f980}\u{00e9}"
                .as_bytes()
                .iter()
                .copied(),
        )
        .collect();
    for max_bytes in [10_000, 59_999, 60_000, 60_001, 200_100] {
        let (patch, truncated) = bounded_lossy_patch(&mixed, max_bytes);
        assert!(patch.len() <= max_bytes);
        assert!(truncated);
    }
}

// ---------- Integration: status & worktrees ----------

#[tokio::test]
async fn status_buckets_untracked_flag_limits_spaces_and_unborn() {
    assert_eq!(GIT_EXECUTOR_DEFAULT_TIMEOUT, Duration::from_secs(30));
    assert_eq!(GIT_STATUS_DEFAULT_LIMIT, 200);
    let repo = init_repo();
    let ex = executor_for(repo.path());

    // Unborn branch before first commit.
    let unborn = call_status(&ex, GitStatusArgs::default()).await;
    assert_eq!(unborn.head_oid, None);
    assert_eq!(unborn.branch.as_deref(), Some("main"));
    assert!(!unborn.detached);
    let unborn_log = call_log(&ex, GitLogArgs::default()).await;
    assert!(unborn_log.commits.is_empty());
    assert!(!unborn_log.truncated);

    write_file(repo.path(), "a b.txt", "one\n");
    write_file(repo.path(), "tracked.txt", "t1\n");
    commit_all(repo.path(), "initial");
    let expected_oid = run_git(repo.path(), &["rev-parse", "HEAD"]);
    let clean = call_status(&ex, GitStatusArgs::default()).await;
    assert_eq!(clean.branch.as_deref(), Some("main"));
    assert_eq!(clean.head_oid, Some(oid(&expected_oid)));
    assert!(!clean.detached);
    assert_eq!(clean.ahead, None);
    assert_eq!(clean.behind, None);
    assert!(clean.staged.is_empty() && clean.unstaged.is_empty() && clean.untracked.is_empty());
    assert!(!clean.truncated);

    write_file(repo.path(), "a b.txt", "one\ntwo\n");
    let dirty = call_status(&ex, GitStatusArgs::default()).await;
    assert!(dirty.staged.is_empty());
    assert!(
        dirty
            .unstaged
            .iter()
            .any(|e| e.path == "a b.txt" && e.status == "M")
    );

    run_git(repo.path(), &["add", "a b.txt"]);
    write_file(repo.path(), "a b.txt", "one\ntwo\nthree\n");
    write_file(repo.path(), "staged space.txt", "s\n");
    run_git(repo.path(), &["add", "staged space.txt"]);
    write_file(repo.path(), "untracked space.txt", "u\n");
    write_file(repo.path(), "untracked2.txt", "u2\n");

    let both = call_status(&ex, GitStatusArgs::default()).await;
    assert!(both.staged.iter().any(|e| e.path == "a b.txt"));
    assert!(both.unstaged.iter().any(|e| e.path == "a b.txt"));
    assert!(
        both.staged
            .iter()
            .any(|e| e.path == "staged space.txt" && e.status == "A")
    );
    assert!(both.untracked.iter().any(|p| p == "untracked space.txt"));

    let no_untracked = call_status(
        &ex,
        GitStatusArgs {
            include_untracked: Some(false),
            limit: None,
        },
    )
    .await;
    assert!(no_untracked.untracked.is_empty());
    assert!(!no_untracked.staged.is_empty());
    assert!(!no_untracked.truncated);

    let limited = call_status(
        &ex,
        GitStatusArgs {
            include_untracked: Some(true),
            limit: Some(1),
        },
    )
    .await;
    assert_eq!(limited.untracked.len(), 1);
    assert!(limited.staged.len() <= 1);
    assert!(limited.unstaged.len() <= 1);
    assert!(limited.truncated);
}

#[tokio::test]
async fn status_detached_and_ahead_behind_upstream() {
    let repo = init_repo();
    write_file(repo.path(), "base.txt", "base\n");
    let c1 = commit_all(repo.path(), "c1");
    let ex = executor_for(repo.path());

    run_git(repo.path(), &["checkout", "-q", "--detach", "HEAD"]);
    let detached = call_status(&ex, GitStatusArgs::default()).await;
    assert!(detached.detached);
    assert_eq!(detached.branch, None);
    assert_eq!(detached.head_oid, Some(oid(&c1)));

    run_git(repo.path(), &["checkout", "-q", "main"]);
    run_git(repo.path(), &["checkout", "-q", "-b", "feature"]);
    write_file(repo.path(), "feat.txt", "feat\n");
    commit_all(repo.path(), "feat commit");
    run_git(repo.path(), &["checkout", "-q", "main"]);
    write_file(repo.path(), "main2.txt", "main2\n");
    commit_all(repo.path(), "main second commit");
    run_git(repo.path(), &["checkout", "-q", "feature"]);
    run_git(
        repo.path(),
        &["branch", "--set-upstream-to=main", "feature"],
    );

    let tracking = call_status(&ex, GitStatusArgs::default()).await;
    assert_eq!(tracking.branch.as_deref(), Some("feature"));
    assert_eq!(tracking.ahead, Some(1));
    assert_eq!(tracking.behind, Some(1));
}

#[tokio::test]
async fn linked_worktree_state_is_independent_for_all_four_tools() {
    let repo = init_repo();
    write_file(repo.path(), "shared.txt", "v1\n");
    let c1 = commit_all(repo.path(), "base commit");
    let wt_parent = tempfile::tempdir().unwrap();
    let wt_path = make_worktree(repo.path(), &wt_parent, "wt-branch");
    let wt_ex = executor_for(&wt_path);
    let main_ex = executor_for(repo.path());

    let st = call_status(&wt_ex, GitStatusArgs::default()).await;
    assert_eq!(st.branch.as_deref(), Some("wt-branch"));
    assert_eq!(st.head_oid, Some(oid(&c1)));
    assert!(st.staged.is_empty() && st.unstaged.is_empty());

    write_file(&wt_path, "wt-only.txt", "wt content\n");
    let dirty = call_status(&wt_ex, GitStatusArgs::default()).await;
    assert!(dirty.untracked.iter().any(|p| p == "wt-only.txt"));
    let untracked_diff = call_diff(&wt_ex, GitDiffArgs::default()).await;
    assert!(untracked_diff.files.is_empty());
    write_file(&wt_path, "shared.txt", "v1\nworktree edit\n");
    let tracked_diff = call_diff(&wt_ex, GitDiffArgs::default()).await;
    assert!(tracked_diff.files.iter().any(|f| f.path == "shared.txt"));
    assert!(
        tracked_diff
            .patch
            .unwrap_or_default()
            .contains("worktree edit")
    );

    write_file(&wt_path, "committed-in-wt.txt", "in worktree\n");
    let wt_c2 = commit_all(&wt_path, "worktree commit");
    let wt_log = call_log(&wt_ex, GitLogArgs::default()).await;
    assert_eq!(wt_log.commits[0].oid, oid(&wt_c2));
    assert_eq!(wt_log.commits[0].subject, "worktree commit");
    let wt_show = call_show(&wt_ex, GitShowArgs::default()).await;
    assert_eq!(wt_show.oid, oid(&wt_c2));
    assert!(
        wt_show
            .patch
            .unwrap_or_default()
            .contains("committed-in-wt.txt")
    );

    // Main checkout stays on `main` at C1 and clean.
    let main_st = call_status(&main_ex, GitStatusArgs::default()).await;
    assert_eq!(main_st.branch.as_deref(), Some("main"));
    assert_eq!(main_st.head_oid, Some(oid(&c1)));
    assert!(
        main_st.staged.is_empty() && main_st.unstaged.is_empty() && main_st.untracked.is_empty()
    );
    let main_log = call_log(&main_ex, GitLogArgs::default()).await;
    assert_eq!(main_log.commits[0].oid, oid(&c1));

    remove_worktree(repo.path(), &wt_path);
    assert!(!wt_path.exists());
}

// ---------- Integration: diff, log, show ----------

#[tokio::test]
async fn diff_modes_paths_context_stat_and_truncation() {
    let repo = init_repo();
    let lines: String = (1..=10).map(|n| format!("line{n}\n")).collect();
    write_file(repo.path(), "a.txt", &lines);
    write_file(repo.path(), "b.txt", "b1\nb2\n");
    let c1 = commit_all(repo.path(), "c1");

    run_git(repo.path(), &["checkout", "-q", "-b", "other"]);
    write_file(repo.path(), "b.txt", "b1\nb2\nbranch-b-change\n");
    let c2 = commit_all(repo.path(), "branch commit");
    run_git(repo.path(), &["checkout", "-q", "main"]);

    write_file(
        repo.path(),
        "a.txt",
        &lines.replace("line5\n", "line5-modified\n"),
    );
    write_file(repo.path(), "b.txt", "b1\nb2\nworktree-b-change\n");
    let ex = executor_for(repo.path());

    let full = call_diff(&ex, GitDiffArgs::default()).await;
    let paths: BTreeSet<&str> = full.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, BTreeSet::from(["a.txt", "b.txt"]));
    let full_patch = full.patch.clone().unwrap();
    assert!(full_patch.contains("line5-modified"));
    assert!(full_patch.contains("worktree-b-change"));
    assert!(!full_patch.contains("branch-b-change"));
    assert!(!full.truncated);
    assert_eq!(full.total_bytes, full_patch.len() as u64);

    let filtered = call_diff(
        &ex,
        GitDiffArgs {
            paths: Some(vec!["a.txt".to_owned()]),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(filtered.files.len(), 1);
    assert_eq!(filtered.files[0].path, "a.txt");
    let filtered_patch = filtered.patch.unwrap();
    assert!(filtered_patch.contains("line5-modified"));
    assert!(!filtered_patch.contains("worktree-b-change"));

    let nonexistent = call_diff(
        &ex,
        GitDiffArgs {
            paths: Some(vec!["nonexistent-file.txt".to_owned()]),
            ..Default::default()
        },
    )
    .await;
    assert!(nonexistent.files.is_empty());
    assert_eq!(nonexistent.patch.as_deref(), Some(""));

    let zero_ctx = call_diff(
        &ex,
        GitDiffArgs {
            paths: Some(vec!["a.txt".to_owned()]),
            context_lines: Some(0),
            ..Default::default()
        },
    )
    .await
    .patch
    .unwrap();
    let three_ctx = call_diff(
        &ex,
        GitDiffArgs {
            paths: Some(vec!["a.txt".to_owned()]),
            context_lines: Some(3),
            ..Default::default()
        },
    )
    .await
    .patch
    .unwrap();
    assert!(zero_ctx.len() < three_ctx.len());
    assert!(
        !zero_ctx.contains("\n line4\n"),
        "0-context hunk has no context lines: {zero_ctx}"
    );
    assert!(
        three_ctx.contains("\n line4\n"),
        "default context includes line4 as a context line"
    );

    let stat_only = call_diff(
        &ex,
        GitDiffArgs {
            stat_only: Some(true),
            ..Default::default()
        },
    )
    .await;
    assert!(stat_only.patch.is_none());
    assert!(!stat_only.truncated);
    assert_eq!(stat_only.total_bytes, 0);
    assert_eq!(stat_only.files.len(), 2);

    let max_bytes = 64_u64;
    let truncated = call_diff(
        &ex,
        GitDiffArgs {
            max_bytes: Some(max_bytes),
            ..Default::default()
        },
    )
    .await;
    assert!(truncated.truncated);
    let tp = truncated.patch.unwrap();
    assert!(tp.len() <= usize::try_from(max_bytes).unwrap());
    assert_eq!(truncated.total_bytes, full_patch.len() as u64);
    assert!(truncated.total_bytes > tp.len() as u64);

    // Staged diff selects index vs HEAD.
    run_git(repo.path(), &["add", "b.txt"]);
    let staged = call_diff(
        &ex,
        GitDiffArgs {
            staged: Some(true),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(staged.files.len(), 1);
    assert_eq!(staged.files[0].path, "b.txt");
    assert!(staged.patch.unwrap().contains("worktree-b-change"));
    let unstaged = call_diff(&ex, GitDiffArgs::default()).await;
    assert_eq!(unstaged.files.len(), 1);
    assert_eq!(unstaged.files[0].path, "a.txt");
    run_git(repo.path(), &["reset", "-q", "HEAD", "b.txt"]);

    // base alone diffs base vs working tree (includes unstaged worktree changes).
    let base_only = call_diff(
        &ex,
        GitDiffArgs {
            base: Some(c1.clone()),
            ..Default::default()
        },
    )
    .await;
    let bp = base_only.patch.unwrap();
    assert!(bp.contains("worktree-b-change") && !bp.contains("branch-b-change"));

    // base..target diffs commits only (ignores working tree).
    let range = call_diff(
        &ex,
        GitDiffArgs {
            base: Some(c1),
            target: Some(c2),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(range.files.len(), 1);
    assert_eq!(range.files[0].path, "b.txt");
    let rp = range.patch.unwrap();
    assert!(rp.contains("branch-b-change") && !rp.contains("worktree-b-change"));
}

#[tokio::test]
async fn diff_and_show_rename_files_via_real_git() {
    let repo = init_repo();
    let mut base_content = String::new();
    for n in 0..10 {
        base_content.push_str(&format!("line{n}\n"));
    }
    write_file(repo.path(), "old name.txt", &base_content);
    commit_all(repo.path(), "before rename");
    run_git(repo.path(), &["mv", "old name.txt", "new name.txt"]);
    commit_all(repo.path(), "pure rename");

    let ex = executor_for(repo.path());
    let show = call_show(&ex, GitShowArgs::default()).await;
    assert_eq!(show.files.len(), 1);
    assert_eq!(show.files[0].path, "new name.txt");
    assert_eq!(show.files[0].status, "R");
    assert_eq!(show.files[0].insertions, 0);
    assert_eq!(show.files[0].deletions, 0);

    run_git(repo.path(), &["mv", "new name.txt", "renamed again.txt"]);
    write_file(
        repo.path(),
        "renamed again.txt",
        &format!("{base_content}extra line\n"),
    );
    run_git(repo.path(), &["add", "-A"]);
    let staged = call_diff(
        &ex,
        GitDiffArgs {
            staged: Some(true),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(staged.files.len(), 1);
    assert_eq!(staged.files[0].path, "renamed again.txt");
    assert_eq!(staged.files[0].status, "R");
    assert_eq!(staged.files[0].insertions, 1);
    assert_eq!(staged.files[0].deletions, 0);
}

#[tokio::test]
async fn log_order_limit_rev_path_stat_and_body() {
    let repo = init_repo();
    let base_lines = "l1\nl2\nl3\nl4\nl5\n";
    write_file(repo.path(), "a.txt", base_lines);
    let c1 = commit_all(repo.path(), "first");

    write_file(repo.path(), "a.txt", "l1\nl2-new\nl3-new\nl4\nl5\n");
    write_file(repo.path(), "b.txt", "b1\nb2\nb3\nb4\n");
    let c2 = commit_all_message(
        repo.path(),
        "second",
        "body line 1\nbody line 2: colon\nbody line 3",
        None,
    );
    write_file(repo.path(), "a.txt", "l1\nl2-new\nl3-new\nl4\nl5\nl6\n");
    commit_all(repo.path(), "third");

    let ex = executor_for(repo.path());
    let all = call_log(&ex, GitLogArgs::default()).await;
    assert!(!all.truncated);
    let subjects: Vec<&str> = all.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, vec!["third", "second", "first"]);
    assert_eq!(all.commits[1].oid, oid(&c2));
    assert_eq!(all.commits[2].oid, oid(&c1));
    for c in &all.commits {
        assert!(c.files_changed.is_none() && c.insertions.is_none() && c.deletions.is_none());
        let ts = c.timestamp.to_string();
        assert!(ts.len() == 24 && ts.ends_with('Z') && ts.as_bytes().get(19) == Some(&b'.'));
        assert!(c.oid.to_hex().starts_with(&c.short_oid));
        assert!(c.author.contains("Test") && c.author.contains("test@example.com"));
    }

    let capped = call_log(
        &ex,
        GitLogArgs {
            limit: Some(2),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(capped.commits.len(), 2);
    assert!(capped.truncated);
    let room = call_log(
        &ex,
        GitLogArgs {
            limit: Some(5),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(room.commits.len(), 3);
    assert!(!room.truncated);

    for bad_limit in [0, 201] {
        let err = call_err(
            &ex,
            HostToolCall::GitLog(GitLogArgs {
                limit: Some(bad_limit),
                ..Default::default()
            }),
        )
        .await;
        assert_validation(&err);
    }

    let from_first = call_log(
        &ex,
        GitLogArgs {
            rev: Some(c1.clone()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(from_first.commits.len(), 1);
    assert_eq!(from_first.commits[0].subject, "first");
    let from_second = call_log(
        &ex,
        GitLogArgs {
            rev: Some(c2),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(from_second.commits.len(), 2);
    assert_eq!(from_second.commits[0].subject, "second");

    let by_path = call_log(
        &ex,
        GitLogArgs {
            path: Some("b.txt".to_owned()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(by_path.commits.len(), 1);
    assert_eq!(by_path.commits[0].subject, "second");

    let with_stats = call_log(
        &ex,
        GitLogArgs {
            stat: Some(true),
            limit: Some(50),
            ..Default::default()
        },
    )
    .await;
    let second = with_stats
        .commits
        .iter()
        .find(|c| c.subject == "second")
        .unwrap();
    assert_eq!(second.files_changed, Some(2));
    assert_eq!(second.insertions, Some(6));
    assert_eq!(second.deletions, Some(2));
    let third = with_stats
        .commits
        .iter()
        .find(|c| c.subject == "third")
        .unwrap();
    assert_eq!(third.files_changed, Some(1));
    assert_eq!(third.insertions, Some(1));
    assert_eq!(third.deletions, Some(0));
}

#[tokio::test]
async fn show_head_sha_tag_body_path_stat_truncation_and_non_commit() {
    let repo = init_repo();
    write_file(repo.path(), "a.txt", "a-one\n");
    write_file(repo.path(), "b.txt", "b-one\n");
    let c1 = commit_all_message(
        repo.path(),
        "show subject",
        "first body line\nsecond body line",
        Some("Custom Author <custom@example.com>"),
    );
    write_file(repo.path(), "a.txt", "a-two\na-three\n");
    let c2 = commit_all(repo.path(), "second commit");

    let ex = executor_for(repo.path());
    let head = call_show(&ex, GitShowArgs::default()).await;
    assert_eq!(head.oid, oid(&c2));
    assert_eq!(head.subject, "second commit");
    assert!(head.author.contains("Test") && head.author.contains("test@example.com"));
    assert!(head.patch.is_some());

    let by_sha = call_show(
        &ex,
        GitShowArgs {
            rev: Some(c1.clone()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(by_sha.oid, oid(&c1));
    assert_eq!(by_sha.author, "Custom Author <custom@example.com>");
    assert_eq!(by_sha.subject, "show subject");
    assert_eq!(by_sha.body, "first body line\nsecond body line\n");
    assert_eq!(by_sha.files.len(), 2);
    assert!(by_sha.short_oid.len() >= 7);
    assert!(by_sha.oid.to_hex().starts_with(&by_sha.short_oid));

    run_git(
        repo.path(),
        &["tag", "-a", "v1.0", "-m", "tag message", &c1],
    );
    let tagged = call_show(
        &ex,
        GitShowArgs {
            rev: Some("v1.0".to_owned()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        tagged.oid,
        oid(&c1),
        "annotated tag must peel to commit oid"
    );
    assert_eq!(tagged.subject, "show subject");

    let path_filtered = call_show(
        &ex,
        GitShowArgs {
            rev: Some(c1.clone()),
            path: Some("a.txt".to_owned()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(path_filtered.files.len(), 1);
    assert_eq!(path_filtered.files[0].path, "a.txt");
    let fp = path_filtered.patch.unwrap();
    assert!(fp.contains("a-one") && !fp.contains("b-one"));

    let stat_only = call_show(
        &ex,
        GitShowArgs {
            rev: Some(c1.clone()),
            stat_only: Some(true),
            ..Default::default()
        },
    )
    .await;
    assert!(stat_only.patch.is_none());
    assert!(!stat_only.truncated);
    assert_eq!(stat_only.total_bytes, 0);
    assert_eq!(stat_only.files.len(), 2);

    let full_len = by_sha.patch.as_ref().map_or(0, String::len) as u64;
    assert!(full_len > 100);
    let trunc = call_show(
        &ex,
        GitShowArgs {
            rev: Some(c1),
            max_bytes: Some(60),
            ..Default::default()
        },
    )
    .await;
    assert!(trunc.truncated);
    assert_eq!(trunc.total_bytes, full_len);
    assert!(trunc.patch.unwrap().len() <= 60);

    let blob_sha = run_git(repo.path(), &["hash-object", "a.txt"]);
    let err = call_err(
        &ex,
        HostToolCall::GitShow(GitShowArgs {
            rev: Some(blob_sha),
            ..Default::default()
        }),
    )
    .await;
    assert_validation(&err);
}

#[tokio::test]
async fn default_max_bytes_constant_and_clean_diff() {
    assert_eq!(GIT_DEFAULT_MAX_BYTES, 262_144);
    let repo = init_repo();
    write_file(repo.path(), "f.txt", "clean\n");
    commit_all(repo.path(), "c1");
    let ex = executor_for(repo.path());
    let out = call_diff(&ex, GitDiffArgs::default()).await;
    assert!(out.files.is_empty());
    assert_eq!(out.patch.as_deref(), Some(""));
    assert_eq!(out.total_bytes, 0);
    assert!(!out.truncated);
}

// ---------- Security, validation, errors, redaction ----------

#[tokio::test]
async fn option_injection_revisions_rejected_without_side_effects() {
    let repo = init_repo();
    write_file(repo.path(), "f.txt", "v\n");
    commit_all(repo.path(), "c1");
    write_file(repo.path(), "f.txt", "v2\n");
    let ex = executor_for(repo.path());
    let pwned_path = repo.path().join("pwned");

    let bad_revs = [
        "-c".to_owned(),
        "--exec".to_owned(),
        format!("--output={}/pwned", repo.path().display()),
        "-c core.hooksPath=/tmp".to_owned(),
        String::new(),
        "HEAD --exec=x".to_owned(),
        "HEAD\n".to_owned(),
        "--upload-pack=touch pwned".to_owned(),
    ];
    for bad in &bad_revs {
        for call in [
            HostToolCall::GitLog(GitLogArgs {
                rev: Some(bad.clone()),
                ..Default::default()
            }),
            HostToolCall::GitShow(GitShowArgs {
                rev: Some(bad.clone()),
                ..Default::default()
            }),
            HostToolCall::GitDiff(GitDiffArgs {
                base: Some(bad.clone()),
                ..Default::default()
            }),
            HostToolCall::GitDiff(GitDiffArgs {
                base: Some("HEAD".to_owned()),
                target: Some(bad.clone()),
                ..Default::default()
            }),
        ] {
            let err = call_err(&ex, call).await;
            assert_validation(&err);
        }
    }
    assert!(
        !pwned_path.exists(),
        "injection attempt must not create file"
    );

    // Unknown but syntactically safe revision -> non-zero git exit -> Validation, bounded stderr.
    for call in [
        HostToolCall::GitLog(GitLogArgs {
            rev: Some("definitely-missing-rev-xyz".to_owned()),
            ..Default::default()
        }),
        HostToolCall::GitShow(GitShowArgs {
            rev: Some("definitely-missing-rev-xyz".to_owned()),
            ..Default::default()
        }),
        HostToolCall::GitDiff(GitDiffArgs {
            base: Some("definitely-missing-rev-xyz".to_owned()),
            ..Default::default()
        }),
    ] {
        let err = call_err(&ex, call).await;
        assert_validation(&err);
        if let ToolError::Validation { message } = err {
            assert!(message.len() < 32_768);
        }
    }

    // Non-`--` leading pathspec cannot inject options either (confined path after `--`).
    write_file(repo.path(), "-weird.txt", "w1\n");
    commit_all(repo.path(), "add dash file");
    write_file(repo.path(), "-weird.txt", "w2\n");
    let out = call_diff(
        &ex,
        GitDiffArgs {
            paths: Some(vec!["-weird.txt".to_owned()]),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(out.files.len(), 1);
    assert_eq!(out.files[0].path, "-weird.txt");
}

#[tokio::test]
async fn path_escapes_and_argument_bounds_enforced() {
    let repo = init_repo();
    write_file(repo.path(), "tracked.txt", "x\n");
    commit_all(repo.path(), "c1");
    let outside = tempfile::tempdir().unwrap();
    write_file(outside.path(), "outside.txt", "outside\n");
    write_file(outside.path(), "dir/file.txt", "in dir\n");

    let link_file = repo.path().join("link-file.txt");
    let link_dir = repo.path().join("link-dir");
    std::os::unix::fs::symlink(outside.path().join("outside.txt"), &link_file).unwrap();
    std::os::unix::fs::symlink(outside.path().join("dir"), &link_dir).unwrap();

    let ex = executor_for(repo.path());
    let outside_abs = outside
        .path()
        .join("outside.txt")
        .to_string_lossy()
        .into_owned();

    for bad_paths in [
        vec!["../outside.txt".to_owned()],
        vec!["/etc/passwd".to_owned()],
        vec!["link-file.txt".to_owned()],
        vec!["link-dir".to_owned()],
        vec![outside_abs.clone()],
    ] {
        let err = call_err(
            &ex,
            HostToolCall::GitDiff(GitDiffArgs {
                paths: Some(bad_paths),
                ..Default::default()
            }),
        )
        .await;
        assert_confinement_error(&err);
    }

    for bad_path in [
        "../outside.txt",
        outside_abs.as_str(),
        "link-file.txt",
        "link-dir",
    ] {
        for call in [
            HostToolCall::GitLog(GitLogArgs {
                path: Some(bad_path.to_owned()),
                ..Default::default()
            }),
            HostToolCall::GitShow(GitShowArgs {
                path: Some(bad_path.to_owned()),
                ..Default::default()
            }),
        ] {
            let err = call_err(&ex, call).await;
            assert_confinement_error(&err);
        }
    }

    for call in [
        HostToolCall::GitDiff(GitDiffArgs {
            paths: Some(Vec::new()),
            ..Default::default()
        }),
        HostToolCall::GitDiff(GitDiffArgs {
            context_lines: Some(21),
            ..Default::default()
        }),
        HostToolCall::GitDiff(GitDiffArgs {
            max_bytes: Some(0),
            ..Default::default()
        }),
        HostToolCall::GitDiff(GitDiffArgs {
            max_bytes: Some(1_048_577),
            ..Default::default()
        }),
        HostToolCall::GitDiff(GitDiffArgs {
            staged: Some(true),
            base: Some("HEAD".to_owned()),
            ..Default::default()
        }),
        HostToolCall::GitDiff(GitDiffArgs {
            target: Some("HEAD".to_owned()),
            ..Default::default()
        }),
        HostToolCall::GitShow(GitShowArgs {
            max_bytes: Some(0),
            ..Default::default()
        }),
        HostToolCall::GitShow(GitShowArgs {
            max_bytes: Some(1_048_577),
            ..Default::default()
        }),
        HostToolCall::GitStatus(GitStatusArgs {
            include_untracked: None,
            limit: Some(0),
        }),
        HostToolCall::GitStatus(GitStatusArgs {
            include_untracked: None,
            limit: Some(10_001),
        }),
    ] {
        assert_validation(&validate_call_args(&ex.policy, &call).unwrap_err());
        let err = call_err(&ex, call).await;
        assert_validation(&err);
    }

    // Protected credential path inside workspace -> PermissionDenied.
    let secret_file = repo.path().join("protected-creds");
    write_file(repo.path(), "protected-creds", "secret\n");
    let policy = PolicyEngine::with_protected_paths(repo.path(), [secret_file]).unwrap();
    let protected_ex = GitExecutor::new(policy, SecretRedactor::empty());
    let err = call_err(
        &protected_ex,
        HostToolCall::GitDiff(GitDiffArgs {
            paths: Some(vec!["protected-creds".to_owned()]),
            ..Default::default()
        }),
    )
    .await;
    assert!(matches!(err, ToolError::PermissionDenied { .. }));

    // Direct non-git calls to validate_call_args pass through Ok.
    assert!(super::validate_revision("rev", "main~2").is_ok());
}

#[tokio::test]
async fn non_git_and_bare_repositories_fail_validation() {
    let plain = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    run_git(bare.path(), &["init", "--bare", "-b", "main", "."]);

    for dir in [plain.path(), bare.path()] {
        let ex = executor_for(dir);
        for call in [
            HostToolCall::GitStatus(GitStatusArgs::default()),
            HostToolCall::GitDiff(GitDiffArgs::default()),
            HostToolCall::GitLog(GitLogArgs::default()),
            HostToolCall::GitShow(GitShowArgs::default()),
        ] {
            let err = call_err(&ex, call).await;
            match err {
                ToolError::Validation { message } => {
                    assert!(
                        message.contains("workspace is not inside a git repository"),
                        "message: {message}"
                    );
                }
                other => panic!("expected Validation for non-git dir, got {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn secrets_redacted_across_status_diff_log_show() {
    const CANARY: &str = "canarysecretvalue9876";
    let repo = init_repo();
    write_file(
        repo.path(),
        "secret.txt",
        &format!("base line\ncommitted {CANARY} line\n"),
    );
    commit_all_message(
        repo.path(),
        &format!("subject {CANARY}"),
        &format!("body line {CANARY}"),
        Some(&format!("{CANARY} <test@example.com>")),
    );
    write_file(
        repo.path(),
        "secret.txt",
        &format!("base line\ncommitted {CANARY} line\nworktree {CANARY}\n"),
    );
    write_file(
        repo.path(),
        &format!("untracked-{CANARY}.txt"),
        "untracked secret name\n",
    );

    let redactor = SecretRedactor::new([CANARY]).unwrap();
    let ex = GitExecutor::new(policy_for(repo.path()), redactor);

    let status = call_status(&ex, GitStatusArgs::default()).await;
    assert!(!status.untracked.is_empty());
    assert!(status.untracked.iter().any(|p| p.contains("[REDACTED]")));
    assert!(status.untracked.iter().all(|p| !p.contains(CANARY)));

    let diff = call_diff(&ex, GitDiffArgs::default()).await;
    let dp = diff.patch.unwrap();
    assert!(
        dp.contains("[REDACTED]"),
        "patch should redact secret: {dp}"
    );
    assert!(!dp.contains(CANARY));

    let log = call_log(&ex, GitLogArgs::default()).await;
    assert!(log.commits[0].subject.contains("[REDACTED]"));
    assert!(log.commits[0].author.contains("[REDACTED]"));
    assert!(!log.commits[0].subject.contains(CANARY));
    assert!(!log.commits[0].author.contains(CANARY));

    let show = call_show(&ex, GitShowArgs::default()).await;
    let sp = show.patch.unwrap();
    for field in [&sp, &show.subject, &show.body, &show.author] {
        assert!(
            field.contains("[REDACTED]"),
            "expected redaction in {field}"
        );
        assert!(!field.contains(CANARY), "secret leaked in {field}");
    }
}

// ---------- ToolPipeline integration: Allow in all modes, zero approvals ----------

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<SessionEvent>>,
    next_seq: AtomicU64,
}

impl RecordingSink {
    fn snapshot(&self) -> Vec<SessionEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl EventSink for RecordingSink {
    fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
        self.events.lock().unwrap().extend_from_slice(events);
        Ok(events
            .iter()
            .map(|_| Seq(self.next_seq.fetch_add(1, Ordering::SeqCst)))
            .collect())
    }
}

struct CountingApprovals {
    calls: AtomicUsize,
}

impl ApprovalChannel for CountingApprovals {
    fn request<'a>(
        &'a self,
        _prompt: ApprovalPrompt,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = ApprovalOutcome> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { ApprovalOutcome::Decided(ApprovalDecision::Deny) })
    }
}

async fn assert_pipeline_git_allowed(root: &Path, seed: &mut u64) {
    let modes = [
        PermissionMode::ReadOnly,
        PermissionMode::WorkspaceWrite,
        PermissionMode::DangerFullAccess,
    ];
    for (mode_index, mode) in modes.into_iter().enumerate() {
        *seed += 1;
        let policy = policy_for(root);
        let fs: Arc<dyn FsToolHandler> = Arc::new(FsExecutor::new(policy.clone()));
        let sink = Arc::new(RecordingSink::default());
        let approvals = Arc::new(CountingApprovals {
            calls: AtomicUsize::new(0),
        });
        let sink_dyn: Arc<dyn EventSink> = Arc::clone(&sink) as _;
        let approvals_dyn: Arc<dyn ApprovalChannel> = Arc::clone(&approvals) as _;
        let sessions_root = tempfile::tempdir().unwrap();
        let session_id: SessionId = format!("00000000-0000-7000-8000-{:012x}", *seed)
            .parse()
            .unwrap();
        let pipeline = ToolPipeline::new(ToolPipelineConfig {
            session_id,
            policy,
            redactor: SecretRedactor::empty(),
            sessions_root: sessions_root.path().to_path_buf(),
            budget: ContextBudget::default(),
            fs,
            sink: sink_dyn,
            approvals: approvals_dyn,
            permission_mode: mode,
            shell_priority: ShellPriority::Low,
        });
        pipeline.set_step_context(StepContext {
            turn_id: "00000000-0000-7000-8000-000000000011".parse().unwrap(),
            step_id: "00000000-0000-7000-8000-000000000021".parse().unwrap(),
            parent_call_id: CallId::try_new(format!("outer-{}", *seed)).unwrap(),
        });

        let calls = [
            HostToolCall::GitStatus(GitStatusArgs::default()),
            HostToolCall::GitDiff(GitDiffArgs::default()),
            HostToolCall::GitLog(GitLogArgs::default()),
            HostToolCall::GitShow(GitShowArgs::default()),
        ];
        for (call_index, call) in calls.into_iter().enumerate() {
            let kind = call.tool_name();
            let call_id =
                CallId::try_new(format!("call-{}-{mode_index}-{call_index}", *seed)).unwrap();
            let out = BindingHost::invoke(&pipeline, call_id, call, CancelToken::new())
                .await
                .unwrap_or_else(|error| {
                    panic!("{kind} failed in {mode:?} on {}: {error}", root.display())
                });
            let matched = matches!(
                (kind.as_ref(), &out),
                ("git.status", HostToolOutput::GitStatus(_))
                    | ("git.diff", HostToolOutput::GitDiff(_))
                    | ("git.log", HostToolOutput::GitLog(_))
                    | ("git.show", HostToolOutput::GitShow(_))
            );
            assert!(matched, "unexpected output for {kind}: {out:?}");
        }

        assert_eq!(approvals.calls.load(Ordering::SeqCst), 0);
        let events = sink.snapshot();
        assert_eq!(
            events.len(),
            8,
            "4 calls x (ToolCall + ToolResult): {events:?}"
        );
        assert!(events.iter().all(|ev| matches!(
            ev,
            SessionEvent::ToolCall { .. } | SessionEvent::ToolResult { .. }
        )));
        assert!(
            !events
                .iter()
                .any(|ev| matches!(ev, SessionEvent::ApprovalRequested { .. }))
        );
    }
}

#[tokio::test]
async fn pipeline_allows_git_tools_zero_approvals_in_all_modes_and_worktrees() {
    let repo = init_repo();
    write_file(repo.path(), "tracked.txt", "one\n");
    commit_all(repo.path(), "initial commit");
    write_file(repo.path(), "tracked.txt", "one\ntwo\n");

    let wt_parent = tempfile::tempdir().unwrap();
    let wt_path = make_worktree(repo.path(), &wt_parent, "wt-pipeline");
    write_file(&wt_path, "wt-dirty.txt", "dirty in worktree\n");

    let mut seed = 100_u64;
    assert_pipeline_git_allowed(repo.path(), &mut seed).await;
    assert_pipeline_git_allowed(&wt_path, &mut seed).await;

    remove_worktree(repo.path(), &wt_path);
}

// ---------- Fake `git` script tests: env, argv, stderr redaction, timeout, Stop, Drop ----------

fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\nset -u\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn quote_sh(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy())
}

fn make_sleeper_script(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let script_pid = dir.join("script.pid");
    let sleeper_pid = dir.join("sleeper.pid");
    let body = format!(
        "echo $$ > {}\nsleep 30 &\necho $! > {}\nwait",
        quote_sh(&script_pid),
        quote_sh(&sleeper_pid)
    );
    let script = write_executable(dir, "fake-git-sleeper.sh", &body);
    (script, script_pid, sleeper_pid)
}

struct SleeperCleanup {
    script_pid: PathBuf,
    sleeper_pid: PathBuf,
}

impl Drop for SleeperCleanup {
    fn drop(&mut self) {
        for path in [&self.script_pid, &self.sleeper_pid] {
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                if path == &self.script_pid {
                    let _ignore = killpg(Pid::from_raw(pid), Signal::SIGKILL);
                } else {
                    let _ignore = kill(Pid::from_raw(pid), Signal::SIGKILL);
                }
            }
        }
    }
}

fn pid_gone_or_zombie(pid: i32) -> bool {
    if matches!(
        kill(Pid::from_raw(pid), None),
        Err(nix::errno::Errno::ESRCH)
    ) {
        return true;
    }
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')
                .map(|(_, tail)| tail.trim_start().starts_with('Z'))
        })
        .unwrap_or(false)
}

async fn read_pid_file(path: &Path) -> i32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for pid file {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_pid_gone(pid: i32, budget: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        if pid_gone_or_zombie(pid) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn timeout_kills_process_group_and_background_sleeper() {
    let repo = init_repo();
    commit_all(repo.path(), "init");
    let script_dir = tempfile::tempdir().unwrap();
    let (script, script_pid_path, sleeper_pid_path) = make_sleeper_script(script_dir.path());
    let _cleanup = SleeperCleanup {
        script_pid: script_pid_path.clone(),
        sleeper_pid: sleeper_pid_path.clone(),
    };

    let ex = executor_for(repo.path())
        .with_timeout(Duration::from_millis(200))
        .with_git_program(script);
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(4),
        ex.execute(
            HostToolCall::GitStatus(GitStatusArgs::default()),
            &CancelToken::new(),
        ),
    )
    .await
    .expect("timeout path returned within 4s");
    let elapsed = started.elapsed();
    let err = result.expect_err("expected timeout Io error");
    match &err {
        ToolError::Io { message } => {
            assert!(
                message.contains("git ") && message.contains("timed out after 200 ms"),
                "unexpected timeout message: {message}"
            );
        }
        other => panic!("expected Io timeout error, got {other:?}"),
    }
    assert!(elapsed < Duration::from_secs(3), "timeout took {elapsed:?}");

    let sleeper = read_pid_file(&sleeper_pid_path).await;
    let script_pid = read_pid_file(&script_pid_path).await;
    assert!(
        wait_pid_gone(sleeper, Duration::from_secs(3)).await,
        "background sleeper {sleeper} survived timeout"
    );
    assert!(pid_gone_or_zombie(script_pid));
}

#[tokio::test]
async fn stop_cancellation_kills_process_group_and_sleeper() {
    let repo = init_repo();
    commit_all(repo.path(), "init");
    let script_dir = tempfile::tempdir().unwrap();
    let (script, script_pid_path, sleeper_pid_path) = make_sleeper_script(script_dir.path());
    let _cleanup = SleeperCleanup {
        script_pid: script_pid_path.clone(),
        sleeper_pid: sleeper_pid_path.clone(),
    };

    let ex = executor_for(repo.path())
        .with_timeout(Duration::from_secs(30))
        .with_git_program(script);
    let cancel = CancelToken::new();
    let child_cancel = cancel.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        child_cancel.cancel();
    });

    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(4),
        ex.execute(HostToolCall::GitStatus(GitStatusArgs::default()), &cancel),
    )
    .await
    .expect("cancellation path returned within 4s");
    assert!(
        matches!(result, Err(ToolError::Cancelled)),
        "got {result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    canceller.await.unwrap();

    let sleeper = read_pid_file(&sleeper_pid_path).await;
    let script_pid = read_pid_file(&script_pid_path).await;
    assert!(
        wait_pid_gone(sleeper, Duration::from_secs(3)).await,
        "background sleeper {sleeper} survived Stop"
    );
    assert!(pid_gone_or_zombie(script_pid));
}

#[tokio::test]
async fn dropping_future_kills_process_group_immediately() {
    let repo = init_repo();
    commit_all(repo.path(), "init");
    let script_dir = tempfile::tempdir().unwrap();
    let (script, script_pid_path, sleeper_pid_path) = make_sleeper_script(script_dir.path());
    let _cleanup = SleeperCleanup {
        script_pid: script_pid_path.clone(),
        sleeper_pid: sleeper_pid_path.clone(),
    };

    let ex = executor_for(repo.path())
        .with_timeout(Duration::from_secs(30))
        .with_git_program(script);
    let handle = tokio::spawn(async move {
        ex.execute(
            HostToolCall::GitStatus(GitStatusArgs::default()),
            &CancelToken::new(),
        )
        .await
    });

    let script_pid = read_pid_file(&script_pid_path).await;
    let sleeper = read_pid_file(&sleeper_pid_path).await;
    handle.abort();
    let joined = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("aborted task settled quickly");
    assert!(joined.is_err(), "aborted task returned JoinError");

    assert!(
        wait_pid_gone(sleeper, Duration::from_secs(3)).await,
        "sleeper survived Drop of executor future"
    );
    assert!(
        wait_pid_gone(script_pid, Duration::from_secs(3)).await,
        "script process survived Drop of executor future"
    );
}

#[tokio::test]
async fn fake_script_receives_hardening_env_and_argv() {
    let repo = init_repo();
    commit_all(repo.path(), "init");
    let script_dir = tempfile::tempdir().unwrap();
    let env_file = script_dir.path().join("env.log");
    let argv_file = script_dir.path().join("argv.log");
    let body = format!(
        "printf 'LOCKS=%s\\n' \"${{GIT_OPTIONAL_LOCKS-unset}}\" >> {}\n\
         printf 'NO_LAZY=%s NO_SYS=%s NO_ATTR=%s LC_ALL=%s\\n' \"${{GIT_NO_LAZY_FETCH-unset}}\" \"${{GIT_CONFIG_NOSYSTEM-unset}}\" \"${{GIT_ATTR_NOSYSTEM-unset}}\" \"${{LC_ALL-unset}}\" >> {}\n\
         printf 'CEILING=%s\\n' \"${{GIT_CEILING_DIRECTORIES-unset}}\" >> {}\n\
         printf 'BEGIN\\n' >> {}\n\
         for a in \"$@\"; do printf '%s\\n' \"$a\" >> {}; done\n\
         sub=''\n\
         for a in \"$@\"; do\n\
           case \"$a\" in\n\
             rev-parse) sub='rev-parse' ;;\n\
             status) sub='status' ;;\n\
           esac\n\
         done\n\
         if [ \"$sub\" = 'rev-parse' ]; then printf 'true\\n'; exit 0; fi\n\
         if [ \"$sub\" = 'status' ]; then printf '# branch.oid (initial)\\0# branch.head main\\0'; exit 0; fi\n\
         exit 2",
        quote_sh(&env_file),
        quote_sh(&env_file),
        quote_sh(&env_file),
        quote_sh(&argv_file),
        quote_sh(&argv_file),
    );
    let script = write_executable(script_dir.path(), "fake-git-env.sh", &body);
    let ex = executor_for(repo.path()).with_git_program(script);

    let out = call_status(&ex, GitStatusArgs::default()).await;
    assert_eq!(out.branch.as_deref(), Some("main"));
    assert_eq!(out.head_oid, None);

    let env_log = std::fs::read_to_string(&env_file).unwrap();
    let expected_parent = std::fs::canonicalize(repo.path())
        .unwrap()
        .parent()
        .unwrap()
        .display()
        .to_string();
    assert!(env_log.contains("LOCKS=0"), "env log: {env_log}");
    assert!(env_log.contains("NO_LAZY=1 NO_SYS=1 NO_ATTR=1 LC_ALL=C"));
    assert!(
        env_log.contains(&format!("CEILING={expected_parent}")),
        "env log missing GIT_CEILING_DIRECTORIES={expected_parent}: {env_log}"
    );

    let argv_log = std::fs::read_to_string(&argv_file).unwrap();
    for expected in [
        "--no-pager",
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "core.pager=cat",
        "core.quotePath=true",
        "core.attributesFile=/dev/null",
        "color.ui=false",
        "status.relativePaths=false",
        "status.submoduleSummary=false",
        "diff.external=",
        "diff.relative=false",
        "diff.submodule=short",
        "log.showSignature=false",
        "log.follow=false",
        "gpg.program=/bin/false",
        "--porcelain=v2",
        "--branch",
        "-z",
        "--untracked-files=normal",
        "rev-parse",
        "status",
    ] {
        assert!(
            argv_log.contains(expected),
            "argv log missing {expected}: {argv_log}"
        );
    }
    let no_pager_pos = argv_log.find("--no-pager").unwrap();
    let status_pos = argv_log.find("\nstatus\n--porcelain=v2").unwrap();
    assert!(no_pager_pos < status_pos, "global flags precede subcommand");
}

#[tokio::test]
async fn fake_script_stderr_is_drained_past_cap_bounded_and_redacted() {
    const CANARY: &str = "canarysecretvalue9876";
    let repo = init_repo();
    commit_all(repo.path(), "init");
    let script_dir = tempfile::tempdir().unwrap();
    let body = format!(
        "sub=''\n\
         for a in \"$@\"; do case \"$a\" in rev-parse) sub='rev-parse' ;; status) sub='status' ;; esac; done\n\
         if [ \"$sub\" = 'rev-parse' ]; then printf 'true\\n'; exit 0; fi\n\
         printf 'fatal {CANARY} leaked\\n' >&2\n\
         i=0\n\
         while [ \"$i\" -lt 2000 ]; do\n\
           printf '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\\n' >&2\n\
           i=$((i + 1))\n\
         done\n\
         exit 3",
    );
    let script = write_executable(script_dir.path(), "fake-git-stderr.sh", &body);
    let redactor = SecretRedactor::new([CANARY]).unwrap();
    let ex = GitExecutor::new(policy_for(repo.path()), redactor).with_git_program(script);

    let started = tokio::time::Instant::now();
    let err = call_err(&ex, HostToolCall::GitStatus(GitStatusArgs::default())).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    match err {
        ToolError::Validation { message } => {
            assert!(message.contains("[REDACTED]"), "message: {message}");
            assert!(!message.contains(CANARY), "secret leaked: {message}");
            assert!(
                message.len() < 32_768,
                "stderr message unbounded: {}",
                message.len()
            );
        }
        other => panic!("expected Validation error, got {other:?}"),
    }
}

#[tokio::test]
async fn fake_script_metadata_overflow_fails_closed_without_pipe_deadlock() {
    let repo = init_repo();
    commit_all(repo.path(), "init");
    let script_dir = tempfile::tempdir().unwrap();
    // Emit 9 MiB stdout (> 8 MiB metadata cap) and 1 MiB stderr (past 64 KiB cap), then exit 0.
    let body = "sub=''\n\
        for a in \"$@\"; do case \"$a\" in rev-parse) sub='rev-parse' ;; status) sub='status' ;; esac; done\n\
        if [ \"$sub\" = 'rev-parse' ]; then printf 'true\\n'; exit 0; fi\n\
        if [ \"$sub\" = 'status' ]; then\n\
          head -c 9437184 /dev/zero\n\
          head -c 1048576 /dev/zero >&2\n\
          exit 0\n\
        fi\n\
        exit 2";
    let script = write_executable(script_dir.path(), "fake-git-overflow.sh", body);
    let ex = executor_for(repo.path()).with_git_program(script);

    let started = tokio::time::Instant::now();
    let err = call_err(&ex, HostToolCall::GitStatus(GitStatusArgs::default())).await;
    assert!(started.elapsed() < Duration::from_secs(8));
    match err {
        ToolError::Io { message } => {
            assert!(message.contains("metadata"), "message: {message}");
        }
        other => panic!("expected Io metadata overflow error, got {other:?}"),
    }
}

#[tokio::test]
async fn h1_subdirectory_workspace_is_confined_by_ceiling_directories() {
    let outer = init_repo();
    write_file(outer.path(), "secret-outside.txt", "top-secret\n");
    write_file(outer.path(), "sub/inside.txt", "hello\n");
    commit_all(outer.path(), "initial");
    let sub_ws = outer.path().join("sub");
    let ex = executor_for(&sub_ws);

    for call in [
        HostToolCall::GitStatus(GitStatusArgs::default()),
        HostToolCall::GitDiff(GitDiffArgs::default()),
        HostToolCall::GitLog(GitLogArgs::default()),
        HostToolCall::GitShow(GitShowArgs::default()),
    ] {
        let err = call_err(&ex, call).await;
        match err {
            ToolError::Validation { message } => {
                assert!(
                    message.contains("not inside a git repository"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected Validation non-repo error, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn h2_repo_config_gpg_relative_and_quotepath_do_not_run_or_corrupt() {
    let repo = init_repo();
    write_file(repo.path(), "a.txt", "line1\n");
    commit_all(repo.path(), "first");
    write_file(repo.path(), "a.txt", "line2\n");
    run_git(repo.path(), &["config", "log.showSignature", "true"]);
    run_git(repo.path(), &["config", "gpg.program", "/nonexistent/gpg"]);
    run_git(repo.path(), &["config", "diff.relative", "true"]);
    run_git(repo.path(), &["config", "core.quotePath", "false"]);
    let ex = executor_for(repo.path());

    let log = call_log(
        &ex,
        GitLogArgs {
            stat: Some(true),
            ..GitLogArgs::default()
        },
    )
    .await;
    assert_eq!(log.commits.len(), 1);
    let show = call_show(&ex, GitShowArgs::default()).await;
    assert_eq!(show.subject, "first");
    let diff = call_diff(&ex, GitDiffArgs::default()).await;
    assert_eq!(diff.files.len(), 1);
}

#[tokio::test]
async fn h3_show_untouched_or_missing_path_returns_commit_metadata_and_empty_diff() {
    let repo = init_repo();
    write_file(repo.path(), "untouched.txt", "base\n");
    commit_all(repo.path(), "base commit");
    write_file(repo.path(), "changed.txt", "new\n");
    commit_all(repo.path(), "touch changed only");
    let ex = executor_for(repo.path());

    for path in ["untouched.txt", "does-not-exist.txt"] {
        let out = call_show(
            &ex,
            GitShowArgs {
                rev: Some("HEAD".to_owned()),
                path: Some(path.to_owned()),
                stat_only: Some(false),
                max_bytes: None,
            },
        )
        .await;
        assert_eq!(out.subject, "touch changed only");
        assert!(out.files.is_empty(), "path={path} files={:?}", out.files);
        assert_eq!(out.patch.as_deref(), Some(""));
        assert_eq!(out.total_bytes, 0);
        assert!(!out.truncated);
    }
}

#[tokio::test]
async fn m1_show_rejects_revision_ranges_and_empty_ranges() {
    let repo = init_repo();
    write_file(repo.path(), "a.txt", "1\n");
    commit_all(repo.path(), "c1");
    write_file(repo.path(), "a.txt", "2\n");
    commit_all(repo.path(), "c2");
    let ex = executor_for(repo.path());

    for bad_rev in ["HEAD~1..HEAD", "HEAD..HEAD", "HEAD~1...HEAD", "HEAD^@"] {
        let err = call_err(
            &ex,
            HostToolCall::GitShow(GitShowArgs {
                rev: Some(bad_rev.to_owned()),
                ..GitShowArgs::default()
            }),
        )
        .await;
        assert!(
            matches!(err, ToolError::Validation { .. }),
            "rev={bad_rev} expected Validation, got {err:?}"
        );
    }
}

#[tokio::test]
async fn m4_single_per_call_deadline_bounds_multi_subprocess_diff() {
    let repo = init_repo();
    commit_all(repo.path(), "init");
    let script_dir = tempfile::tempdir().unwrap();
    // Each call sleeps 180 ms; with timeout = 300 ms, a per-subprocess timeout would allow
    // rev-parse + 3 diff calls (~720 ms), whereas a single per-call deadline times out <= ~1 s.
    let body = "sleep 0.18\n\
        for a in \"$@\"; do\n\
          case \"$a\" in\n\
            rev-parse) printf 'true\\n'; exit 0 ;;\n\
            diff) exit 0 ;;\n\
          esac\n\
        done\n\
        exit 0";
    let script = write_executable(script_dir.path(), "fake-git-slow.sh", body);
    let ex = executor_for(repo.path())
        .with_git_program(script)
        .with_timeout(Duration::from_millis(300));

    let started = tokio::time::Instant::now();
    let err = call_err(&ex, HostToolCall::GitDiff(GitDiffArgs::default())).await;
    assert!(
        matches!(&err, ToolError::Io { message } if message.contains("timed out")),
        "expected timeout Io error, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "per-call deadline did not fire promptly: {:?}",
        started.elapsed()
    );
}
