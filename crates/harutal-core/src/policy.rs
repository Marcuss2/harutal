//! Permission modes, approval prompts, and exact session grants.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::ids::{SessionId, ToolName};
use crate::tools::HostToolCall;

/// Session-wide permission mode (default `workspace-write`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Read-only access inside the workspace; writes, shell, and outside paths are denied.
    ReadOnly,
    /// Read and write inside the workspace; shell and outside paths require approval.
    #[default]
    WorkspaceWrite,
    /// Full access without approval prompts (explicit user choice, visible in the session header).
    DangerFullAccess,
}

impl PermissionMode {
    /// Returns the monotonically increasing privilege level (`0 = read-only`, `1 = workspace-write`,
    /// `2 = danger-full-access`).
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::ReadOnly => 0,
            Self::WorkspaceWrite => 1,
            Self::DangerFullAccess => 2,
        }
    }

    /// Returns `true` when `self` does not exceed `ceiling` (`self.rank() <= ceiling.rank()`).
    #[must_use]
    pub const fn is_within(self, ceiling: Self) -> bool {
        self.rank() <= ceiling.rank()
    }

    /// Returns the canonical kebab-case wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }

    /// Parses a canonical kebab-case permission mode string.
    #[must_use]
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim() {
            "read-only" => Some(Self::ReadOnly),
            "workspace-write" => Some(Self::WorkspaceWrite),
            "danger-full-access" => Some(Self::DangerFullAccess),
            _ => None,
        }
    }
}

/// Exact-call session grant key. A grant matches only identical canonical arguments.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionGrantKey {
    /// Exact `shell.exec` command string and resolved working directory.
    ShellExec {
        /// Exact command string bound by the grant (display may redact resolved secrets).
        command: String,
        /// Resolved canonical working directory.
        resolved_cwd: PathBuf,
    },
    /// Exact read tool and canonical path outside the workspace.
    OutsideWorkspaceRead {
        /// Tool that requested the read.
        tool: ToolName,
        /// Canonical target path.
        canonical_path: PathBuf,
    },
    /// Exact write tool and canonical path outside the workspace.
    OutsideWorkspaceWrite {
        /// Tool that requested the write.
        tool: ToolName,
        /// Canonical target path.
        canonical_path: PathBuf,
    },
}

impl SessionGrantKey {
    /// Creates an exact `shell.exec` grant key.
    #[must_use]
    pub fn shell_exec(command: impl Into<String>, resolved_cwd: impl Into<PathBuf>) -> Self {
        Self::ShellExec {
            command: command.into(),
            resolved_cwd: resolved_cwd.into(),
        }
    }

    /// Creates an exact outside-workspace read grant key.
    #[must_use]
    pub fn outside_workspace_read(tool: ToolName, canonical_path: PathBuf) -> Self {
        Self::OutsideWorkspaceRead {
            tool,
            canonical_path,
        }
    }

    /// Creates an exact outside-workspace write grant key.
    #[must_use]
    pub fn outside_workspace_write(tool: ToolName, canonical_path: PathBuf) -> Self {
        Self::OutsideWorkspaceWrite {
            tool,
            canonical_path,
        }
    }
}

/// Host-rendered approval card content. The UI renders this; tool output cannot construct it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPrompt {
    /// Canonical tool name.
    pub tool: ToolName,
    /// Exact typed call arguments without truncation.
    pub call: HostToolCall,
    /// Plain-language reason the approval is requested.
    pub reason: String,
}

/// Result of host policy evaluation for one tool call.
#[expect(
    clippy::large_enum_variant,
    reason = "the approval prompt is part of the public policy decision shape"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PolicyDecision {
    /// The call may execute without approval.
    Allow,
    /// The call is denied and never reaches the tool.
    Deny {
        /// Human-readable denial reason.
        reason: String,
    },
    /// The call requires explicit user approval; an existing exact grant satisfies the gate.
    Ask {
        /// Host-rendered approval prompt.
        prompt: ApprovalPrompt,
        /// Exact-call session grant key.
        grant_key: SessionGrantKey,
    },
}

/// User decision for a pending approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// Allow this one call only.
    Once,
    /// Allow this exact call for the rest of the session.
    Session,
    /// Deny this call.
    Deny,
}

