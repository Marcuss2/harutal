//! Unit tests for `fs`.

use std::os::unix::fs::symlink;
use std::time::{Duration, Instant};

use harutal_core::ids::SessionId;
use harutal_core::policy::PermissionMode;
use harutal_core::tools::{ContextStatsArgs, FsEditHunk};
use tempfile::TempDir;

use super::*;

fn workspace() -> (TempDir, FsExecutor) {
    workspace_with_protected(&[])
}

fn workspace_with_protected(protected: &[&str]) -> (TempDir, FsExecutor) {
    let dir = tempfile::tempdir().unwrap();
    let protected_paths: Vec<PathBuf> =
        protected.iter().map(|name| dir.path().join(name)).collect();
    let policy = PolicyEngine::with_protected_paths(dir.path(), protected_paths).unwrap();
    let executor = FsExecutor::new(policy);
    (dir, executor)
}

fn context(executor: &FsExecutor) -> ToolContext {
    ToolContext {
        session_id: SessionId::default(),
        workspace_root: executor.policy().workspace_root().to_path_buf(),
        permission_mode: PermissionMode::WorkspaceWrite,
    }
}

fn run(executor: &FsExecutor, call: HostToolCall) -> Result<HostToolOutput, ToolError> {
    executor.execute(&context(executor), call, &CancelToken::new())
}

fn write_bytes(dir: &Path, relative: &str, bytes: &[u8]) {
    let path = dir.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn write_text(dir: &Path, relative: &str, content: &str) {
    write_bytes(dir, relative, content.as_bytes());
}

fn read_text(dir: &Path, relative: &str) -> String {
    fs::read_to_string(dir.join(relative)).unwrap()
}

fn read_call(path: &str, offset: Option<u64>, limit: Option<u64>) -> HostToolCall {
    HostToolCall::FsRead(FsReadArgs {
        end_line: None,
        force: None,
        path: path.to_owned(),
        offset,
        limit,
    })
}

fn list_call(path: Option<&str>) -> HostToolCall {
    HostToolCall::FsList(FsListArgs {
        path: path.map(str::to_owned),
    })
}

fn glob_call(pattern: &str, path: Option<&str>, include_ignored: Option<bool>) -> HostToolCall {
    HostToolCall::FsGlob(FsGlobArgs {
        pattern: pattern.to_owned(),
        path: path.map(str::to_owned),
        include_ignored,
    })
}

fn grep_call(
    pattern: &str,
    path: Option<&str>,
    glob: Option<&str>,
    limit: Option<u64>,
    include_ignored: Option<bool>,
) -> HostToolCall {
    HostToolCall::FsGrep(FsGrepArgs {
        paths: None,
        before_context: None,
        after_context: None,
        pattern: pattern.to_owned(),
        path: path.map(str::to_owned),
        glob: glob.map(str::to_owned),
        limit,
        include_ignored,
    })
}

fn write_call(path: &str, content: &str, expected_sha256: Option<Sha256Digest>) -> HostToolCall {
    HostToolCall::FsWrite(FsWriteArgs {
        path: path.to_owned(),
        content: content.to_owned(),
        expected_sha256,
    })
}

fn edit_call_single(
    path: &str,
    old_string: &str,
    new_string: &str,
    replace_all: Option<bool>,
    expected_sha256: Option<Sha256Digest>,
) -> HostToolCall {
    HostToolCall::FsEdit(FsEditArgs {
        path: path.to_owned(),
        old_string: Some(old_string.to_owned()),
        new_string: Some(new_string.to_owned()),
        replace_all,
        edits: None,
        expected_sha256,
    })
}

fn edit_call_batch(
    path: &str,
    edits: Vec<FsEditHunk>,
    expected_sha256: Option<Sha256Digest>,
) -> HostToolCall {
    HostToolCall::FsEdit(FsEditArgs {
        path: path.to_owned(),
        old_string: None,
        new_string: None,
        replace_all: None,
        edits: Some(edits),
        expected_sha256,
    })
}

fn hunk(old_string: &str, new_string: &str, replace_all: Option<bool>) -> FsEditHunk {
    FsEditHunk {
        old_string: old_string.to_owned(),
        new_string: new_string.to_owned(),
        replace_all,
    }
}

fn read_ok(result: Result<HostToolOutput, ToolError>) -> FsReadOutput {
    match result {
        Ok(HostToolOutput::FsRead(output)) => output,
        other => panic!("expected fs.read output, got {other:?}"),
    }
}

fn list_ok(result: Result<HostToolOutput, ToolError>) -> FsListOutput {
    match result {
        Ok(HostToolOutput::FsList(output)) => output,
        other => panic!("expected fs.list output, got {other:?}"),
    }
}

fn glob_ok(result: Result<HostToolOutput, ToolError>) -> FsGlobOutput {
    match result {
        Ok(HostToolOutput::FsGlob(output)) => output,
        other => panic!("expected fs.glob output, got {other:?}"),
    }
}

fn grep_ok(result: Result<HostToolOutput, ToolError>) -> FsGrepOutput {
    match result {
        Ok(HostToolOutput::FsGrep(output)) => output,
        other => panic!("expected fs.grep output, got {other:?}"),
    }
}

fn write_ok(result: Result<HostToolOutput, ToolError>) -> FsWriteOutput {
    match result {
        Ok(HostToolOutput::FsWrite(output)) => output,
        other => panic!("expected fs.write output, got {other:?}"),
    }
}

fn edit_ok(result: Result<HostToolOutput, ToolError>) -> FsEditOutput {
    match result {
        Ok(HostToolOutput::FsEdit(output)) => output,
        other => panic!("expected fs.edit output, got {other:?}"),
    }
}

fn validation_message(result: Result<HostToolOutput, ToolError>) -> String {
    match result {
        Err(ToolError::Validation { message }) => message,
        other => panic!("expected validation error, got {other:?}"),
    }
}

fn not_text_reason(result: Result<HostToolOutput, ToolError>) -> NotTextReason {
    match result {
        Err(ToolError::NotText { reason, .. }) => reason,
        other => panic!("expected NOT_TEXT error, got {other:?}"),
    }
}

fn no_temp_files_in(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".harutal-tmp-"),
            "unexpected temporary file {name}"
        );
    }
}

fn setup_ignore_fixture(dir: &Path) {
    write_text(dir, ".git/config", "git config\n");
    write_text(dir, ".git/ignored-in-git.txt", "needle in git\n");
    write_text(dir, ".github/workflows/ci.yml", "name: ci\nneedle\n");
    write_text(dir, ".gitignore", "target/\n*.log\n!important.log\n");
    write_text(dir, "target/debug/app.txt", "needle in target\n");
    write_text(dir, "nested/.gitignore", "generated/\n");
    write_text(dir, "nested/generated/x.rs", "needle generated\n");
    write_text(dir, "nested/keep.rs", "needle nested\n");
    write_text(dir, "src/main.rs", "fn main() {\n    // needle\n}\n");
    write_text(dir, "root.rs", "needle root\n");
    write_text(dir, "logs/app.log", "needle log\n");
    write_text(dir, "logs/important.log", "needle important\n");
    write_text(dir, ".hidden", "needle hidden\n");
    write_bytes(dir, "binary.bin", b"needle\0binary");
    write_bytes(dir, "invalid-utf8.txt", b"needle \xff\xfe");
}

#[test]
fn descriptors_cover_all_six_fs_tools_in_canonical_order() {
    let list = descriptors();
    let names: Vec<&str> = list.iter().map(|d| d.name.as_ref()).collect();
    assert_eq!(
        names,
        [
            "fs.read", "fs.list", "fs.glob", "fs.grep", "fs.write", "fs.edit"
        ]
    );
    for descriptor in &list[..4] {
        assert!(
            descriptor.annotations.read_only,
            "{} must be read-only",
            descriptor.name
        );
        assert!(!descriptor.annotations.destructive);
        assert!(descriptor.annotations.idempotent);
        assert!(!descriptor.annotations.open_world);
    }
    for descriptor in &list[4..] {
        assert!(!descriptor.annotations.read_only);
        assert!(descriptor.annotations.destructive);
        assert!(!descriptor.annotations.idempotent);
        assert!(!descriptor.annotations.open_world);
    }
    for descriptor in &list {
        assert_eq!(descriptor.version, "1");
        assert_eq!(descriptor.display_name, descriptor.name.as_ref());
    }
    let ValueType::Object { name, fields } = &list[0].returns else {
        panic!("fs.read must return an object");
    };
    assert_eq!(name, "FsReadResult");
    let field_names: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
    assert_eq!(
        field_names,
        [
            "content",
            "start_line",
            "end_line",
            "total_lines",
            "truncated",
            "sha256"
        ]
    );
    let read_params: Vec<&str> = list[0]
        .params
        .iter()
        .map(|param| param.name.as_str())
        .collect();
    assert_eq!(
        read_params,
        ["path", "offset", "limit", "end_line", "force"]
    );
    let grep_params: Vec<&str> = list[3]
        .params
        .iter()
        .map(|param| param.name.as_str())
        .collect();
    assert_eq!(
        grep_params,
        [
            "pattern",
            "path",
            "paths",
            "glob",
            "limit",
            "include_ignored",
            "before_context",
            "after_context"
        ]
    );
    let ValueType::Object { fields, .. } = &list[3].returns else {
        panic!("fs.grep must return an object");
    };
    let Some(ValueType::List(inner)) = fields.first().map(|field| &field.ty) else {
        panic!("fs.grep matches must be a list");
    };
    let ValueType::Object { name, fields } = inner.as_ref() else {
        panic!("fs.grep match must be an object");
    };
    assert_eq!(name, "FsGrepMatch");
    let match_fields: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
    assert_eq!(match_fields, ["path", "line", "text", "before", "after"]);
    let ValueType::Object { name, fields } = &list[5].returns else {
        panic!("fs.edit must return an object");
    };
    assert_eq!(name, "FsEditResult");
    let field_names: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
    assert_eq!(
        field_names,
        ["replacements", "diff", "first_changed_line", "sha256"]
    );
    let (_dir, executor) = workspace();
    assert_eq!(executor.descriptors().len(), 6);
}

#[test]
fn read_returns_raw_text_with_line_metadata() {
    let (dir, executor) = workspace();
    let bytes = b"alpha\nbeta\ngamma\n";
    write_bytes(dir.path(), "sample.txt", bytes);
    let expected_hash = Sha256Digest::from_bytes(bytes);
    let output = read_ok(run(&executor, read_call("sample.txt", None, None)));
    assert_eq!(output.content, "alpha\nbeta\ngamma\n");
    assert_eq!(output.start_line, 1);
    assert_eq!(output.end_line, 3);
    assert_eq!(output.total_lines, 3);
    assert!(!output.truncated);
    assert_eq!(output.sha256, expected_hash);
    assert!(!output.content.contains("1: "));

    let output = read_ok(run(&executor, read_call("sample.txt", Some(2), Some(1))));
    assert_eq!(output.content, "beta\n");
    assert_eq!(output.start_line, 2);
    assert_eq!(output.end_line, 2);
    assert_eq!(output.total_lines, 3);
    assert!(!output.truncated);

    let output = read_ok(run(&executor, read_call("sample.txt", Some(2), Some(5))));
    assert_eq!(output.content, "beta\ngamma\n");
    assert_eq!(output.start_line, 2);
    assert_eq!(output.end_line, 3);

    let output = read_ok(run(&executor, read_call("sample.txt", Some(4), None)));
    assert_eq!(output.content, "");
    assert_eq!(output.start_line, 4);
    assert_eq!(output.end_line, 3);
    assert_eq!(output.total_lines, 3);
    assert!(!output.truncated);

    write_text(dir.path(), "no-newline.txt", "one\ntwo");
    let output = read_ok(run(&executor, read_call("no-newline.txt", None, None)));
    assert_eq!(output.content, "one\ntwo");
    assert_eq!(output.start_line, 1);
    assert_eq!(output.end_line, 2);
    assert_eq!(output.total_lines, 2);

    write_text(dir.path(), "empty.txt", "");
    let output = read_ok(run(&executor, read_call("empty.txt", None, None)));
    assert_eq!(output.content, "");
    assert_eq!(output.start_line, 1);
    assert_eq!(output.end_line, 0);
    assert_eq!(output.total_lines, 0);
    assert!(!output.truncated);

    write_text(dir.path(), "crlf.txt", "a\r\nb\r\n");
    let output = read_ok(run(&executor, read_call("crlf.txt", None, None)));
    assert_eq!(output.content, "a\r\nb\r\n");
    assert_eq!(output.total_lines, 2);
    assert_eq!(output.end_line, 2);

    write_text(dir.path(), "unicode.txt", "héllo 🌍\n");
    let output = read_ok(run(&executor, read_call("unicode.txt", None, None)));
    assert_eq!(output.content, "héllo 🌍\n");
    assert_eq!(output.total_lines, 1);

    let absolute = dir.path().join("sample.txt").to_string_lossy().into_owned();
    let output = read_ok(run(&executor, read_call(&absolute, None, None)));
    assert_eq!(output.content, "alpha\nbeta\ngamma\n");
}

