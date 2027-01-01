//! Unit tests for `policy`.

use std::fs;
use std::os::unix::fs::symlink;

use harutal_config::XdgRoots;
use harutal_core::ids::{BlockId, ToolName};
use harutal_core::tools::{
    ContextCompactArgs, ContextRecallArgs, ContextStatsArgs, FsEditArgs, FsGlobArgs, FsGrepArgs,
    FsListArgs, FsReadArgs, FsWriteArgs, HostToolCall, ShellExecArgs,
};
use tempfile::TempDir;

use super::*;

const MODES: [PermissionMode; 3] = [
    PermissionMode::ReadOnly,
    PermissionMode::WorkspaceWrite,
    PermissionMode::DangerFullAccess,
];

struct Fixture {
    _root: TempDir,
    workspace: PathBuf,
    outside: PathBuf,
    outside_file: PathBuf,
    credentials: PathBuf,
    engine: PolicyEngine,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let workspace_dir = root.path().join("workspace");
    let outside_dir = root.path().join("outside");
    let data_dir = root.path().join("xdg-data");
    let config_dir = root.path().join("xdg-config");
    let state_dir = root.path().join("xdg-state");
    let cache_dir = root.path().join("xdg-cache");
    fs::create_dir_all(workspace_dir.join("src")).unwrap();
    fs::create_dir_all(workspace_dir.join(".git")).unwrap();
    fs::create_dir_all(workspace_dir.join(".github/workflows")).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();
    fs::create_dir_all(data_dir.join("harutal")).unwrap();
    fs::write(workspace_dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(workspace_dir.join(".git/config"), "[core]\n").unwrap();
    fs::write(workspace_dir.join(".github/workflows/ci.yml"), "name: ci\n").unwrap();
    fs::write(workspace_dir.join(".gitignore"), "target/\n").unwrap();
    let outside_file_path = outside_dir.join("secret.txt");
    fs::write(&outside_file_path, "outside\n").unwrap();
    let credentials_path = data_dir.join("harutal/credentials.toml");
    fs::write(&credentials_path, "version = 1\n").unwrap();
    let roots = XdgRoots::from_paths(
        Some(root.path()),
        Some(&config_dir),
        Some(&data_dir),
        Some(&state_dir),
        Some(&cache_dir),
    )
    .unwrap();
    let engine = PolicyEngine::with_xdg_roots(&workspace_dir, &roots).unwrap();
    let workspace = engine.workspace_root().to_path_buf();
    let outside = fs::canonicalize(&outside_dir).unwrap();
    let outside_file = fs::canonicalize(&outside_file_path).unwrap();
    let credentials = fs::canonicalize(&credentials_path).unwrap();
    symlink(&outside, workspace.join("escape-dir")).unwrap();
    symlink(&outside_file, workspace.join("escape-file")).unwrap();
    symlink(outside.join("missing"), workspace.join("dangling-outside")).unwrap();
    symlink(workspace.join("src/main.rs"), workspace.join("inside-link")).unwrap();
    symlink(workspace.join(".git/config"), workspace.join("git-link")).unwrap();
    symlink(&credentials, workspace.join("credentials-link")).unwrap();
    symlink(workspace.join("src"), workspace.join("src-link")).unwrap();
    symlink(workspace.join("loop-b"), workspace.join("loop-a")).unwrap();
    symlink(workspace.join("loop-a"), workspace.join("loop-b")).unwrap();
    fs::hard_link(&credentials, workspace.join("credentials-hardlink")).unwrap();
    Fixture {
        _root: root,
        workspace,
        outside,
        outside_file,
        credentials,
        engine,
    }
}

fn read_call(path: &str) -> HostToolCall {
    HostToolCall::FsRead(FsReadArgs {
        end_line: None,
        force: None,
        path: path.to_owned(),
        offset: None,
        limit: None,
    })
}

fn list_call(path: Option<&str>) -> HostToolCall {
    HostToolCall::FsList(FsListArgs {
        path: path.map(str::to_owned),
    })
}

fn glob_call(pattern: &str, path: Option<&str>) -> HostToolCall {
    HostToolCall::FsGlob(FsGlobArgs {
        pattern: pattern.to_owned(),
        path: path.map(str::to_owned),
        include_ignored: None,
    })
}

fn grep_call(pattern: &str, path: Option<&str>) -> HostToolCall {
    HostToolCall::FsGrep(FsGrepArgs {
        paths: None,
        before_context: None,
        after_context: None,
        pattern: pattern.to_owned(),
        path: path.map(str::to_owned),
        glob: None,
        limit: None,
        include_ignored: None,
    })
}

fn write_call(path: &str) -> HostToolCall {
    HostToolCall::FsWrite(FsWriteArgs {
        path: path.to_owned(),
        content: "content\n".to_owned(),
        expected_sha256: None,
    })
}

fn edit_call(path: &str) -> HostToolCall {
    HostToolCall::FsEdit(FsEditArgs {
        path: path.to_owned(),
        old_string: None,
        new_string: None,
        replace_all: None,
        edits: None,
        expected_sha256: None,
    })
}

fn shell_call(command: &str, cwd: Option<&str>) -> HostToolCall {
    HostToolCall::ShellExec(ShellExecArgs {
        command: command.to_owned(),
        cwd: cwd.map(str::to_owned),
        timeout_ms: None,
    })
}

fn evaluate(
    fixture: &Fixture,
    call: &HostToolCall,
    mode: PermissionMode,
) -> Result<PolicyDecision, ToolError> {
    fixture
        .engine
        .evaluate(call, mode, &SessionGrantStore::new())
}

fn assert_allow(result: Result<PolicyDecision, ToolError>) {
    assert_eq!(result.unwrap(), PolicyDecision::Allow);
}

fn assert_deny(result: Result<PolicyDecision, ToolError>, needle: &str) {
    match result.unwrap() {
        PolicyDecision::Deny { reason } => {
            assert!(
                reason.contains(needle),
                "reason {reason:?} lacks {needle:?}"
            );
        }
        other => panic!("expected deny, got {other:?}"),
    }
}

fn assert_ask(result: Result<PolicyDecision, ToolError>) -> (ApprovalPrompt, SessionGrantKey) {
    match result.unwrap() {
        PolicyDecision::Ask { prompt, grant_key } => (prompt, grant_key),
        other => panic!("expected ask, got {other:?}"),
    }
}

fn assert_path_escape(result: Result<PolicyDecision, ToolError>) {
    match result {
        Err(ToolError::PathEscape { .. }) => {}
        other => panic!("expected PATH_ESCAPE, got {other:?}"),
    }
}

#[test]
fn permission_matrix_covers_all_modes_and_tools() {
    let fixture = fixture();
    let context_calls = [
        HostToolCall::ContextStats(ContextStatsArgs::default()),
        HostToolCall::ContextCompact(ContextCompactArgs {
            ranges: None,
            drop_images_before: None,
        }),
        HostToolCall::ContextRecall(ContextRecallArgs {
            block_id: BlockId::new(0),
            offset: None,
            limit: None,
        }),
    ];
    for mode in MODES {
        for call in &context_calls {
            assert_allow(evaluate(&fixture, call, mode));
        }
        for call in [
            read_call("src/main.rs"),
            list_call(None),
            glob_call("*.rs", None),
            grep_call("fn", None),
        ] {
            assert_allow(evaluate(&fixture, &call, mode));
        }
    }

    for mode in MODES {
        match mode {
            PermissionMode::ReadOnly => {
                assert_deny(
                    evaluate(&fixture, &write_call("src/new.rs"), mode),
                    "read-only",
                );
                assert_deny(
                    evaluate(&fixture, &edit_call("src/main.rs"), mode),
                    "read-only",
                );
            }
            PermissionMode::WorkspaceWrite | PermissionMode::DangerFullAccess => {
                assert_allow(evaluate(&fixture, &write_call("src/new.rs"), mode));
                assert_allow(evaluate(&fixture, &edit_call("src/main.rs"), mode));
            }
        }
    }

    assert_deny(
        evaluate(
            &fixture,
            &shell_call("echo hi", None),
            PermissionMode::ReadOnly,
        ),
        "read-only",
    );
    let (prompt, key) = assert_ask(evaluate(
        &fixture,
        &shell_call("echo hi", None),
        PermissionMode::WorkspaceWrite,
    ));
    assert_eq!(prompt.tool, ToolName::try_new("shell.exec").unwrap());
    assert_eq!(prompt.call, shell_call("echo hi", None));
    assert!(prompt.reason.contains("workspace"));
    assert_eq!(
        key,
        SessionGrantKey::shell_exec("echo hi", fixture.workspace.clone())
    );
    assert_allow(evaluate(
        &fixture,
        &shell_call("echo hi", None),
        PermissionMode::DangerFullAccess,
    ));

    let outside = fixture.outside.to_str().unwrap();
    assert_deny(
        evaluate(
            &fixture,
            &shell_call("echo hi", Some(outside)),
            PermissionMode::ReadOnly,
        ),
        "read-only",
    );
    let (_, key) = assert_ask(evaluate(
        &fixture,
        &shell_call("echo hi", Some(outside)),
        PermissionMode::WorkspaceWrite,
    ));
    assert_eq!(
        key,
        SessionGrantKey::shell_exec("echo hi", fixture.outside.clone())
    );
    assert_allow(evaluate(
        &fixture,
        &shell_call("echo hi", Some(outside)),
        PermissionMode::DangerFullAccess,
    ));

    let outside_file = fixture.outside_file.to_str().unwrap();
    assert_deny(
        evaluate(&fixture, &read_call(outside_file), PermissionMode::ReadOnly),
        "read-only",
    );
    let (prompt, key) = assert_ask(evaluate(
        &fixture,
        &read_call(outside_file),
        PermissionMode::WorkspaceWrite,
    ));
    assert_eq!(prompt.tool, ToolName::try_new("fs.read").unwrap());
    assert_eq!(
        key,
        SessionGrantKey::outside_workspace_read(
            ToolName::try_new("fs.read").unwrap(),
            fixture.outside_file.clone(),
        )
    );
    assert_allow(evaluate(
        &fixture,
        &read_call(outside_file),
        PermissionMode::DangerFullAccess,
    ));

    assert_deny(
        evaluate(
            &fixture,
            &write_call(outside_file),
            PermissionMode::ReadOnly,
        ),
        "read-only",
    );
    let (_, key) = assert_ask(evaluate(
        &fixture,
        &write_call(outside_file),
        PermissionMode::WorkspaceWrite,
    ));
    assert_eq!(
        key,
        SessionGrantKey::outside_workspace_write(
            ToolName::try_new("fs.write").unwrap(),
            fixture.outside_file.clone(),
        )
    );
    assert_allow(evaluate(
        &fixture,
        &write_call(outside_file),
        PermissionMode::DangerFullAccess,
    ));
    let (_, edit_key) = assert_ask(evaluate(
        &fixture,
        &edit_call(outside_file),
        PermissionMode::WorkspaceWrite,
    ));
    assert_eq!(
        edit_key,
        SessionGrantKey::outside_workspace_write(
            ToolName::try_new("fs.edit").unwrap(),
            fixture.outside_file.clone(),
        )
    );

    let outside_dir = fixture.outside.to_str().unwrap();
    let (_, list_key) = assert_ask(evaluate(
        &fixture,
        &list_call(Some(outside_dir)),
        PermissionMode::WorkspaceWrite,
    ));
    assert_eq!(
        list_key,
        SessionGrantKey::outside_workspace_read(
            ToolName::try_new("fs.list").unwrap(),
            fixture.outside.clone(),
        )
    );
    let (_, glob_key) = assert_ask(evaluate(
        &fixture,
        &glob_call("*.txt", Some(outside_dir)),
        PermissionMode::WorkspaceWrite,
    ));
    assert_eq!(
        glob_key,
        SessionGrantKey::outside_workspace_read(
            ToolName::try_new("fs.glob").unwrap(),
            fixture.outside.clone(),
        )
    );
    let (_, grep_key) = assert_ask(evaluate(
        &fixture,
        &grep_call("x", Some(outside_dir)),
        PermissionMode::WorkspaceWrite,
    ));
    assert_eq!(
        grep_key,
        SessionGrantKey::outside_workspace_read(
            ToolName::try_new("fs.grep").unwrap(),
            fixture.outside.clone(),
        )
    );
}

#[test]
fn git_internal_writes_are_denied_in_every_mode() {
    let fixture = fixture();
    let absolute_git_path = fixture.workspace.join(".git/config");
    let absolute_git = absolute_git_path.to_str().unwrap();
    let calls = [
        write_call(".git/config"),
        edit_call(".git/config"),
        write_call(".git/new-file"),
        write_call("src/../.git/config"),
        write_call("git-link"),
        write_call(absolute_git),
    ];
    for mode in MODES {
        for call in &calls {
            assert_deny(evaluate(&fixture, call, mode), ".git");
        }
        assert_allow(evaluate(&fixture, &read_call(".git/config"), mode));
    }

    let outside_git_dir = fixture.outside.join(".git");
    fs::create_dir_all(&outside_git_dir).unwrap();
    let outside_git_path = outside_git_dir.join("config");
    fs::write(&outside_git_path, "[core]\n").unwrap();
    let outside_git = outside_git_path.to_str().unwrap();
    for mode in MODES {
        assert_deny(evaluate(&fixture, &write_call(outside_git), mode), ".git");
    }

    assert_allow(evaluate(
        &fixture,
        &write_call(".github/workflows/ci.yml"),
        PermissionMode::WorkspaceWrite,
    ));
    assert_allow(evaluate(
        &fixture,
        &write_call(".gitignore"),
        PermissionMode::WorkspaceWrite,
    ));
    assert_deny(
        evaluate(
            &fixture,
            &write_call(".github/workflows/ci.yml"),
            PermissionMode::ReadOnly,
        ),
        "read-only",
    );
}

#[test]
fn credentials_file_is_denied_for_reads_and_writes_in_every_mode() {
    let fixture = fixture();
    let credentials = fixture.credentials.to_str().unwrap();
    let calls = [
        read_call(credentials),
        write_call(credentials),
        edit_call(credentials),
        list_call(Some(credentials)),
        read_call("credentials-link"),
        write_call("credentials-link"),
        read_call("credentials-hardlink"),
        write_call("credentials-hardlink"),
    ];
    for mode in MODES {
        for call in &calls {
            assert_deny(evaluate(&fixture, call, mode), "credentials");
        }
    }

    let sibling = fixture
        .credentials
        .parent()
        .unwrap()
        .join("credentials.toml.bak");
    fs::write(&sibling, "x\n").unwrap();
    assert_allow(evaluate(
        &fixture,
        &read_call(sibling.to_str().unwrap()),
        PermissionMode::DangerFullAccess,
    ));

    fs::remove_file(&fixture.credentials).unwrap();
    for mode in MODES {
        assert_deny(
            evaluate(&fixture, &write_call(credentials), mode),
            "credentials",
        );
    }
}

#[test]
fn traversal_and_symlink_escapes_resolve_before_policy_checks() {
    let fixture = fixture();
    let traversal = "../outside/secret.txt";
    assert_deny(
        evaluate(&fixture, &read_call(traversal), PermissionMode::ReadOnly),
        "read-only",
    );
    let (_, key) = assert_ask(evaluate(
        &fixture,
        &read_call(traversal),
        PermissionMode::WorkspaceWrite,
    ));
    assert_eq!(
        key,
        SessionGrantKey::outside_workspace_read(
            ToolName::try_new("fs.read").unwrap(),
            fixture.outside_file.clone(),
        )
    );
    assert_allow(evaluate(
        &fixture,
        &read_call(traversal),
        PermissionMode::DangerFullAccess,
    ));

    let escape_calls = [
        read_call("escape-file"),
        write_call("escape-file"),
        write_call("escape-dir/new.txt"),
        read_call("dangling-outside"),
    ];
    for mode in MODES {
        for call in &escape_calls {
            assert_path_escape(evaluate(&fixture, call, mode));
        }
    }

    for mode in MODES {
        assert_allow(evaluate(&fixture, &read_call("inside-link"), mode));
    }

    assert_allow(evaluate(
        &fixture,
        &write_call("src/new/deep/file.rs"),
        PermissionMode::WorkspaceWrite,
    ));
    assert_deny(
        evaluate(
            &fixture,
            &write_call("src/new/deep/file.rs"),
            PermissionMode::ReadOnly,
        ),
        "read-only",
    );
    assert!(matches!(
        evaluate(
            &fixture,
            &read_call("bad\0path"),
            PermissionMode::WorkspaceWrite,
        ),
        Err(ToolError::Validation { .. })
    ));
    assert!(matches!(
        evaluate(
            &fixture,
            &read_call("loop-a"),
            PermissionMode::WorkspaceWrite,
        ),
        Err(ToolError::Io { .. })
    ));

    let resolved = fixture.engine.resolve_path("src/../src/main.rs").unwrap();
    assert_eq!(resolved.canonical(), fixture.workspace.join("src/main.rs"));
    assert!(resolved.inside_workspace());
    assert!(!resolved.escaped_via_symlink());

    let resolved_outside = fixture.engine.resolve_path(traversal).unwrap();
    assert_eq!(resolved_outside.canonical(), fixture.outside_file);
    assert!(!resolved_outside.inside_workspace());
    assert!(!resolved_outside.escaped_via_symlink());

    assert!(matches!(
        fixture.engine.resolve_path("escape-file"),
        Err(ToolError::PathEscape { .. })
    ));
}

#[test]
fn session_grants_are_exact_and_cleared_on_mode_change_or_session_end() {
    let fixture = fixture();
    let mut grants = SessionGrantStore::new();
    let shell = shell_call("echo hi", None);
    let (_, shell_key) = assert_ask(fixture.engine.evaluate(
        &shell,
        PermissionMode::WorkspaceWrite,
        &grants,
    ));
    grants.insert(shell_key.clone());
    assert_eq!(
        fixture
            .engine
            .evaluate(&shell, PermissionMode::WorkspaceWrite, &grants)
            .unwrap(),
        PolicyDecision::Allow
    );
    assert_eq!(
        fixture
            .engine
            .evaluate(
                &shell_call("echo hi", Some(".")),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Allow
    );
    assert!(matches!(
        fixture
            .engine
            .evaluate(
                &shell_call("echo hi ", None),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Ask { .. }
    ));
    assert!(matches!(
        fixture
            .engine
            .evaluate(
                &shell_call("echo hi", Some("src")),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Ask { .. }
    ));

    let (_, src_key) = assert_ask(fixture.engine.evaluate(
        &shell_call("echo hi", Some("src")),
        PermissionMode::WorkspaceWrite,
        &grants,
    ));
    grants.insert(src_key);
    assert_eq!(
        fixture
            .engine
            .evaluate(
                &shell_call("echo hi", Some("src-link")),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Allow
    );

    let outside_file = fixture.outside_file.to_str().unwrap();
    let (_, read_key) = assert_ask(fixture.engine.evaluate(
        &read_call(outside_file),
        PermissionMode::WorkspaceWrite,
        &grants,
    ));
    grants.insert(read_key);
    assert_eq!(
        fixture
            .engine
            .evaluate(
                &read_call("../outside/secret.txt"),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Allow
    );
    assert!(matches!(
        fixture
            .engine
            .evaluate(
                &list_call(Some(outside_file)),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Ask { .. }
    ));
    let other_outside = fixture.outside.join("other.txt");
    assert!(matches!(
        fixture
            .engine
            .evaluate(
                &read_call(other_outside.to_str().unwrap()),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Ask { .. }
    ));

    let (_, write_key) = assert_ask(fixture.engine.evaluate(
        &write_call(outside_file),
        PermissionMode::WorkspaceWrite,
        &grants,
    ));
    grants.insert(write_key);
    assert_eq!(
        fixture
            .engine
            .evaluate(
                &write_call(outside_file),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Allow
    );
    assert!(matches!(
        fixture
            .engine
            .evaluate(
                &edit_call(outside_file),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Ask { .. }
    ));

    let credentials = fixture.credentials.to_str().unwrap();
    grants.insert(SessionGrantKey::outside_workspace_write(
        ToolName::try_new("fs.write").unwrap(),
        fixture.credentials.clone(),
    ));
    assert_deny(
        fixture.engine.evaluate(
            &write_call(credentials),
            PermissionMode::WorkspaceWrite,
            &grants,
        ),
        "credentials",
    );
    grants.insert(SessionGrantKey::outside_workspace_read(
        ToolName::try_new("fs.read").unwrap(),
        fixture.outside_file.clone(),
    ));
    assert_path_escape(fixture.engine.evaluate(
        &read_call("escape-file"),
        PermissionMode::WorkspaceWrite,
        &grants,
    ));
    let outside_git_dir = fixture.outside.join(".git");
    fs::create_dir_all(&outside_git_dir).unwrap();
    let outside_git_path = outside_git_dir.join("config");
    fs::write(&outside_git_path, "x\n").unwrap();
    grants.insert(SessionGrantKey::outside_workspace_write(
        ToolName::try_new("fs.write").unwrap(),
        outside_git_path.clone(),
    ));
    assert_deny(
        fixture.engine.evaluate(
            &write_call(outside_git_path.to_str().unwrap()),
            PermissionMode::WorkspaceWrite,
            &grants,
        ),
        ".git",
    );
    assert_deny(
        fixture
            .engine
            .evaluate(&shell, PermissionMode::ReadOnly, &grants),
        "read-only",
    );

    let mut store = SessionGrantStore::new();
    store.insert(shell_key.clone());
    assert_eq!(store.len(), 1);
    store.clear_on_mode_change(
        PermissionMode::WorkspaceWrite,
        PermissionMode::WorkspaceWrite,
    );
    assert_eq!(store.len(), 1);
    store.clear_on_mode_change(
        PermissionMode::WorkspaceWrite,
        PermissionMode::DangerFullAccess,
    );
    assert!(store.is_empty());
    assert!(matches!(
        fixture
            .engine
            .evaluate(&shell, PermissionMode::WorkspaceWrite, &store)
            .unwrap(),
        PolicyDecision::Ask { .. }
    ));

    store.insert(shell_key.clone());
    store.clear_on_session_end();
    assert!(store.is_empty());

    let mut decisions = SessionGrantStore::new();
    decisions.record_decision(ApprovalDecision::Once, shell_key.clone());
    assert!(decisions.is_empty());
    decisions.record_decision(ApprovalDecision::Deny, shell_key.clone());
    assert!(decisions.is_empty());
    decisions.record_decision(ApprovalDecision::Session, shell_key.clone());
    assert!(decisions.contains(&shell_key));
}

#[test]
fn newly_created_credentials_file_hardlink_is_still_protected() {
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let data_dir = temp.path().join("data");
    let config_dir = temp.path().join("config");
    let state_dir = temp.path().join("state");
    let cache_dir = temp.path().join("cache");
    fs::create_dir_all(&workspace_dir).unwrap();
    fs::create_dir_all(data_dir.join("harutal")).unwrap();
    let roots = XdgRoots::from_paths(
        Some(temp.path()),
        Some(&config_dir),
        Some(&data_dir),
        Some(&state_dir),
        Some(&cache_dir),
    )
    .unwrap();
    let engine = PolicyEngine::with_xdg_roots(&workspace_dir, &roots).unwrap();
    let credentials = data_dir.join("harutal/credentials.toml");
    assert!(!credentials.exists());
    fs::write(&credentials, "version = 1\n").unwrap();
    let hardlink = engine.workspace_root().join("credentials-hardlink");
    fs::hard_link(&credentials, &hardlink).unwrap();
    for mode in MODES {
        assert_deny(
            engine.evaluate(
                &read_call(hardlink.to_str().unwrap()),
                mode,
                &SessionGrantStore::new(),
            ),
            "credentials",
        );
        assert_deny(
            engine.evaluate(
                &write_call(hardlink.to_str().unwrap()),
                mode,
                &SessionGrantStore::new(),
            ),
            "credentials",
        );
    }
}

#[test]
fn engine_construction_requires_canonical_directory_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("missing");
    assert!(matches!(
        PolicyEngine::with_protected_paths(&missing, Vec::<PathBuf>::new()),
        Err(PolicyError::WorkspaceRoot { .. })
    ));
    let file = temp.path().join("file.txt");
    fs::write(&file, "x").unwrap();
    assert!(matches!(
        PolicyEngine::with_protected_paths(&file, Vec::<PathBuf>::new()),
        Err(PolicyError::WorkspaceNotDirectory { .. })
    ));
    let engine = PolicyEngine::with_protected_paths(temp.path(), Vec::<PathBuf>::new()).unwrap();
    assert_eq!(
        engine.workspace_root(),
        fs::canonicalize(temp.path()).unwrap()
    );
    let extra = temp.path().join("protected.toml");
    let engine = engine.with_protected_path(&extra);
    assert!(engine.is_protected_path(&extra));
    assert!(!engine.is_protected_path(&temp.path().join("other.toml")));
    assert!(PolicyEngine::new(temp.path()).is_ok());
}