/// Context supplied to a host tool executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolContext {
    /// Session that owns the call.
    pub session_id: SessionId,
    /// Canonical workspace root.
    pub workspace_root: PathBuf,
    /// Effective permission mode for the call.
    pub permission_mode: PermissionMode,
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::tools::{FsReadArgs, ShellExecArgs};

    #[test]
    fn permission_mode_defaults_to_workspace_write_and_serializes_kebab_case() {
        assert_eq!(PermissionMode::default(), PermissionMode::WorkspaceWrite);
        assert_eq!(
            serde_json::to_value(PermissionMode::ReadOnly).unwrap(),
            "read-only"
        );
        assert_eq!(
            serde_json::to_value(PermissionMode::WorkspaceWrite).unwrap(),
            "workspace-write"
        );
        assert_eq!(
            serde_json::to_value(PermissionMode::DangerFullAccess).unwrap(),
            "danger-full-access"
        );
        let parsed: PermissionMode = serde_json::from_str("\"danger-full-access\"").unwrap();
        assert_eq!(parsed, PermissionMode::DangerFullAccess);
    }

    #[test]
    fn shell_session_grant_matches_only_exact_command_and_cwd() {
        let base = SessionGrantKey::shell_exec("cargo test", "/work");
        let same = SessionGrantKey::shell_exec("cargo test", "/work");
        let other_command = SessionGrantKey::shell_exec("cargo test --all", "/work");
        let other_cwd = SessionGrantKey::shell_exec("cargo test", "/work/sub");

        assert_eq!(base, same);
        assert_ne!(base, other_command);
        assert_ne!(base, other_cwd);

        let mut grants = HashSet::new();
        grants.insert(base.clone());
        assert!(grants.contains(&same));
        assert!(!grants.contains(&other_command));
        assert!(!grants.contains(&other_cwd));
    }

    #[test]
    fn outside_workspace_grants_are_tool_and_path_specific() {
        let read = SessionGrantKey::outside_workspace_read(
            ToolName::try_new("fs.read").unwrap(),
            PathBuf::from("/etc/hosts"),
        );
        let write = SessionGrantKey::outside_workspace_write(
            ToolName::try_new("fs.read").unwrap(),
            PathBuf::from("/etc/hosts"),
        );
        assert_ne!(read, write);

        let mut grants = HashSet::new();
        grants.insert(read.clone());
        assert!(grants.contains(&SessionGrantKey::outside_workspace_read(
            ToolName::try_new("fs.read").unwrap(),
            PathBuf::from("/etc/hosts"),
        )));
        assert!(!grants.contains(&SessionGrantKey::outside_workspace_read(
            ToolName::try_new("fs.list").unwrap(),
            PathBuf::from("/etc/hosts"),
        )));
    }

    #[test]
    fn session_grant_key_serializes_typed_kind() {
        let key = SessionGrantKey::shell_exec("ls -la", "/work");
        let value = serde_json::to_value(&key).unwrap();
        assert_eq!(value["kind"], "shell_exec");
        assert_eq!(value["command"], "ls -la");
        assert_eq!(value["resolved_cwd"], "/work");
        let parsed: SessionGrantKey = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, key);

        let read = SessionGrantKey::outside_workspace_read(
            ToolName::try_new("fs.read").unwrap(),
            PathBuf::from("/tmp/x"),
        );
        let value = serde_json::to_value(&read).unwrap();
        assert_eq!(value["kind"], "outside_workspace_read");
        assert_eq!(value["tool"], "fs.read");
        assert_eq!(value["canonical_path"], "/tmp/x");
        let parsed: SessionGrantKey = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, read);
    }

    #[test]
    fn approval_decision_serializes_once_session_deny() {
        for (decision, expected) in [
            (ApprovalDecision::Once, "once"),
            (ApprovalDecision::Session, "session"),
            (ApprovalDecision::Deny, "deny"),
        ] {
            assert_eq!(serde_json::to_value(decision).unwrap(), expected);
            let parsed: ApprovalDecision =
                serde_json::from_str(&format!("\"{expected}\"")).unwrap();
            assert_eq!(parsed, decision);
        }
    }

    #[test]
    fn policy_decision_and_prompt_round_trip() {
        let call = HostToolCall::FsRead(FsReadArgs {
            end_line: None,
            force: None,
            path: "/outside/file".to_owned(),
            offset: None,
            limit: None,
        });
        let prompt = ApprovalPrompt {
            tool: ToolName::try_new("fs.read").unwrap(),
            call: call.clone(),
            reason: "Read outside the workspace".to_owned(),
        };
        let grant_key = SessionGrantKey::outside_workspace_read(
            ToolName::try_new("fs.read").unwrap(),
            PathBuf::from("/outside/file"),
        );
        let decision = PolicyDecision::Ask { prompt, grant_key };
        let value = serde_json::to_value(&decision).unwrap();
        assert_eq!(value["kind"], "ask");
        assert_eq!(value["prompt"]["tool"], "fs.read");
        assert_eq!(value["prompt"]["call"]["tool"], "fs.read");
        assert_eq!(value["prompt"]["call"]["args"]["path"], "/outside/file");
        assert_eq!(value["grant_key"]["kind"], "outside_workspace_read");
        let parsed: PolicyDecision = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, decision);

        assert_eq!(
            serde_json::to_value(PolicyDecision::Allow).unwrap(),
            serde_json::json!({ "kind": "allow" })
        );
        assert_eq!(
            serde_json::to_value(PolicyDecision::Deny {
                reason: "denied".to_owned()
            })
            .unwrap(),
            serde_json::json!({ "kind": "deny", "reason": "denied" })
        );
    }

    #[test]
    fn shell_call_serializes_in_approval_prompt() {
        let call = HostToolCall::ShellExec(ShellExecArgs {
            command: "rm -rf build".to_owned(),
            cwd: Some("/work".to_owned()),
            timeout_ms: None,
        });
        let prompt = ApprovalPrompt {
            tool: ToolName::try_new("shell.exec").unwrap(),
            call,
            reason: "Run a shell command".to_owned(),
        };
        let value = serde_json::to_value(&prompt).unwrap();
        assert_eq!(value["call"]["args"]["command"], "rm -rf build");
        assert_eq!(value["call"]["args"]["cwd"], "/work");
    }
}