#[test]
fn read_default_limit_is_two_thousand_lines() {
    let (dir, executor) = workspace();
    let content: String = (0..2005).map(|index| format!("line{index}\n")).collect();
    write_text(dir.path(), "many.txt", &content);
    let output = read_ok(run(&executor, read_call("many.txt", None, None)));
    assert_eq!(output.start_line, 1);
    assert_eq!(output.end_line, 2000);
    assert_eq!(output.total_lines, 2005);
    assert!(!output.truncated);
    assert_eq!(output.content.lines().count(), 2000);
    assert!(output.content.starts_with("line0\n"));
    assert!(output.content.ends_with("line1999\n"));
}

#[test]
fn read_validates_offset_and_limit() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "sample.txt", "a\n");
    let message = validation_message(run(&executor, read_call("sample.txt", Some(0), None)));
    assert!(message.contains("offset"), "message: {message}");
    let message = validation_message(run(&executor, read_call("sample.txt", None, Some(0))));
    assert!(message.contains("limit"), "message: {message}");
}

#[test]
fn read_rejects_binary_and_invalid_utf8_without_lossy_decoding() {
    let (dir, executor) = workspace();
    let canonical = dir.path().canonicalize().unwrap();

    write_bytes(dir.path(), "blob.bin", b"abc\0def");
    let error = run(&executor, read_call("blob.bin", None, None)).unwrap_err();
    assert_eq!(not_text_reason(Err(error.clone())), NotTextReason::Binary);
    let value = serde_json::to_value(&error).unwrap();
    assert_eq!(value["code"], serde_json::json!("NOT_TEXT"));
    assert_eq!(value["details"]["kind"], serde_json::json!("not_text"));
    assert_eq!(value["details"]["reason"], serde_json::json!("binary"));
    assert_eq!(
        value["details"]["path"],
        serde_json::json!(canonical.join("blob.bin"))
    );

    write_bytes(dir.path(), "latin1.txt", b"ok\xff\xfe");
    let error = run(&executor, read_call("latin1.txt", None, None)).unwrap_err();
    assert_eq!(
        not_text_reason(Err(error.clone())),
        NotTextReason::InvalidUtf8
    );
    let value = serde_json::to_value(&error).unwrap();
    assert_eq!(
        value["details"]["reason"],
        serde_json::json!("invalid_utf8")
    );

    write_bytes(dir.path(), "both.bin", b"\0\xff");
    assert_eq!(
        not_text_reason(run(&executor, read_call("both.bin", None, None))),
        NotTextReason::Binary
    );

    write_bytes(dir.path(), "late-nul.txt", b"first\nsecond\0\n");
    assert_eq!(
        not_text_reason(run(&executor, read_call("late-nul.txt", Some(1), Some(1)))),
        NotTextReason::Binary
    );
}

#[test]
fn read_truncates_at_one_mib_line_and_char_boundaries() {
    let (dir, executor) = workspace();
    let line1 = format!("{}\n", "a".repeat(600_000));
    let line2 = format!("{}\n", "b".repeat(600_000));
    write_text(dir.path(), "big-lines.txt", &format!("{line1}{line2}"));
    let output = read_ok(run(&executor, read_call("big-lines.txt", None, None)));
    assert!(output.truncated);
    assert_eq!(output.content, line1);
    assert_eq!(output.start_line, 1);
    assert_eq!(output.end_line, 1);
    assert_eq!(output.total_lines, 2);

    let giant = "é".repeat(700_000);
    write_text(dir.path(), "giant.txt", &giant);
    let output = read_ok(run(&executor, read_call("giant.txt", Some(1), Some(10))));
    assert!(output.truncated);
    assert_eq!(output.content.len(), 1_048_576);
    assert!(output.content.chars().all(|ch| ch == 'é'));
    assert_eq!(output.start_line, 1);
    assert_eq!(output.end_line, 1);
    assert_eq!(output.total_lines, 1);
    assert_eq!(output.sha256, Sha256Digest::from_bytes(giant.as_bytes()));

    let three_byte = format!("{}\nsecond\n", "€".repeat(400_000));
    write_text(dir.path(), "giant-three.txt", &three_byte);
    let output = read_ok(run(&executor, read_call("giant-three.txt", None, None)));
    assert!(output.truncated);
    assert_eq!(output.content.len(), 1_048_575);
    assert!(output.content.chars().all(|ch| ch == '€'));
    assert_eq!(output.end_line, 1);
    assert_eq!(output.total_lines, 2);
}

#[test]
fn read_reports_missing_and_directory_paths() {
    let (dir, executor) = workspace();
    let error = run(&executor, read_call("missing.txt", None, None)).unwrap_err();
    assert!(matches!(error, ToolError::Io { .. }));
    fs::create_dir_all(dir.path().join("subdir")).unwrap();
    let error = run(&executor, read_call("subdir", None, None)).unwrap_err();
    assert!(matches!(error, ToolError::Io { .. }));
}

#[test]
fn list_sorts_includes_hidden_and_reports_kinds_and_sizes() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "b.txt", "hello");
    write_text(dir.path(), ".hidden", "hi");
    write_text(dir.path(), "adir/inner.txt", "x");
    symlink("b.txt", dir.path().join("link")).unwrap();
    let output = list_ok(run(&executor, list_call(None)));
    let names: Vec<&str> = output
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, [".hidden", "adir", "b.txt", "link"]);
    assert_eq!(output.entries[0].kind, FsEntryKind::File);
    assert_eq!(output.entries[0].size, Some(2));
    assert_eq!(output.entries[1].kind, FsEntryKind::Dir);
    assert_eq!(output.entries[1].size, None);
    assert_eq!(output.entries[2].kind, FsEntryKind::File);
    assert_eq!(output.entries[2].size, Some(5));
    assert_eq!(output.entries[3].kind, FsEntryKind::Symlink);
    assert_eq!(output.entries[3].size, None);

    let sub = list_ok(run(&executor, list_call(Some("adir"))));
    assert_eq!(sub.entries.len(), 1);
    assert_eq!(sub.entries[0].name, "inner.txt");

    let error = run(&executor, list_call(Some("b.txt"))).unwrap_err();
    assert!(matches!(error, ToolError::Io { .. }));
}

#[test]
fn glob_default_honors_gitignore_negation_dotfiles_and_prunes_git() {
    let (dir, executor) = workspace();
    setup_ignore_fixture(dir.path());
    let output = glob_ok(run(&executor, glob_call("**/*", None, None)));
    assert!(!output.truncated);
    assert_eq!(
        output.paths,
        [
            ".github/workflows/ci.yml",
            ".gitignore",
            ".hidden",
            "binary.bin",
            "invalid-utf8.txt",
            "logs/important.log",
            "nested/.gitignore",
            "nested/keep.rs",
            "root.rs",
            "src/main.rs"
        ]
    );

    let output = glob_ok(run(&executor, glob_call("**/*", None, Some(true))));
    assert!(!output.truncated);
    assert_eq!(
        output.paths,
        [
            ".github/workflows/ci.yml",
            ".gitignore",
            ".hidden",
            "binary.bin",
            "invalid-utf8.txt",
            "logs/app.log",
            "logs/important.log",
            "nested/.gitignore",
            "nested/generated/x.rs",
            "nested/keep.rs",
            "root.rs",
            "src/main.rs",
            "target/debug/app.txt"
        ]
    );

    let output = glob_ok(run(&executor, glob_call("**/*.rs", Some("nested"), None)));
    assert_eq!(output.paths, ["nested/keep.rs"]);

    let output = glob_ok(run(&executor, glob_call("*.rs", None, None)));
    assert_eq!(output.paths, ["root.rs"]);

    let output = glob_ok(run(&executor, glob_call("**/*", Some(".git"), None)));
    assert!(output.paths.is_empty());
    assert!(!output.truncated);

    let output = glob_ok(run(&executor, glob_call("**/*", Some(".git"), Some(true))));
    assert!(output.paths.is_empty());

    let message = validation_message(run(&executor, glob_call("[", None, None)));
    assert!(message.contains("invalid glob"), "message: {message}");
    let error = run(&executor, glob_call("**/*", Some("root.rs"), None)).unwrap_err();
    assert!(matches!(error, ToolError::Io { .. }));
}

#[test]
fn glob_honors_gitignore_without_a_git_directory() {
    let (dir, executor) = workspace();
    write_text(dir.path(), ".gitignore", "ignored.txt\n");
    write_text(dir.path(), "ignored.txt", "ignored\n");
    write_text(dir.path(), "kept.txt", "kept\n");
    let output = glob_ok(run(&executor, glob_call("**/*", None, None)));
    assert_eq!(output.paths, [".gitignore", "kept.txt"]);
}

#[test]
fn glob_and_grep_only_honor_gitignore_files() {
    let (dir, executor) = workspace();
    write_text(dir.path(), ".ignore", "ignored-by-dotignore.txt\n");
    write_text(dir.path(), ".git/info/exclude", "excluded-by-info.txt\n");
    write_text(dir.path(), "ignored-by-dotignore.txt", "needle dotignore\n");
    write_text(dir.path(), "excluded-by-info.txt", "needle info\n");
    let output = glob_ok(run(&executor, glob_call("**/*", None, None)));
    assert_eq!(
        output.paths,
        [
            ".ignore",
            "excluded-by-info.txt",
            "ignored-by-dotignore.txt"
        ]
    );
    let output = grep_ok(run(&executor, grep_call("needle", None, None, None, None)));
    let paths: Vec<&str> = output
        .matches
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(paths, ["excluded-by-info.txt", "ignored-by-dotignore.txt"]);
}

#[test]
fn glob_cap_counts_only_non_ignored_results() {
    let (dir, executor) = workspace();
    write_text(dir.path(), ".gitignore", "aaa_ignored/\n");
    let ignored = dir.path().join("aaa_ignored");
    fs::create_dir_all(&ignored).unwrap();
    for index in 0..1200 {
        fs::write(ignored.join(format!("ignored-{index:04}.txt")), "x").unwrap();
    }
    let kept = dir.path().join("zzz");
    fs::create_dir_all(&kept).unwrap();
    for index in 0..1000 {
        fs::write(kept.join(format!("file-{index:04}.txt")), "x").unwrap();
    }
    let output = glob_ok(run(&executor, glob_call("**/*.txt", None, None)));
    assert_eq!(output.paths.len(), 1000);
    assert!(!output.truncated);
    assert!(output.paths.iter().all(|path| path.starts_with("zzz/")));
    assert_eq!(
        output.paths.first().map(String::as_str),
        Some("zzz/file-0000.txt")
    );
    assert_eq!(
        output.paths.last().map(String::as_str),
        Some("zzz/file-0999.txt")
    );

    fs::write(kept.join("file-1000.txt"), "x").unwrap();
    let output = glob_ok(run(&executor, glob_call("**/*.txt", None, None)));
    assert_eq!(output.paths.len(), 1000);
    assert!(output.truncated);
    assert!(output.paths.iter().all(|path| path.starts_with("zzz/")));
}

