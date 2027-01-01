//! Policy-checked built-in host tool pipeline.

use std::path::Path;

use harutal_core::tools::ToolDescriptor;

pub mod agents;
pub mod ast;
pub(crate) mod child_driver;
pub mod context_compact;
pub mod context_read;
pub mod fs;
pub mod git;
pub mod pipeline;
pub mod shell;
pub mod skills;

/// Returns whether `workspace` itself is a git repository or linked worktree root.
///
/// Linked `git worktree`s store `.git` as a file pointing into the main repository's
/// admin directory, so `.exists()` (rather than `.is_dir()`) accepts both. A plain
/// subdirectory inside an outer repository has no `.git` entry of its own and returns
/// `false` (ADR 0054 H1 Option A).
#[must_use]
pub fn workspace_has_git(workspace: &Path) -> bool {
    workspace.join(".git").exists()
}

/// Returns the active built-in host tool descriptors for `workspace`.
///
/// This is the single source of truth for the Monty runtime tool set: `git.*` is
/// advertised only when `workspace` has its own `.git` entry, `ast.*` only when
/// `ast_tools_enabled` is true and `ast-grep` (or verified `sg`) is on `PATH`, and
/// `agents.*`/`swarm.*` only when `subagents_enabled` is true.
#[must_use]
pub fn active_descriptors(
    workspace: &Path,
    subagents_enabled: bool,
    ast_tools_enabled: bool,
) -> Vec<ToolDescriptor> {
    let mut descriptors = fs::descriptors();
    descriptors.push(shell::shell_descriptor());
    if workspace_has_git(workspace) {
        descriptors.extend(git::descriptors());
    }
    if ast_tools_enabled && ast::ast_grep_available() {
        descriptors.extend(ast::descriptors());
    }
    descriptors.extend(context_read::descriptors());
    descriptors.extend(skills::descriptors());
    if subagents_enabled {
        descriptors.extend(agents::descriptors());
    }
    descriptors
}

#[cfg(test)]
mod tests;
