//! Tests for active workspace tool descriptor assembly (`workspace_has_git`, `active_descriptors`).

use std::fs as stdfs;
use std::path::Path;

use super::*;

fn has_git_tools(descriptors: &[ToolDescriptor]) -> bool {
    descriptors
        .iter()
        .any(|d| d.name.as_ref().starts_with("git."))
}

fn has_agent_tools(descriptors: &[ToolDescriptor]) -> bool {
    descriptors
        .iter()
        .any(|d| d.name.as_ref().starts_with("agents.") || d.name.as_ref().starts_with("swarm."))
}

fn has_ast_tools(descriptors: &[ToolDescriptor]) -> bool {
    descriptors
        .iter()
        .any(|d| d.name.as_ref().starts_with("ast."))
}

fn expected_descriptors(
    workspace: &Path,
    subagents_enabled: bool,
    ast_tools_enabled: bool,
) -> Vec<ToolDescriptor> {
    let mut expected = fs::descriptors();
    expected.push(shell::shell_descriptor());
    if workspace.join(".git").exists() {
        expected.extend(git::descriptors());
    }
    if ast_tools_enabled && ast::ast_grep_available() {
        expected.extend(ast::descriptors());
    }
    expected.extend(context_read::descriptors());
    expected.extend(skills::descriptors());
    if subagents_enabled {
        expected.extend(agents::descriptors());
    }
    expected
}

#[test]
fn workspace_has_git_covers_git_dir_and_worktree_file_not_subdirs() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();

    let plain = root.join("plain");
    stdfs::create_dir_all(&plain).unwrap();
    assert!(!workspace_has_git(&plain));

    let repo = root.join("repo");
    let subdir = repo.join("crates/nested");
    stdfs::create_dir_all(repo.join(".git")).unwrap();
    stdfs::create_dir_all(&subdir).unwrap();
    assert!(workspace_has_git(&repo));
    assert!(!workspace_has_git(&subdir));

    let worktree = root.join("worktree");
    stdfs::create_dir_all(&worktree).unwrap();
    stdfs::write(
        worktree.join(".git"),
        "gitdir: /repo/.git/worktrees/worktree\n",
    )
    .unwrap();
    assert!(workspace_has_git(&worktree));

    // A missing path has no `.git` entry and returns false without panicking.
    assert!(!workspace_has_git(&root.join("missing")));
}

#[test]
fn active_descriptors_follow_workspace_git_and_subagent_flags() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let subdir = repo.join("sub");
    let worktree = temp.path().join("worktree");
    let plain = temp.path().join("plain");
    stdfs::create_dir_all(repo.join(".git")).unwrap();
    stdfs::create_dir_all(&subdir).unwrap();
    stdfs::create_dir_all(&worktree).unwrap();
    stdfs::write(worktree.join(".git"), "gitdir: elsewhere\n").unwrap();
    stdfs::create_dir_all(&plain).unwrap();

    for workspace in [&repo, &worktree, &subdir, &plain] {
        for subagents_enabled in [false, true] {
            for ast_tools_enabled in [false, true] {
                let active = active_descriptors(workspace, subagents_enabled, ast_tools_enabled);
                assert_eq!(
                    active,
                    expected_descriptors(workspace, subagents_enabled, ast_tools_enabled),
                    "unexpected descriptor list for {} (subagents={subagents_enabled}, ast={ast_tools_enabled})",
                    workspace.display()
                );
                assert_eq!(has_git_tools(&active), workspace_has_git(workspace));
                assert_eq!(
                    has_ast_tools(&active),
                    ast_tools_enabled && ast::ast_grep_available()
                );
                assert_eq!(has_agent_tools(&active), subagents_enabled);
                assert!(active.iter().any(|d| d.name.as_ref() == "fs.read"));
                assert!(active.iter().any(|d| d.name.as_ref() == "shell.exec"));
                assert!(active.iter().any(|d| d.name.as_ref() == "context.stats"));
            }
        }
    }
}