#[test]
fn grep_default_honors_gitignore_dotfiles_and_skips_binary() {
    let (dir, executor) = workspace();
    setup_ignore_fixture(dir.path());
    let output = grep_ok(run(&executor, grep_call("needle", None, None, None, None)));
    assert!(!output.truncated);
    let matches: Vec<(&str, u64, &str)> = output
        .matches
        .iter()
        .map(|entry| (entry.path.as_str(), entry.line, entry.text.as_str()))
        .collect();
    assert_eq!(
        matches,
        [
            (".github/workflows/ci.yml", 2, "needle"),
            (".hidden", 1, "needle hidden"),
            ("logs/important.log", 1, "needle important"),
            ("nested/keep.rs", 1, "needle nested"),
            ("root.rs", 1, "needle root"),
            ("src/main.rs", 2, "    // needle")
        ]
    );

    let output = grep_ok(run(
        &executor,
        grep_call("needle", None, None, None, Some(true)),
    ));
    let paths: Vec<&str> = output
        .matches
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert!(paths.contains(&"logs/app.log"));
    assert!(paths.contains(&"nested/generated/x.rs"));
    assert!(paths.contains(&"target/debug/app.txt"));
    assert!(paths.iter().all(|path| !path.starts_with(".git/")));
    assert!(
        paths
            .iter()
            .all(|path| *path != "binary.bin" && *path != "invalid-utf8.txt")
    );

    let output = grep_ok(run(
        &executor,
        grep_call("needle", None, Some("*.rs"), None, None),
    ));
    let paths: Vec<&str> = output
        .matches
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(paths, ["nested/keep.rs", "root.rs", "src/main.rs"]);

    let output = grep_ok(run(
        &executor,
        grep_call("needle", None, Some("src/*.rs"), None, None),
    ));
    let paths: Vec<&str> = output
        .matches
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(paths, ["src/main.rs"]);

    let output = grep_ok(run(
        &executor,
        grep_call("needle", Some("nested"), None, None, None),
    ));
    let paths: Vec<&str> = output
        .matches
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(paths, ["nested/keep.rs"]);

    let output = grep_ok(run(
        &executor,
        grep_call("needle", Some("src/main.rs"), None, None, None),
    ));
    assert_eq!(output.matches.len(), 1);
    assert_eq!(output.matches[0].line, 2);

    let absolute = dir.path().join("root.rs").to_string_lossy().into_owned();
    let output = grep_ok(run(
        &executor,
        grep_call("needle", Some(&absolute), None, None, None),
    ));
    assert_eq!(output.matches.len(), 1);
    assert_eq!(output.matches[0].path, "root.rs");

    let output = grep_ok(run(
        &executor,
        grep_call("needle", Some(".git"), None, None, None),
    ));
    assert!(output.matches.is_empty());

    let output = grep_ok(run(
        &executor,
        grep_call("needle", Some("target/debug/app.txt"), None, None, None),
    ));
    assert!(output.matches.is_empty());
    let output = grep_ok(run(
        &executor,
        grep_call(
            "needle",
            Some("target/debug/app.txt"),
            None,
            None,
            Some(true),
        ),
    ));
    assert_eq!(output.matches.len(), 1);

    let message = validation_message(run(&executor, grep_call("(", None, None, None, None)));
    assert!(message.contains("regular expression"), "message: {message}");
    let message = validation_message(run(
        &executor,
        grep_call("needle", None, None, Some(0), None),
    ));
    assert!(message.contains("limit"), "message: {message}");
}

#[test]
fn grep_caps_matches_and_reports_truncation() {
    let (dir, executor) = workspace();
    let content: String = (0..205).map(|index| format!("hit {index}\n")).collect();
    write_text(dir.path(), "many.txt", &content);
    let output = grep_ok(run(
        &executor,
        grep_call("^hit ", Some("many.txt"), None, None, None),
    ));
    assert_eq!(output.matches.len(), 200);
    assert!(output.truncated);
    assert_eq!(output.matches[0].line, 1);
    assert_eq!(output.matches[199].line, 200);

    let output = grep_ok(run(
        &executor,
        grep_call("^hit ", Some("many.txt"), None, Some(2), None),
    ));
    assert_eq!(output.matches.len(), 2);
    assert!(output.truncated);

    let output = grep_ok(run(
        &executor,
        grep_call("^hit ", Some("many.txt"), None, Some(1000), None),
    ));
    assert_eq!(output.matches.len(), 200);
    assert!(output.truncated);

    let output = grep_ok(run(
        &executor,
        grep_call("^hit 20[0-4]$", Some("many.txt"), None, Some(5), None),
    ));
    assert_eq!(output.matches.len(), 5);
    assert!(!output.truncated);
}

#[test]
fn grep_cap_counts_only_non_ignored_results() {
    let (dir, executor) = workspace();
    write_text(dir.path(), ".gitignore", "aaa_ignored/\n");
    write_text(dir.path(), "aaa_ignored/many.txt", &"hit\n".repeat(250));
    write_text(dir.path(), "zzz/one.txt", "hit\nhit\nhit\n");
    let output = grep_ok(run(&executor, grep_call("^hit$", None, None, None, None)));
    assert_eq!(output.matches.len(), 3);
    assert!(!output.truncated);
    assert!(
        output
            .matches
            .iter()
            .all(|entry| entry.path == "zzz/one.txt"),
        "matches: {:?}",
        output.matches
    );

    let output = grep_ok(run(
        &executor,
        grep_call("^hit$", None, None, None, Some(true)),
    ));
    assert_eq!(output.matches.len(), 200);
    assert!(output.truncated);
    assert!(
        output
            .matches
            .iter()
            .all(|entry| entry.path == "aaa_ignored/many.txt")
    );
}

#[test]
fn grep_strips_cr_and_skips_binary_and_invalid_utf8() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "crlf.txt", "first\r\nneedle here\r\n");
    write_bytes(dir.path(), "binary.bin", b"needle\0");
    write_bytes(dir.path(), "bad-utf8.txt", b"needle \xff");
    let output = grep_ok(run(&executor, grep_call("needle", None, None, None, None)));
    assert_eq!(output.matches.len(), 1);
    assert_eq!(output.matches[0].path, "crlf.txt");
    assert_eq!(output.matches[0].line, 2);
    assert_eq!(output.matches[0].text, "needle here");
}

#[test]
fn write_creates_parents_atomically_and_returns_diff_and_digest() {
    let (dir, executor) = workspace();
    let output = write_ok(run(
        &executor,
        write_call("nested/deep/new.txt", "hello\nworld\n", None),
    ));
    assert!(output.created);
    assert_eq!(output.bytes, 12);
    assert_eq!(output.lines, 2);
    assert_eq!(output.sha256, Sha256Digest::from_bytes(b"hello\nworld\n"));
    let diff = output.diff.as_ref().unwrap();
    assert!(diff.contains("--- a/nested/deep/new.txt"), "diff: {diff}");
    assert!(diff.contains("+++ b/nested/deep/new.txt"), "diff: {diff}");
    assert!(diff.contains("+hello"), "diff: {diff}");
    assert!(diff.contains("+world"), "diff: {diff}");
    assert_eq!(
        read_text(dir.path(), "nested/deep/new.txt"),
        "hello\nworld\n"
    );
    no_temp_files_in(&dir.path().join("nested/deep"));

    let output = write_ok(run(
        &executor,
        write_call("nested/deep/new.txt", "bye\n", None),
    ));
    assert!(!output.created);
    assert_eq!(output.bytes, 4);
    assert_eq!(output.lines, 1);
    let diff = output.diff.as_ref().unwrap();
    assert!(diff.contains("-hello"), "diff: {diff}");
    assert!(diff.contains("+bye"), "diff: {diff}");
    assert_eq!(read_text(dir.path(), "nested/deep/new.txt"), "bye\n");

    let output = write_ok(run(
        &executor,
        write_call("nested/deep/new.txt", "bye\n", None),
    ));
    assert!(!output.created);
    assert!(output.diff.is_none());

    let output = write_ok(run(&executor, write_call("empty.txt", "", None)));
    assert!(output.created);
    assert_eq!(output.bytes, 0);
    assert_eq!(output.lines, 0);
    assert!(output.diff.is_none());
    assert_eq!(read_text(dir.path(), "empty.txt"), "");
}

#[test]
fn write_preserves_existing_mode_bits() {
    let (dir, executor) = workspace();
    let script = dir.path().join("run.sh");
    write_text(dir.path(), "run.sh", "#!/bin/sh\necho old\n");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    write_ok(run(
        &executor,
        write_call("run.sh", "#!/bin/sh\necho new\n", None),
    ));
    assert_eq!(
        fs::metadata(&script).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(read_text(dir.path(), "run.sh"), "#!/bin/sh\necho new\n");

    let private = dir.path().join("private.txt");
    write_text(dir.path(), "private.txt", "old");
    fs::set_permissions(&private, fs::Permissions::from_mode(0o640)).unwrap();
    write_ok(run(&executor, write_call("private.txt", "new", None)));
    assert_eq!(
        fs::metadata(&private).unwrap().permissions().mode() & 0o777,
        0o640
    );

    write_ok(run(&executor, write_call("fresh.txt", "new", None)));
    let mode = fs::metadata(dir.path().join("fresh.txt"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode & 0o111, 0, "new files must not be executable");
    assert_eq!(mode & 0o600, 0o600, "new files must be owner read/write");
}

#[test]
fn write_and_edit_enforce_expected_sha256() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "locked.txt", "v1\n");
    let good = Sha256Digest::from_bytes(b"v1\n");
    let output = write_ok(run(&executor, write_call("locked.txt", "v2\n", Some(good))));
    assert_eq!(output.sha256, Sha256Digest::from_bytes(b"v2\n"));
    assert_eq!(read_text(dir.path(), "locked.txt"), "v2\n");

    let message = validation_message(run(&executor, write_call("locked.txt", "v3\n", Some(good))));
    assert!(
        message.contains("expected_sha256 mismatch"),
        "message: {message}"
    );
    assert!(message.contains(&good.to_hex()), "message: {message}");
    assert_eq!(read_text(dir.path(), "locked.txt"), "v2\n");

    let message = validation_message(run(
        &executor,
        write_call("missing.txt", "x", Some(Sha256Digest::from_bytes(b"x"))),
    ));
    assert!(message.contains("does not exist"), "message: {message}");
    assert!(!dir.path().join("missing.txt").exists());

    let current = Sha256Digest::from_bytes(b"v2\n");
    let output = edit_ok(run(
        &executor,
        edit_call_single("locked.txt", "v2", "v3", None, Some(current)),
    ));
    assert_eq!(output.replacements, 1);
    assert_eq!(read_text(dir.path(), "locked.txt"), "v3\n");

    let message = validation_message(run(
        &executor,
        edit_call_single("locked.txt", "v3", "v4", None, Some(current)),
    ));
    assert!(
        message.contains("expected_sha256 mismatch"),
        "message: {message}"
    );
    assert_eq!(read_text(dir.path(), "locked.txt"), "v3\n");
}

#[test]
fn writes_and_edits_deny_git_internals_credentials_and_symlink_escapes() {
    let (dir, executor) = workspace_with_protected(&["credentials.toml"]);
    write_text(dir.path(), "credentials.toml", "secret-token\n");
    write_text(dir.path(), ".git/config", "[core]\n");
    write_text(dir.path(), "ok.txt", "ok\n");
    fs::hard_link(
        dir.path().join("credentials.toml"),
        dir.path().join("hardlink.txt"),
    )
    .unwrap();

    for call in [
        read_call("credentials.toml", None, None),
        write_call("credentials.toml", "x", None),
        edit_call_single("credentials.toml", "secret", "x", None, None),
        read_call("hardlink.txt", None, None),
        write_call("hardlink.txt", "x", None),
        edit_call_single("hardlink.txt", "secret", "x", None, None),
    ] {
        let error = run(&executor, call).unwrap_err();
        match error {
            ToolError::PermissionDenied { reason, .. } => {
                assert!(reason.contains("credentials"), "reason: {reason}");
            }
            other => panic!("expected credentials denial, got {other:?}"),
        }
    }
    assert_eq!(read_text(dir.path(), "credentials.toml"), "secret-token\n");

    let listing = list_ok(run(&executor, list_call(None)));
    let names: Vec<&str> = listing
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert!(!names.contains(&"credentials.toml"));
    assert!(!names.contains(&"hardlink.txt"));
    let glob = glob_ok(run(&executor, glob_call("**/*", None, None)));
    assert!(glob.paths.iter().all(|path| !path.contains("credentials")));
    assert!(glob.paths.iter().all(|path| !path.contains("hardlink")));
    let grep = grep_ok(run(
        &executor,
        grep_call("secret-token", None, None, None, None),
    ));
    assert!(grep.matches.is_empty());

    for call in [
        write_call(".git/config", "x", None),
        edit_call_single(".git/config", "[core]", "x", None, None),
        write_call(".git/new-dir/file.txt", "x", None),
    ] {
        let error = run(&executor, call).unwrap_err();
        match error {
            ToolError::PermissionDenied { reason, .. } => {
                assert!(reason.contains(".git"), "reason: {reason}");
            }
            other => panic!("expected .git denial, got {other:?}"),
        }
    }
    let output = read_ok(run(&executor, read_call(".git/config", None, None)));
    assert_eq!(output.content, "[core]\n");
    let git_listing = list_ok(run(&executor, list_call(Some(".git"))));
    assert_eq!(git_listing.entries.len(), 1);
    assert_eq!(git_listing.entries[0].name, "config");
    symlink(".git/config", dir.path().join("gitlink.txt")).unwrap();
    let error = run(&executor, write_call("gitlink.txt", "x", None)).unwrap_err();
    assert!(matches!(error, ToolError::PermissionDenied { .. }));
    assert_eq!(read_text(dir.path(), ".git/config"), "[core]\n");

    let outside = tempfile::tempdir().unwrap();
    write_text(outside.path(), "outside.txt", "outside secret\n");
    write_text(outside.path(), "outdir/inside.txt", "outside dir\n");
    symlink(
        outside.path().join("outside.txt"),
        dir.path().join("escape.txt"),
    )
    .unwrap();
    symlink(outside.path().join("outdir"), dir.path().join("linkdir")).unwrap();
    for call in [
        read_call("escape.txt", None, None),
        write_call("escape.txt", "x", None),
        edit_call_single("escape.txt", "outside", "x", None, None),
        write_call("linkdir/new.txt", "x", None),
    ] {
        let error = run(&executor, call).unwrap_err();
        assert!(
            matches!(error, ToolError::PathEscape { .. }),
            "got {error:?}"
        );
    }
    let grep = grep_ok(run(&executor, grep_call("outside", None, None, None, None)));
    assert!(grep.matches.is_empty());
    let glob = glob_ok(run(&executor, glob_call("**/*", None, None)));
    assert!(glob.paths.iter().all(|path| !path.starts_with("linkdir/")));
    assert!(!outside.path().join("outdir/new.txt").exists());

    let output = read_ok(run(&executor, read_call("src/../ok.txt", None, None)));
    assert_eq!(output.content, "ok\n");
}

#[test]
fn edit_single_replacement_reports_diff_and_first_changed_line() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "lines.txt", "line1\nline2\nline3\n");
    let output = edit_ok(run(
        &executor,
        edit_call_single("lines.txt", "line2", "LINE2", None, None),
    ));
    assert_eq!(output.replacements, 1);
    assert_eq!(output.first_changed_line, Some(2));
    assert_eq!(
        output.sha256,
        Sha256Digest::from_bytes(b"line1\nLINE2\nline3\n")
    );
    assert!(
        output.diff.contains("--- a/lines.txt"),
        "diff: {}",
        output.diff
    );
    assert!(
        output.diff.contains("+++ b/lines.txt"),
        "diff: {}",
        output.diff
    );
    assert!(output.diff.contains("-line2"), "diff: {}", output.diff);
    assert!(output.diff.contains("+LINE2"), "diff: {}", output.diff);
    assert_eq!(read_text(dir.path(), "lines.txt"), "line1\nLINE2\nline3\n");
    no_temp_files_in(dir.path());

    write_text(dir.path(), "repeat.txt", "a\na\na\n");
    let output = edit_ok(run(
        &executor,
        edit_call_single("repeat.txt", "a", "b", Some(true), None),
    ));
    assert_eq!(output.replacements, 3);
    assert_eq!(output.first_changed_line, Some(1));
    assert_eq!(read_text(dir.path(), "repeat.txt"), "b\nb\nb\n");

    write_text(dir.path(), "append.txt", "line1\nline2\nline3\n");
    let output = edit_ok(run(
        &executor,
        edit_call_single("append.txt", "line3\n", "line3\nline4\n", None, None),
    ));
    assert_eq!(output.replacements, 1);
    assert_eq!(output.first_changed_line, Some(4));
    assert_eq!(
        read_text(dir.path(), "append.txt"),
        "line1\nline2\nline3\nline4\n"
    );
}

#[test]
fn edit_rejects_empty_noop_and_invalid_argument_shapes() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "file.txt", "one\ntwo\n");
    let before = read_text(dir.path(), "file.txt");

    let message = validation_message(run(
        &executor,
        edit_call_single("file.txt", "", "x", None, None),
    ));
    assert!(message.contains("must not be empty"), "message: {message}");

    let message = validation_message(run(
        &executor,
        edit_call_single("file.txt", "one", "one", None, None),
    ));
    assert!(message.contains("no-op"), "message: {message}");

    let message = validation_message(run(
        &executor,
        edit_call_batch("file.txt", Vec::new(), None),
    ));
    assert!(message.contains("at least one hunk"), "message: {message}");

    let mixed = HostToolCall::FsEdit(FsEditArgs {
        path: "file.txt".to_owned(),
        old_string: Some("one".to_owned()),
        new_string: Some("ONE".to_owned()),
        replace_all: None,
        edits: Some(vec![hunk("two", "TWO", None)]),
        expected_sha256: None,
    });
    let message = validation_message(run(&executor, mixed));
    assert!(message.contains("not both"), "message: {message}");

    let missing_new = HostToolCall::FsEdit(FsEditArgs {
        path: "file.txt".to_owned(),
        old_string: Some("one".to_owned()),
        new_string: None,
        replace_all: None,
        edits: None,
        expected_sha256: None,
    });
    let message = validation_message(run(&executor, missing_new));
    assert!(message.contains("required"), "message: {message}");

    let message = validation_message(run(
        &executor,
        edit_call_batch(
            "file.txt",
            vec![hunk("one", "ONE", None), hunk("two", "two", None)],
            None,
        ),
    ));
    assert!(message.contains("edits[1]"), "message: {message}");
    assert!(message.contains("no-op"), "message: {message}");

    let message = validation_message(run(
        &executor,
        edit_call_batch(
            "file.txt",
            vec![hunk("one", "ONE", None), hunk("", "X", None)],
            None,
        ),
    ));
    assert!(message.contains("edits[1]"), "message: {message}");
    assert!(message.contains("must not be empty"), "message: {message}");

    assert_eq!(read_text(dir.path(), "file.txt"), before);
}

#[test]
fn edit_multi_match_reports_exact_line_numbers() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "dups.txt", "a\nx\nb\nx\nc\nx\n");
    let before = read_text(dir.path(), "dups.txt");
    let message = validation_message(run(
        &executor,
        edit_call_single("dups.txt", "x", "y", None, None),
    ));
    assert!(
        message.contains("3 times at lines 2, 4, 6"),
        "message: {message}"
    );
    assert_eq!(read_text(dir.path(), "dups.txt"), before);

    let output = edit_ok(run(
        &executor,
        edit_call_single("dups.txt", "x", "y", Some(true), None),
    ));
    assert_eq!(output.replacements, 3);
    assert_eq!(read_text(dir.path(), "dups.txt"), "a\ny\nb\ny\nc\ny\n");

    let before = read_text(dir.path(), "dups.txt");
    let message = validation_message(run(
        &executor,
        edit_call_batch(
            "dups.txt",
            vec![hunk("a", "A", None), hunk("y", "z", None)],
            None,
        ),
    ));
    assert!(message.contains("edits[1]"), "message: {message}");
    assert!(message.contains("lines 2, 4, 6"), "message: {message}");
    assert_eq!(read_text(dir.path(), "dups.txt"), before);
}

#[test]
fn edit_zero_match_reports_crlf_and_whitespace_near_misses() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "crlf.txt", "alpha\r\nbeta\r\ngamma\r\n");
    let before = read_text(dir.path(), "crlf.txt");
    let message = validation_message(run(
        &executor,
        edit_call_single("crlf.txt", "beta\ngamma", "X", None, None),
    ));
    assert!(message.contains("CRLF line endings"), "message: {message}");
    assert!(message.contains("line 2"), "message: {message}");
    assert!(message.contains("2: beta"), "message: {message}");
    assert!(message.contains("3: gamma"), "message: {message}");
    assert_eq!(read_text(dir.path(), "crlf.txt"), before);

    write_text(dir.path(), "lf.txt", "alpha\nbeta\ngamma\n");
    let message = validation_message(run(
        &executor,
        edit_call_single("lf.txt", "beta\r\ngamma", "X", None, None),
    ));
    assert!(message.contains("LF line endings"), "message: {message}");
    assert!(message.contains("line 2"), "message: {message}");

    write_text(dir.path(), "ws.txt", "fn main() {\n    let x = 1;\n}\n");
    let before = read_text(dir.path(), "ws.txt");
    let message = validation_message(run(
        &executor,
        edit_call_single("ws.txt", "fn main() {\n  let x = 1;\n}", "X", None, None),
    ));
    assert!(message.contains("whitespace"), "message: {message}");
    assert!(message.contains("line 1"), "message: {message}");
    assert!(message.contains("2:     let x = 1;"), "message: {message}");
    assert_eq!(read_text(dir.path(), "ws.txt"), before);

    let message = validation_message(run(
        &executor,
        edit_call_single("ws.txt", "nowhere", "X", None, None),
    ));
    assert!(
        message.contains("not found in ws.txt"),
        "message: {message}"
    );
    assert!(!message.contains("near-match"), "message: {message}");
    assert_eq!(read_text(dir.path(), "ws.txt"), before);
}

#[test]
fn edit_applies_atomic_multi_hunk_batch_and_rolls_back_failures() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "multi.txt", "one\ntwo\nthree\nfour\n");
    let output = edit_ok(run(
        &executor,
        edit_call_batch(
            "multi.txt",
            vec![
                hunk("one", "ONE", None),
                hunk("three", "THREE", None),
                hunk("two", "TWO", None),
            ],
            None,
        ),
    ));
    assert_eq!(output.replacements, 3);
    assert_eq!(output.first_changed_line, Some(1));
    assert!(output.diff.contains("-one"), "diff: {}", output.diff);
    assert!(output.diff.contains("+ONE"), "diff: {}", output.diff);
    assert!(output.diff.contains("-three"), "diff: {}", output.diff);
    assert!(output.diff.contains("+THREE"), "diff: {}", output.diff);
    assert_eq!(
        read_text(dir.path(), "multi.txt"),
        "ONE\nTWO\nTHREE\nfour\n"
    );
    no_temp_files_in(dir.path());

    write_text(dir.path(), "seq.txt", "a\n");
    let output = edit_ok(run(
        &executor,
        edit_call_batch(
            "seq.txt",
            vec![hunk("a", "b", None), hunk("b", "c", None)],
            None,
        ),
    ));
    assert_eq!(output.replacements, 2);
    assert_eq!(read_text(dir.path(), "seq.txt"), "c\n");

    write_text(dir.path(), "rep.txt", "x x x\ny\n");
    let output = edit_ok(run(
        &executor,
        edit_call_batch(
            "rep.txt",
            vec![hunk("x", "X", Some(true)), hunk("y", "Y", None)],
            None,
        ),
    ));
    assert_eq!(output.replacements, 4);
    assert_eq!(read_text(dir.path(), "rep.txt"), "X X X\nY\n");

    write_text(dir.path(), "rollback.txt", "one\ntwo\n");
    let before = read_text(dir.path(), "rollback.txt");
    let message = validation_message(run(
        &executor,
        edit_call_batch(
            "rollback.txt",
            vec![hunk("one", "ONE", None), hunk("absent", "X", None)],
            None,
        ),
    ));
    assert!(message.contains("edits[1]"), "message: {message}");
    assert!(message.contains("not found"), "message: {message}");
    assert_eq!(read_text(dir.path(), "rollback.txt"), before);
    no_temp_files_in(dir.path());
}

#[test]
fn edit_rejects_binary_invalid_utf8_missing_and_preserves_mode() {
    let (dir, executor) = workspace();
    write_bytes(dir.path(), "binary.bin", b"bin\0ary");
    let error = run(
        &executor,
        edit_call_single("binary.bin", "bin", "BIN", None, None),
    )
    .unwrap_err();
    assert_eq!(not_text_reason(Err(error)), NotTextReason::Binary);

    write_bytes(dir.path(), "bad-utf8.txt", b"\xffneedle");
    let error = run(
        &executor,
        edit_call_single("bad-utf8.txt", "needle", "x", None, None),
    )
    .unwrap_err();
    assert_eq!(not_text_reason(Err(error)), NotTextReason::InvalidUtf8);

    let error = run(
        &executor,
        edit_call_single("missing.txt", "a", "b", None, None),
    )
    .unwrap_err();
    assert!(matches!(error, ToolError::Io { .. }));
    fs::create_dir_all(dir.path().join("adir")).unwrap();
    let error = run(&executor, edit_call_single("adir", "a", "b", None, None)).unwrap_err();
    assert!(matches!(error, ToolError::Io { .. }));

    let script = dir.path().join("run.sh");
    write_text(dir.path(), "run.sh", "#!/bin/sh\necho old\n");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    edit_ok(run(
        &executor,
        edit_call_single("run.sh", "old", "new", None, None),
    ));
    assert_eq!(
        fs::metadata(&script).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(read_text(dir.path(), "run.sh"), "#!/bin/sh\necho new\n");
}

#[test]
fn cancelled_token_returns_cancelled_without_side_effects() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "a.txt", "hello\n");
    let cancel = CancelToken::new();
    cancel.cancel();
    let ctx = context(&executor);
    for call in [
        read_call("a.txt", None, None),
        list_call(None),
        glob_call("**/*", None, None),
        grep_call("hello", None, None, None, None),
        write_call("a.txt", "changed", None),
        edit_call_single("a.txt", "hello", "bye", None, None),
    ] {
        let error = executor.execute(&ctx, call, &cancel).unwrap_err();
        assert!(matches!(error, ToolError::Cancelled), "got {error:?}");
    }
    assert_eq!(read_text(dir.path(), "a.txt"), "hello\n");
}

#[test]
fn cancellation_during_grep_stops_between_chunks() {
    let (dir, executor) = workspace();
    let total_chunks = 8;
    let fixture = "direct-stop-fixture.txt";
    write_bytes(
        dir.path(),
        fixture,
        &vec![b'a'; STREAM_CHUNK_BYTES * total_chunks],
    );
    let probe = super::test_hooks::install(fixture, 1);
    let cancel = CancelToken::new();
    let thread_cancel = cancel.clone();
    let thread_executor = executor.clone();
    let ctx = context(&executor);
    let handle = std::thread::spawn(move || {
        thread_executor.execute(
            &ctx,
            grep_call("needle", Some(fixture), None, None, None),
            &thread_cancel,
        )
    });
    assert!(
        probe.wait_reached_for(Duration::from_secs(5)),
        "grep never reached the first chunk checkpoint"
    );
    assert_eq!(probe.chunks(), 1);
    assert_eq!(probe.files(), 1);
    assert_eq!(probe.active(), 1);
    let cancelled_at = Instant::now();
    cancel.cancel();
    probe.release();
    let result = handle.join().unwrap();
    let cancel_latency = cancelled_at.elapsed();
    assert!(
        matches!(result, Err(ToolError::Cancelled)),
        "expected cancellation, got {result:?}"
    );
    assert_eq!(
        probe.chunks(),
        1,
        "scan must stop after the checkpoint chunk, not read the remaining {}",
        total_chunks - 1
    );
    assert_eq!(probe.files(), 1, "no other file is entered after cancel");
    assert_eq!(probe.active(), 0, "scan task exited");
    assert!(
        cancel_latency < Duration::from_secs(1),
        "cancellation took {cancel_latency:?}"
    );
}

#[test]
fn execute_rejects_non_filesystem_tool_calls() {
    let (dir, executor) = workspace();
    let error = run(
        &executor,
        HostToolCall::ContextStats(ContextStatsArgs::default()),
    )
    .unwrap_err();
    assert!(matches!(error, ToolError::Validation { .. }));
    let error = run(
        &executor,
        HostToolCall::ShellExec(harutal_core::tools::ShellExecArgs {
            command: "true".to_owned(),
            cwd: None,
            timeout_ms: None,
        }),
    )
    .unwrap_err();
    assert!(matches!(error, ToolError::Validation { .. }));
    assert!(dir.path().exists());
}

#[test]
fn outside_workspace_paths_are_handled_after_policy_gate() {
    let (_dir, executor) = workspace();
    let outside = tempfile::tempdir().unwrap();
    write_text(outside.path(), "existing.txt", "old\n");
    let target = outside.path().join("existing.txt");
    let target_text = target.to_string_lossy().into_owned();
    let output = read_ok(run(&executor, read_call(&target_text, None, None)));
    assert_eq!(output.content, "old\n");
    let output = write_ok(run(&executor, write_call(&target_text, "new\n", None)));
    assert!(!output.created);
    assert_eq!(read_text(outside.path(), "existing.txt"), "new\n");

    let missing = outside.path().join("missing-dir").join("file.txt");
    let missing_text = missing.to_string_lossy().into_owned();
    let error = run(&executor, write_call(&missing_text, "x", None)).unwrap_err();
    assert!(matches!(error, ToolError::Io { .. }));
    assert!(!outside.path().join("missing-dir").exists());
}

#[test]
fn descriptors_generate_deterministic_sdk_source() {
    let list = descriptors();
    let sdk = harutal_runtime::sdk::generate_sdk(&list);
    for expected in [
        "# tools.fs.read:",
        "async def read(*, path: str, offset: int | None = None, limit: int | None = None, end_line: int | None = None, force: bool | None = None) -> FsReadResult: ...",
        "# tools.fs.list:",
        "async def list(*, path: str | None = None) -> FsListResult: ...",
        "# tools.fs.glob:",
        "async def glob(*, pattern: str, path: str | None = None, include_ignored: bool | None = None) -> FsGlobResult: ...",
        "# tools.fs.grep:",
        "async def grep(*, pattern: str, path: str | None = None, paths: list[str] | None = None, glob: str | None = None, limit: int | None = None, include_ignored: bool | None = None, before_context: int | None = None, after_context: int | None = None) -> FsGrepResult: ...",
        "# tools.fs.write:",
        "async def write(*, path: str, content: str, expected_sha256: str | None = None) -> FsWriteResult: ...",
        "# tools.fs.edit:",
        "async def edit(*, path: str, old_string: str | None = None, new_string: str | None = None, replace_all: bool | None = None, edits: list[FsEditHunk] | None = None, expected_sha256: str | None = None) -> FsEditResult: ...",
        "class FsReadResult(TypedDict):",
        "class FsListResult(TypedDict):",
        "class FsListEntry(TypedDict):",
        "class FsGlobResult(TypedDict):",
        "class FsGrepResult(TypedDict):",
        "class FsGrepMatch(TypedDict):",
        "before: NotRequired[list[str] | None]",
        "after: NotRequired[list[str] | None]",
        "class FsWriteResult(TypedDict):",
        "class FsEditResult(TypedDict):",
        "class FsEditHunk(TypedDict):",
    ] {
        assert!(
            sdk.source.contains(expected),
            "SDK missing `{expected}`:\n{}",
            sdk.source
        );
    }
    let again = harutal_runtime::sdk::generate_sdk(&list);
    assert_eq!(sdk.source, again.source);
    assert_eq!(sdk.sha256, again.sha256);
    let mut reversed = list;
    reversed.reverse();
    let reversed_sdk = harutal_runtime::sdk::generate_sdk(&reversed);
    assert_eq!(sdk.sha256, reversed_sdk.sha256);
}

#[test]
fn read_streams_large_files_with_exact_metadata_and_digest() {
    let (dir, executor) = workspace();
    let content: String = (0..50_000)
        .map(|index| format!("line {index:05} {}\n", "x".repeat(80)))
        .collect();
    write_text(dir.path(), "large.txt", &content);
    let expected_sha = Sha256Digest::from_bytes(content.as_bytes());
    let output = read_ok(run(
        &executor,
        read_call("large.txt", Some(40_000), Some(5)),
    ));
    let expected_content: String = content
        .lines()
        .skip(39_999)
        .take(5)
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(output.content, expected_content);
    assert_eq!(output.start_line, 40_000);
    assert_eq!(output.end_line, 40_004);
    assert_eq!(output.total_lines, 50_000);
    assert!(!output.truncated);
    assert_eq!(output.sha256, expected_sha);

    let straddle = format!("{}é\n", "a".repeat(STREAM_CHUNK_BYTES - 1));
    write_text(dir.path(), "straddle.txt", &straddle);
    let output = read_ok(run(&executor, read_call("straddle.txt", None, None)));
    assert_eq!(output.content, straddle);
    assert_eq!(output.total_lines, 1);
    assert_eq!(output.sha256, Sha256Digest::from_bytes(straddle.as_bytes()));

    let mut late_invalid = "a\n".repeat(600_000).into_bytes();
    late_invalid.push(0xff);
    write_bytes(dir.path(), "late-invalid.txt", &late_invalid);
    let error = run(&executor, read_call("late-invalid.txt", None, None)).unwrap_err();
    assert_eq!(not_text_reason(Err(error)), NotTextReason::InvalidUtf8);

    let mut late_nul = "a\n".repeat(600_000).into_bytes();
    late_nul.push(0);
    write_bytes(dir.path(), "late-nul.txt", &late_nul);
    let error = run(&executor, read_call("late-nul.txt", None, None)).unwrap_err();
    assert_eq!(not_text_reason(Err(error)), NotTextReason::Binary);
}

#[test]
fn grep_caps_giant_lines_and_rejects_lines_over_one_mib() {
    let (dir, executor) = workspace();
    let mut capped = String::from("needle ");
    capped.push_str(&"a".repeat(FS_GREP_MAX_LINE_BYTES - "needle ".len()));
    capped.push('\n');
    write_text(dir.path(), "capped.txt", &capped);
    let output = grep_ok(run(
        &executor,
        grep_call("needle", Some("capped.txt"), None, None, None),
    ));
    assert_eq!(output.matches.len(), 1);
    assert_eq!(output.matches[0].line, 1);
    assert!(output.matches[0].text.starts_with("needle "));
    assert!(output.matches[0].text.ends_with('…'));
    assert!(output.matches[0].text.len() <= FS_GREP_MATCH_TEXT_MAX_BYTES + '…'.len_utf8());
    assert!(!output.truncated);

    let mut end_match = "a".repeat(FS_GREP_MAX_LINE_BYTES - "needle".len());
    end_match.push_str("needle\n");
    write_text(dir.path(), "end-match.txt", &end_match);
    let output = grep_ok(run(
        &executor,
        grep_call("needle", Some("end-match.txt"), None, None, None),
    ));
    assert_eq!(output.matches.len(), 1);
    assert_eq!(output.matches[0].line, 1);
    assert!(output.matches[0].text.ends_with('…'));

    let mut unicode_line = String::from("needle ");
    unicode_line.push_str(&"é".repeat(3_000));
    unicode_line.push('\n');
    write_text(dir.path(), "unicode.txt", &unicode_line);
    let output = grep_ok(run(
        &executor,
        grep_call("needle", Some("unicode.txt"), None, None, None),
    ));
    assert_eq!(output.matches.len(), 1);
    assert!(output.matches[0].text.ends_with('…'));
    assert!(output.matches[0].text.len() <= FS_GREP_MATCH_TEXT_MAX_BYTES + '…'.len_utf8());

    let mut too_long = String::from("needle ");
    too_long.push_str(&"a".repeat(FS_GREP_MAX_LINE_BYTES));
    too_long.push('\n');
    write_text(dir.path(), "too-long.txt", &too_long);
    let error = run(
        &executor,
        grep_call("needle", Some("too-long.txt"), None, None, None),
    )
    .unwrap_err();
    match error {
        ToolError::Validation { message } => {
            assert!(message.contains("line 1"), "message: {message}");
            assert!(message.contains("exceeds"), "message: {message}");
            assert!(
                message.contains(&FS_GREP_MAX_LINE_BYTES.to_string()),
                "message: {message}"
            );
        }
        other => panic!("expected validation error, got {other:?}"),
    }

    let mut binary_long = vec![b'a'; FS_GREP_MAX_LINE_BYTES + STREAM_CHUNK_BYTES + 16];
    binary_long.push(0);
    write_bytes(dir.path(), "binary-long.txt", &binary_long);
    let output = grep_ok(run(
        &executor,
        grep_call("a", Some("binary-long.txt"), None, None, None),
    ));
    assert!(output.matches.is_empty());
    assert!(!output.truncated);
}

#[test]
fn grep_skips_binary_and_invalid_utf8_files_without_partial_matches() {
    let (dir, executor) = workspace();
    let mut binary = "hit\n".repeat(30_000).into_bytes();
    binary.push(0);
    write_bytes(dir.path(), "a-binary.txt", &binary);
    let mut invalid = "hit\n".repeat(30_000).into_bytes();
    invalid.push(0xff);
    write_bytes(dir.path(), "b-invalid.txt", &invalid);
    write_text(dir.path(), "c-valid.txt", "hit\n");
    let output = grep_ok(run(
        &executor,
        grep_call("^hit$", None, None, Some(200), None),
    ));
    assert_eq!(output.matches.len(), 1);
    assert_eq!(output.matches[0].path, "c-valid.txt");
    assert!(!output.truncated);
}

#[test]
fn write_and_edit_reject_oversized_existing_files_before_reading() {
    let (dir, executor) = workspace();
    let huge = dir.path().join("huge.txt");
    let file = fs::File::create(&huge).unwrap();
    file.set_len(FS_EXISTING_MAX_BYTES + 1).unwrap();
    for call in [
        write_call("huge.txt", "small\n", None),
        edit_call_single("huge.txt", "x", "y", None, None),
    ] {
        match run(&executor, call).unwrap_err() {
            ToolError::Validation { message } => {
                assert!(message.contains("too large"), "message: {message}");
                assert!(
                    message.contains(&FS_EXISTING_MAX_BYTES.to_string()),
                    "message: {message}"
                );
            }
            other => panic!("expected validation error, got {other:?}"),
        }
    }
    assert_eq!(
        fs::metadata(&huge).unwrap().len(),
        FS_EXISTING_MAX_BYTES + 1
    );
    no_temp_files_in(dir.path());
}

#[test]
fn unified_diff_is_bounded_for_write_and_edit() {
    let (dir, executor) = workspace();
    let old_lines: Vec<String> = (0..300)
        .map(|index| format!("old {index:04} {}\n", "a".repeat(4_090)))
        .collect();
    let new_lines: Vec<String> = (0..300)
        .map(|index| format!("new {index:04} {}\n", "b".repeat(4_090)))
        .collect();
    let old = old_lines.concat();
    let new = new_lines.concat();
    write_text(dir.path(), "big.txt", &old);
    let output = write_ok(run(&executor, write_call("big.txt", &new, None)));
    let diff = output.diff.as_ref().unwrap();
    assert!(diff.len() <= FS_DIFF_MAX_BYTES, "diff len {}", diff.len());
    assert!(diff.contains("[diff truncated:"), "diff must be truncated");
    assert!(
        diff.ends_with("bytes omitted]\n"),
        "diff must end with the truncation marker"
    );
    assert_eq!(read_text(dir.path(), "big.txt"), new);

    write_text(dir.path(), "edit-big.txt", &old);
    let old_block = old_lines[..200].concat();
    let new_block = new_lines[..200].concat();
    let output = edit_ok(run(
        &executor,
        edit_call_single("edit-big.txt", &old_block, &new_block, None, None),
    ));
    assert_eq!(output.replacements, 1);
    assert!(
        output.diff.len() <= FS_DIFF_MAX_BYTES,
        "diff len {}",
        output.diff.len()
    );
    assert!(output.diff.contains("[diff truncated:"));
    assert!(output.diff.ends_with("bytes omitted]\n"));
    let expected = format!("{}{}", new_lines[..200].concat(), old_lines[200..].concat());
    assert_eq!(read_text(dir.path(), "edit-big.txt"), expected);
    no_temp_files_in(dir.path());
}
fn read_args_range(
    path: &str,
    offset: Option<u64>,
    limit: Option<u64>,
    end_line: Option<u64>,
) -> FsReadArgs {
    FsReadArgs {
        path: path.to_owned(),
        offset,
        limit,
        end_line,
        force: None,
    }
}

fn grep_args_paths(pattern: &str, paths: Option<Vec<String>>) -> FsGrepArgs {
    FsGrepArgs {
        pattern: pattern.to_owned(),
        path: None,
        paths,
        glob: None,
        limit: None,
        include_ignored: None,
        before_context: None,
        after_context: None,
    }
}

fn opt_lines(lines: &Option<Vec<String>>) -> Option<Vec<&str>> {
    lines
        .as_ref()
        .map(|items| items.iter().map(String::as_str).collect())
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn is_validation(result: &Result<HostToolOutput, ToolError>) -> bool {
    matches!(result, Err(ToolError::Validation { .. }))
}

fn is_escape_or_validation(result: &Result<HostToolOutput, ToolError>) -> bool {
    matches!(
        result,
        Err(ToolError::PathEscape { .. } | ToolError::Validation { .. })
    )
}

#[test]
fn read_end_line_selects_inclusive_ranges() {
    let (dir, executor) = workspace();
    let fixture = "l1\nl2\nl3\nl4\nl5\nl6\n";
    write_text(dir.path(), "six.txt", fixture);
    let digest = Sha256Digest::from_bytes(fixture.as_bytes());

    let output = read_ok(run(
        &executor,
        HostToolCall::FsRead(read_args_range("six.txt", Some(2), None, Some(4))),
    ));
    assert_eq!(output.content, "l2\nl3\nl4\n");
    assert_eq!(output.start_line, 2);
    assert_eq!(output.end_line, 4);
    assert_eq!(output.total_lines, 6);
    assert!(!output.truncated);
    assert_eq!(output.sha256, digest);

    let output = read_ok(run(
        &executor,
        HostToolCall::FsRead(read_args_range("six.txt", None, None, Some(3))),
    ));
    assert_eq!(output.content, "l1\nl2\nl3\n");
    assert_eq!(output.start_line, 1);
    assert_eq!(output.end_line, 3);
    assert_eq!(output.total_lines, 6);
    assert!(!output.truncated);

    let output = read_ok(run(
        &executor,
        HostToolCall::FsRead(read_args_range("six.txt", Some(2), None, Some(2))),
    ));
    assert_eq!(output.content, "l2\n");
    assert_eq!(output.start_line, 2);
    assert_eq!(output.end_line, 2);
    assert_eq!(output.total_lines, 6);
    assert!(!output.truncated);

    let output = read_ok(run(
        &executor,
        HostToolCall::FsRead(read_args_range("six.txt", Some(2), None, Some(u64::MAX))),
    ));
    assert_eq!(output.content, "l2\nl3\nl4\nl5\nl6\n");
    assert_eq!(output.end_line, 6);
    assert_eq!(output.total_lines, 6);
    assert!(!output.truncated);
}

#[test]
fn read_end_line_rejects_conflicts_zero_and_inverted_range() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "six.txt", "l1\nl2\nl3\nl4\nl5\nl6\n");

    for (offset, limit, end_line) in [
        (None, Some(2), Some(3)),
        (Some(1), Some(2), Some(3)),
        (None, Some(1), Some(1)),
        (None, None, Some(0)),
        (Some(4), None, Some(3)),
        (Some(0), None, Some(3)),
        (None, Some(0), None),
    ] {
        let result = run(
            &executor,
            HostToolCall::FsRead(read_args_range("six.txt", offset, limit, end_line)),
        );
        assert!(
            is_validation(&result),
            "expected validation for {offset:?} {limit:?} {end_line:?}"
        );
    }

    let call = HostToolCall::FsRead(read_args_range("six.txt", None, Some(2), Some(3)));
    assert!(matches!(
        validate_fs_tool_args(&call),
        Err(ToolError::Validation { .. })
    ));
}

#[test]
fn read_end_line_clamps_at_eof_and_past_eof() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "five.txt", "l1\nl2\nl3\nl4\nl5\n");

    let output = read_ok(run(
        &executor,
        HostToolCall::FsRead(read_args_range("five.txt", Some(3), None, Some(999))),
    ));
    assert_eq!(output.content, "l3\nl4\nl5\n");
    assert_eq!(output.start_line, 3);
    assert_eq!(output.end_line, 5);
    assert_eq!(output.total_lines, 5);
    assert!(!output.truncated);

    let output = read_ok(run(
        &executor,
        HostToolCall::FsRead(read_args_range("five.txt", Some(8), None, Some(20))),
    ));
    assert_eq!(output.content, "");
    assert_eq!(output.start_line, 8);
    assert_eq!(output.end_line, 7);
    assert_eq!(output.total_lines, 5);
    assert!(!output.truncated);

    write_text(dir.path(), "no-nl.txt", "l1\nl2\nl3\nl4\nl5");
    let output = read_ok(run(
        &executor,
        HostToolCall::FsRead(read_args_range("no-nl.txt", Some(3), None, Some(999))),
    ));
    assert_eq!(output.content, "l3\nl4\nl5");
    assert_eq!(output.end_line, 5);
    assert_eq!(output.total_lines, 5);
    assert!(!output.truncated);
}

#[test]
fn read_end_line_respects_one_mib_cap_and_hashes_whole_file() {
    let (dir, executor) = workspace();
    let one_line = format!("{}\n", "x".repeat(99_998));
    let full = one_line.repeat(12);
    write_text(dir.path(), "big.txt", &full);
    let full_sha = Sha256Digest::from_bytes(full.as_bytes());

    let output = read_ok(run(
        &executor,
        HostToolCall::FsRead(read_args_range("big.txt", None, None, Some(12))),
    ));
    assert!(output.truncated);
    assert_eq!(output.content, one_line.repeat(10));
    assert_eq!(output.start_line, 1);
    assert_eq!(output.end_line, 10);
    assert_eq!(output.total_lines, 12);
    assert!(output.content.ends_with('\n'));
    assert!(output.content.len() <= 1_048_576);
    assert_eq!(output.sha256, full_sha);

    let giant = "é".repeat(700_000);
    write_text(dir.path(), "giant.txt", &giant);
    let output = read_ok(run(
        &executor,
        HostToolCall::FsRead(read_args_range("giant.txt", Some(1), None, Some(1))),
    ));
    assert!(output.truncated);
    assert_eq!(output.content.len(), 1_048_576);
    assert!(output.content.chars().all(|ch| ch == 'é'));
    assert_eq!(output.end_line, 1);
    assert_eq!(output.total_lines, 1);
    assert_eq!(output.sha256, Sha256Digest::from_bytes(giant.as_bytes()));
}

#[test]
fn grep_paths_collects_files_and_directories_in_sorted_order() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "z/last.rs", "needle z\n");
    write_text(dir.path(), "a/one.rs", "needle one\nskip\nneedle again\n");
    write_text(dir.path(), "a/two.txt", "needle two\n");
    write_text(dir.path(), "m/mid.rs", "needle mid\n");

    let paths = strings(&["z/last.rs", "a", "m/mid.rs"]);
    let output = grep_ok(run(
        &executor,
        HostToolCall::FsGrep(grep_args_paths("needle", Some(paths))),
    ));
    assert!(!output.truncated);
    let got: Vec<(&str, u64, &str)> = output
        .matches
        .iter()
        .map(|entry| (entry.path.as_str(), entry.line, entry.text.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("a/one.rs", 1, "needle one"),
            ("a/one.rs", 3, "needle again"),
            ("a/two.txt", 1, "needle two"),
            ("m/mid.rs", 1, "needle mid"),
            ("z/last.rs", 1, "needle z"),
        ]
    );
    assert!(
        output
            .matches
            .iter()
            .all(|entry| !entry.path.starts_with('/'))
    );
}

#[test]
fn grep_paths_deduplicates_overlapping_and_repeated_entries() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "dir/a.rs", "needle 1\nneedle 2\n");
    write_text(dir.path(), "dir/b.rs", "needle 3\n");
    write_text(dir.path(), "other/c.rs", "needle 4\n");

    let paths = strings(&["dir", "dir/a.rs", "dir", "other/c.rs", "other/c.rs"]);
    let output = grep_ok(run(
        &executor,
        HostToolCall::FsGrep(grep_args_paths("needle", Some(paths))),
    ));
    let got: Vec<(&str, u64)> = output
        .matches
        .iter()
        .map(|entry| (entry.path.as_str(), entry.line))
        .collect();
    assert_eq!(
        got,
        [
            ("dir/a.rs", 1),
            ("dir/a.rs", 2),
            ("dir/b.rs", 1),
            ("other/c.rs", 1)
        ]
    );
    assert!(!output.truncated);
}

#[test]
fn grep_paths_default_omitted_and_validation_bounds() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "root.txt", "needle root\n");
    write_text(dir.path(), "sub/one.txt", "needle sub\n");

    let mut default_args = grep_args_paths("needle", None);
    default_args.path = None;
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(default_args)));
    assert_eq!(output.matches.len(), 2);

    let mut both = grep_args_paths("needle", Some(strings(&["root.txt"])));
    both.path = Some("sub/one.txt".to_owned());
    assert!(is_validation(&run(&executor, HostToolCall::FsGrep(both))));

    assert!(is_validation(&run(
        &executor,
        HostToolCall::FsGrep(grep_args_paths("needle", Some(Vec::new()))),
    )));

    let max_paths = harutal_core::tools::FS_GREP_MAX_PATHS;
    let too_many = vec!["root.txt".to_owned(); max_paths + 1];
    assert!(is_validation(&run(
        &executor,
        HostToolCall::FsGrep(grep_args_paths("needle", Some(too_many))),
    )));

    for index in 0..max_paths {
        write_text(
            dir.path(),
            &format!("many/f{index:02}.txt"),
            &format!("needle {index}\n"),
        );
    }
    let sixty_four_distinct: Vec<String> = (0..max_paths)
        .map(|index| format!("many/f{index:02}.txt"))
        .collect();
    let output = grep_ok(run(
        &executor,
        HostToolCall::FsGrep(grep_args_paths("needle", Some(sixty_four_distinct))),
    ));
    assert_eq!(output.matches.len(), max_paths);
    assert_eq!(output.matches[0].path, "many/f00.txt");
    assert!(!output.truncated);

    let repeated_same = vec!["many/f00.txt".to_owned(); max_paths];
    let output = grep_ok(run(
        &executor,
        HostToolCall::FsGrep(grep_args_paths("needle", Some(repeated_same))),
    ));
    assert_eq!(output.matches.len(), 1);

    assert!(is_validation(&run(
        &executor,
        HostToolCall::FsGrep(grep_args_paths("needle", Some(strings(&[""])))),
    )));

    let missing = run(
        &executor,
        HostToolCall::FsGrep(grep_args_paths(
            "needle",
            Some(strings(&["root.txt", "does-not-exist.txt"])),
        )),
    );
    assert!(
        matches!(missing, Err(ToolError::Io { .. })),
        "got {missing:?}"
    );
}

#[test]
fn grep_paths_confined_in_all_modes_without_approval() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "inside.txt", "needle inside\n");
    let outside = tempfile::tempdir().unwrap();
    write_text(outside.path(), "outside.txt", "needle outside\n");
    let outside_abs = outside
        .path()
        .join("outside.txt")
        .to_string_lossy()
        .into_owned();
    let outside_dir_name = outside
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let relative_escape = format!("../{outside_dir_name}/outside.txt");
    symlink(
        outside.path().join("outside.txt"),
        dir.path().join("link-file"),
    )
    .unwrap();
    symlink(outside.path(), dir.path().join("link-dir")).unwrap();

    for bad in [
        relative_escape.clone(),
        outside_abs.clone(),
        "link-file".to_owned(),
        "link-dir".to_owned(),
    ] {
        let result = run(
            &executor,
            HostToolCall::FsGrep(grep_args_paths("needle", Some(vec![bad.clone()]))),
        );
        assert!(
            is_escape_or_validation(&result),
            "expected escape/validation for {bad}, got {result:?}"
        );
    }

    let policy = executor.policy();
    let grants = crate::policy::SessionGrantStore::new();
    let modes = [
        PermissionMode::ReadOnly,
        PermissionMode::WorkspaceWrite,
        PermissionMode::DangerFullAccess,
    ];

    let inside_call = HostToolCall::FsGrep(grep_args_paths(
        "needle",
        Some(strings(&["inside.txt", "."])),
    ));
    for mode in modes {
        assert!(matches!(
            policy.evaluate(&inside_call, mode, &grants),
            Ok(harutal_core::policy::PolicyDecision::Allow)
        ));
        for bad in [relative_escape.as_str(), outside_abs.as_str(), "link-file"] {
            let call = HostToolCall::FsGrep(grep_args_paths("needle", Some(vec![bad.to_owned()])));
            let decision = policy.evaluate(&call, mode, &grants);
            assert!(
                !matches!(
                    decision,
                    Ok(harutal_core::policy::PolicyDecision::Ask { .. })
                ),
                "outside path must never ask for approval"
            );
            assert!(
                decision.is_err()
                    || matches!(
                        decision,
                        Ok(harutal_core::policy::PolicyDecision::Deny { .. })
                    ),
                "expected rejection for outside path, got {decision:?}"
            );
        }
    }
}

#[test]
fn grep_paths_respects_glob_and_gitignore() {
    let (dir, executor) = workspace();
    write_text(dir.path(), ".gitignore", "ignored.rs\n");
    write_text(dir.path(), "src/a.rs", "needle a\n");
    write_text(dir.path(), "src/b.txt", "needle b\n");
    write_text(dir.path(), "src/sub/c.rs", "needle c\n");
    write_text(dir.path(), "src/ignored.rs", "needle ignored\n");

    let mut args = grep_args_paths("needle", Some(strings(&["src"])));
    args.glob = Some("*.rs".to_owned());
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    let paths: Vec<&str> = output
        .matches
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(paths, ["src/a.rs", "src/sub/c.rs"]);

    let mut args = grep_args_paths("needle", Some(strings(&["src", "src/a.rs"])));
    args.glob = Some("src/*.rs".to_owned());
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    let paths: Vec<&str> = output
        .matches
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(paths, ["src/a.rs"]);

    let mut args = grep_args_paths("needle", Some(strings(&["src/ignored.rs"])));
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args.clone())));
    assert!(output.matches.is_empty());
    args.include_ignored = Some(true);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    assert_eq!(output.matches.len(), 1);
}

#[test]
fn grep_context_attaches_exact_windows() {
    let (dir, executor) = workspace();
    let fixture: String = (1..=10).map(|n| format!("line{n}\n")).collect();
    write_text(dir.path(), "ten.txt", &fixture);

    let mut args = grep_args_paths("line4|line8", Some(strings(&["ten.txt"])));
    args.before_context = Some(2);
    args.after_context = Some(1);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    assert_eq!(output.matches.len(), 2);
    assert!(!output.truncated);
    assert_eq!(output.matches[0].line, 4);
    assert_eq!(output.matches[0].text, "line4");
    assert_eq!(
        opt_lines(&output.matches[0].before),
        Some(vec!["line2", "line3"])
    );
    assert_eq!(opt_lines(&output.matches[0].after), Some(vec!["line5"]));
    assert_eq!(output.matches[1].line, 8);
    assert_eq!(
        opt_lines(&output.matches[1].before),
        Some(vec!["line6", "line7"])
    );
    assert_eq!(opt_lines(&output.matches[1].after), Some(vec!["line9"]));
}

#[test]
fn grep_context_clips_at_bof_and_eof() {
    let (dir, executor) = workspace();
    let fixture: String = (1..=10).map(|n| format!("line{n}\n")).collect();
    write_text(dir.path(), "ten.txt", &fixture);

    let mut args = grep_args_paths("line1|line10", Some(strings(&["ten.txt"])));
    args.before_context = Some(3);
    args.after_context = Some(3);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    assert_eq!(output.matches.len(), 2);
    assert_eq!(opt_lines(&output.matches[0].before), Some(vec![]));
    assert_eq!(
        opt_lines(&output.matches[0].after),
        Some(vec!["line2", "line3", "line4"])
    );
    assert_eq!(
        opt_lines(&output.matches[1].before),
        Some(vec!["line7", "line8", "line9"])
    );
    assert_eq!(opt_lines(&output.matches[1].after), Some(vec![]));

    write_text(dir.path(), "abc.txt", "a\nb\nc");
    let mut args = grep_args_paths("^b$|^c$", Some(strings(&["abc.txt"])));
    args.before_context = Some(2);
    args.after_context = Some(2);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    assert_eq!(output.matches.len(), 2);
    assert_eq!(opt_lines(&output.matches[0].before), Some(vec!["a"]));
    assert_eq!(opt_lines(&output.matches[0].after), Some(vec!["c"]));
    assert_eq!(opt_lines(&output.matches[1].before), Some(vec!["a", "b"]));
    assert_eq!(opt_lines(&output.matches[1].after), Some(vec![]));
}

#[test]
fn grep_context_adjacent_and_nearby_matches_are_exact_source_lines() {
    let (dir, executor) = workspace();
    let fixture: String = (1..=10).map(|n| format!("line{n}\n")).collect();
    write_text(dir.path(), "ten.txt", &fixture);

    let mut args = grep_args_paths("^line[45]$", Some(strings(&["ten.txt"])));
    args.before_context = Some(1);
    args.after_context = Some(1);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    assert_eq!(output.matches.len(), 2);
    assert_eq!(opt_lines(&output.matches[0].before), Some(vec!["line3"]));
    assert_eq!(opt_lines(&output.matches[0].after), Some(vec!["line5"]));
    assert_eq!(opt_lines(&output.matches[1].before), Some(vec!["line4"]));
    assert_eq!(opt_lines(&output.matches[1].after), Some(vec!["line6"]));

    let mut args = grep_args_paths("^line[35]$", Some(strings(&["ten.txt"])));
    args.before_context = Some(2);
    args.after_context = Some(2);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    assert_eq!(output.matches.len(), 2);
    assert_eq!(
        opt_lines(&output.matches[0].before),
        Some(vec!["line1", "line2"])
    );
    assert_eq!(
        opt_lines(&output.matches[0].after),
        Some(vec!["line4", "line5"])
    );
    assert_eq!(
        opt_lines(&output.matches[1].before),
        Some(vec!["line3", "line4"])
    );
    assert_eq!(
        opt_lines(&output.matches[1].after),
        Some(vec!["line6", "line7"])
    );
}

#[test]
fn grep_context_optional_fields_and_legacy_json_shape() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "f.txt", "before\nneedle\nafter\n");

    let mut args = grep_args_paths("needle", Some(strings(&["f.txt"])));
    args.before_context = Some(1);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    assert_eq!(opt_lines(&output.matches[0].before), Some(vec!["before"]));
    assert_eq!(output.matches[0].after, None);
    let value = serde_json::to_value(&output).unwrap();
    assert_eq!(value["matches"][0]["before"], serde_json::json!(["before"]));
    assert!(value["matches"][0].get("after").is_none());

    let mut args = grep_args_paths("needle", Some(strings(&["f.txt"])));
    args.after_context = Some(1);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    assert_eq!(output.matches[0].before, None);
    assert_eq!(opt_lines(&output.matches[0].after), Some(vec!["after"]));

    for (before, after) in [
        (None, None),
        (Some(0), None),
        (None, Some(0)),
        (Some(0), Some(0)),
    ] {
        let mut args = grep_args_paths("needle", Some(strings(&["f.txt"])));
        args.before_context = before;
        args.after_context = after;
        let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
        assert_eq!(output.matches[0].before, None);
        assert_eq!(output.matches[0].after, None);
        let value = serde_json::to_value(&output).unwrap();
        let obj = value["matches"][0].as_object().unwrap();
        assert_eq!(obj.len(), 3);
        assert!(obj.get("before").is_none());
        assert!(obj.get("after").is_none());
        assert_eq!(obj.get("text").unwrap(), "needle");
    }
}

#[test]
fn grep_context_bounds_line_cap_and_file_cap() {
    let (dir, executor) = workspace();
    let fixture: String = (1..=250).map(|n| format!("line{n}\n")).collect();
    write_text(dir.path(), "many.txt", &fixture);

    let max_ctx = harutal_core::tools::FS_GREP_MAX_CONTEXT_LINES;
    let mut too_many_before = grep_args_paths("line125", Some(strings(&["many.txt"])));
    too_many_before.before_context = Some(max_ctx + 1);
    assert!(is_validation(&run(
        &executor,
        HostToolCall::FsGrep(too_many_before)
    )));

    let mut too_many_after = grep_args_paths("line125", Some(strings(&["many.txt"])));
    too_many_after.after_context = Some(max_ctx + 1);
    assert!(is_validation(&run(
        &executor,
        HostToolCall::FsGrep(too_many_after)
    )));

    let mut max_args = grep_args_paths("line125", Some(strings(&["many.txt"])));
    max_args.before_context = Some(max_ctx);
    max_args.after_context = Some(max_ctx);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(max_args)));
    assert_eq!(opt_lines(&output.matches[0].before).unwrap().len(), 100);
    assert_eq!(opt_lines(&output.matches[0].after).unwrap().len(), 100);

    let mut limit_args = grep_args_paths("^line", Some(strings(&["many.txt"])));
    limit_args.limit = Some(2);
    limit_args.before_context = Some(1);
    limit_args.after_context = Some(3);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(limit_args)));
    assert_eq!(output.matches.len(), 2);
    assert!(output.truncated);
    assert_eq!(opt_lines(&output.matches[0].before), Some(vec![]));
    assert_eq!(
        opt_lines(&output.matches[0].after),
        Some(vec!["line2", "line3", "line4"])
    );
    assert_eq!(opt_lines(&output.matches[1].before), Some(vec!["line1"]));
    assert_eq!(
        opt_lines(&output.matches[1].after),
        Some(vec!["line3", "line4", "line5"])
    );

    let long_b = format!("{}\n", "x".repeat(5_000));
    let long_utf8 = format!("{}\n", "é".repeat(3_000));
    let long_a = format!("{}\n", "€".repeat(2_000));
    let big_fixture = format!("{long_b}{long_utf8}hit\n{long_a}");
    write_text(dir.path(), "long-ctx.txt", &big_fixture);
    let mut long_args = grep_args_paths("^hit$", Some(strings(&["long-ctx.txt"])));
    long_args.before_context = Some(2);
    long_args.after_context = Some(1);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(long_args)));
    let before = output.matches[0].before.as_ref().unwrap();
    assert_eq!(before[0], format!("{}…", "x".repeat(4_096)));
    assert_eq!(before[1], capped_match_text(&"é".repeat(3_000)));
    assert!(before[1].ends_with("é…"));
    assert_eq!(before[1].len(), 4_096 + '…'.len_utf8());
    let after = output.matches[0].after.as_ref().unwrap();
    assert_eq!(after[0], capped_match_text(&"€".repeat(2_000)));
    assert!(after[0].ends_with('…'));
    assert!(after[0].len() <= FS_GREP_MATCH_TEXT_MAX_BYTES + '…'.len_utf8());

    let mut oversized_fixture = String::from("hit\n");
    oversized_fixture.push_str(&"a".repeat(FS_GREP_MAX_LINE_BYTES + 1));
    oversized_fixture.push('\n');
    write_text(dir.path(), "oversized-ctx.txt", &oversized_fixture);
    let mut over_args = grep_args_paths("^hit$", Some(strings(&["oversized-ctx.txt"])));
    over_args.after_context = Some(2);
    let error = run(&executor, HostToolCall::FsGrep(over_args)).unwrap_err();
    assert!(
        matches!(error, ToolError::Validation { .. }),
        "got {error:?}"
    );
}

#[test]
fn grep_context_crlf_and_chunk_split_line_endings() {
    let (dir, executor) = workspace();
    write_text(
        dir.path(),
        "crlf.txt",
        "line1\r\nline2\r\nline3\r\nline4\r\nline5",
    );
    let mut args = grep_args_paths("line3|line5", Some(strings(&["crlf.txt"])));
    args.before_context = Some(1);
    args.after_context = Some(1);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    assert_eq!(output.matches.len(), 2);
    assert_eq!(output.matches[0].text, "line3");
    assert_eq!(opt_lines(&output.matches[0].before), Some(vec!["line2"]));
    assert_eq!(opt_lines(&output.matches[0].after), Some(vec!["line4"]));
    assert_eq!(opt_lines(&output.matches[1].before), Some(vec!["line4"]));
    assert_eq!(opt_lines(&output.matches[1].after), Some(vec![]));

    let first_line = "a".repeat(STREAM_CHUNK_BYTES - 1);
    let split_fixture = format!("{first_line}\r\nhit\r\nafter\r\n");
    write_text(dir.path(), "split-crlf.txt", &split_fixture);
    let mut args = grep_args_paths("^hit$", Some(strings(&["split-crlf.txt"])));
    args.before_context = Some(1);
    args.after_context = Some(1);
    let output = grep_ok(run(&executor, HostToolCall::FsGrep(args)));
    assert_eq!(output.matches.len(), 1);
    assert_eq!(output.matches[0].line, 2);
    let expected_before = capped_match_text(&first_line);
    assert_eq!(
        opt_lines(&output.matches[0].before),
        Some(vec![expected_before.as_str()])
    );
    assert_eq!(opt_lines(&output.matches[0].after), Some(vec!["after"]));
}

#[test]
fn grep_line_scanner_capacity_cutoff_keeps_pending_indices_valid() {
    let regex = Regex::new("hit").unwrap();
    let mut scanner = GrepLineScanner::new(&regex, "f.txt", 2, 1, 2);
    scanner.feed_text("hit1\nctx-a\nhit3\nhit4\nctx-b\nctx-c\n");
    scanner.finish();

    assert_eq!(scanner.staged.len(), 2);
    assert!(scanner.extra_match);
    assert_eq!(scanner.staged[0].line, 1);
    assert_eq!(opt_lines(&scanner.staged[0].before), Some(vec![]));
    assert_eq!(
        opt_lines(&scanner.staged[0].after),
        Some(vec!["ctx-a", "hit3"])
    );
    assert_eq!(scanner.staged[1].line, 3);
    assert_eq!(opt_lines(&scanner.staged[1].before), Some(vec!["ctx-a"]));
    assert_eq!(
        opt_lines(&scanner.staged[1].after),
        Some(vec!["hit4", "ctx-b"])
    );

    let mut zero = GrepLineScanner::new(&regex, "f.txt", 0, 2, 2);
    zero.feed_text("hit one\nnext\n");
    zero.finish();
    assert!(zero.staged.is_empty());
    assert!(zero.extra_match);
}

#[test]
fn grep_line_scanner_matches_across_arbitrary_splits() {
    let regex = Regex::new("hit").unwrap();
    let text = "top\r\nhit one\nmid\rhit two\nlast";
    let mut whole = GrepLineScanner::new(&regex, "f.txt", 10, 2, 2);
    whole.feed_text(text);
    whole.finish();

    for split in 0..=text.len() {
        if !text.is_char_boundary(split) {
            continue;
        }
        let mut split_scanner = GrepLineScanner::new(&regex, "f.txt", 10, 2, 2);
        split_scanner.feed_text(&text[..split]);
        split_scanner.feed_text(&text[split..]);
        split_scanner.finish();
        assert_eq!(split_scanner.staged, whole.staged, "split at {split}");
        assert_eq!(
            split_scanner.extra_match, whole.extra_match,
            "split at {split}"
        );
    }
}

#[test]
fn grep_paths_deduplicates_duplicate_and_overlapping_roots() {
    let (dir, executor) = workspace();
    write_text(dir.path(), "src/a.rs", "needle one\n");
    write_text(dir.path(), "src/sub/b.rs", "needle two\n");
    write_text(dir.path(), "root.rs", "needle root\n");

    let output = grep_ok(run(
        &executor,
        HostToolCall::FsGrep(grep_args_paths(
            "needle",
            Some(strings(&["src", "src", "src/a.rs", ".", "src/sub"])),
        )),
    ));
    let paths: Vec<&str> = output.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, vec!["root.rs", "src/a.rs", "src/sub/b.rs"]);
}
