//! Deny-first policy, canonical path containment, approvals, and exact session grants.

use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use harutal_config::XdgRoots;
use harutal_core::error::ToolError;
use harutal_core::policy::{
    ApprovalDecision, ApprovalPrompt, PermissionMode, PolicyDecision, SessionGrantKey,
};
use harutal_core::tools::{HostToolCall, ShellExecArgs};
use thiserror::Error;

/// Failure to construct a [`PolicyEngine`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PolicyError {
    /// The workspace root could not be canonicalized.
    #[error("workspace root {path:?} cannot be canonicalized: {message}")]
    WorkspaceRoot {
        /// The workspace root supplied by the caller.
        path: PathBuf,
        /// Underlying canonicalization error text.
        message: String,
    },
    /// The canonical workspace root exists but is not a directory.
    #[error("workspace root {path:?} is not a directory")]
    WorkspaceNotDirectory {
        /// The canonical workspace root that failed the directory check.
        path: PathBuf,
    },
}

/// Canonical resolution of one path argument against the workspace root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPath {
    requested: PathBuf,
    lexical: PathBuf,
    canonical: PathBuf,
    inside_workspace: bool,
    escaped_via_symlink: bool,
}

impl ResolvedPath {
    /// Returns the original path argument as supplied by the caller.
    #[must_use]
    pub fn requested(&self) -> &Path {
        &self.requested
    }

    /// Returns the lexically normalized path before symlink resolution.
    #[must_use]
    pub fn lexical(&self) -> &Path {
        &self.lexical
    }

    /// Returns the fully symlink-resolved canonical target path.
    #[must_use]
    pub fn canonical(&self) -> &Path {
        &self.canonical
    }

    /// Returns whether the canonical target is inside the canonical workspace root.
    #[must_use]
    pub fn inside_workspace(&self) -> bool {
        self.inside_workspace
    }

    /// Returns whether a lexically inside-workspace path resolved through symlinks outside it.
    #[must_use]
    pub fn escaped_via_symlink(&self) -> bool {
        self.escaped_via_symlink
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathAccess {
    Read,
    Write,
}

#[derive(Debug, Clone, Default)]
struct ProtectedPaths {
    raw: Vec<PathBuf>,
    canonical: Vec<PathBuf>,
    identities: Vec<(u64, u64)>,
}

impl ProtectedPaths {
    fn new(paths: &[PathBuf]) -> Self {
        let mut protected = Self::default();
        for path in paths {
            protected.add(path);
        }
        protected
    }

    fn add(&mut self, path: &Path) {
        let path = path.to_path_buf();
        if !self.raw.contains(&path) {
            self.raw.push(path.clone());
        }
        if let Ok(canonical) = resolve_symlinks(&normalize_lexical(&path))
            && !self.canonical.contains(&canonical)
        {
            self.canonical.push(canonical);
        }
        if let Ok(metadata) = fs::metadata(&path) {
            let identity = (metadata.dev(), metadata.ino());
            if !self.identities.contains(&identity) {
                self.identities.push(identity);
            }
        }
    }

    fn matches(&self, path: &Path) -> bool {
        if self.raw.iter().any(|protected| protected == path) {
            return true;
        }
        if self.canonical.iter().any(|protected| protected == path) {
            return true;
        }
        let candidate = canonical_candidate(path);
        if self
            .canonical
            .iter()
            .any(|protected| protected == &candidate)
            || self.raw.iter().any(|protected| protected == &candidate)
        {
            return true;
        }
        if let Ok(metadata) = fs::metadata(path) {
            let identity = (metadata.dev(), metadata.ino());
            if self.identities.contains(&identity) {
                return true;
            }
            let matches_live_identity =
                self.raw
                    .iter()
                    .chain(self.canonical.iter())
                    .any(|protected| {
                        fs::metadata(protected).is_ok_and(|protected_metadata| {
                            (protected_metadata.dev(), protected_metadata.ino()) == identity
                        })
                    });
            if matches_live_identity {
                return true;
            }
        }
        false
    }
}

/// Deny-first host policy engine with canonical workspace containment.
///
/// Hard denials (the protected credentials file, `.git` writes, symlink escapes, and read-only
/// mode) are always decided before any approval or exact session grant is consulted.
#[derive(Debug, Clone)]
pub struct PolicyEngine {
    workspace_root: PathBuf,
    protected_paths: ProtectedPaths,
}

impl PolicyEngine {
    /// Creates an engine for `workspace_root`, protecting the credentials file from `XDG_DATA_HOME`.
    ///
    /// This convenience constructor resolves XDG roots from the current process environment.
    /// Use [`Self::with_xdg_roots`] for deterministic, environment-independent construction.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyError`] when `workspace_root` cannot be canonicalized or is not a
    /// directory.
    pub fn new(workspace_root: impl AsRef<Path>) -> Result<Self, PolicyError> {
        let protected = XdgRoots::from_env()
            .map(|roots| vec![roots.credentials_file()])
            .unwrap_or_default();
        Self::with_protected_paths(workspace_root, protected)
    }

    /// Creates an engine from explicit XDG roots, protecting the credentials fallback file.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyError`] when `workspace_root` cannot be canonicalized or is not a
    /// directory.
    pub fn with_xdg_roots(
        workspace_root: impl AsRef<Path>,
        roots: &XdgRoots,
    ) -> Result<Self, PolicyError> {
        Self::with_protected_paths(workspace_root, [roots.credentials_file()])
    }

    /// Creates an engine with an explicit protected-path list.
    ///
    /// Paths are matched by raw path, canonical path, and existing file identity, mirroring
    /// the `AGENTS.md` protected-path pattern.
    ///
    /// # Errors
    ///
    /// Returns [`PolicyError`] when `workspace_root` cannot be canonicalized or is not a
    /// directory.
    pub fn with_protected_paths<I, P>(
        workspace_root: impl AsRef<Path>,
        protected_paths: I,
    ) -> Result<Self, PolicyError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let root = workspace_root.as_ref();
        let canonical = fs::canonicalize(root).map_err(|error| PolicyError::WorkspaceRoot {
            path: root.to_path_buf(),
            message: error.to_string(),
        })?;
        if !canonical.is_dir() {
            return Err(PolicyError::WorkspaceNotDirectory { path: canonical });
        }
        let protected: Vec<PathBuf> = protected_paths
            .into_iter()
            .map(|path| path.as_ref().to_path_buf())
            .collect();
        Ok(Self {
            workspace_root: canonical,
            protected_paths: ProtectedPaths::new(&protected),
        })
    }

    /// Returns a copy of this engine with one additional protected path.
    #[must_use]
    pub fn with_protected_path(mut self, path: impl AsRef<Path>) -> Self {
        self.protected_paths.add(path.as_ref());
        self
    }

    /// Returns the canonical workspace root.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Returns the configured protected paths as supplied to the constructor.
    #[must_use]
    pub fn protected_paths(&self) -> &[PathBuf] {
        &self.protected_paths.raw
    }

    /// Resolves one path argument relative to the workspace and rejects symlink escapes.
    ///
    /// `..` components are normalized before resolution and symlinks are resolved before the
    /// containment check. A path that is lexically inside the workspace but resolves through a
    /// symlink outside it is rejected in every permission mode.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::PathEscape`] for a symlink escape, [`ToolError::Validation`] when
    /// the path contains a NUL byte, and [`ToolError::Io`] when symlink resolution fails.
    pub fn resolve_path(&self, raw: &str) -> Result<ResolvedPath, ToolError> {
        let resolved = self.resolve_target(raw)?;
        if resolved.escaped_via_symlink {
            return Err(ToolError::PathEscape {
                path: resolved.canonical,
            });
        }
        Ok(resolved)
    }

    /// Returns whether `path` refers to a protected file such as the credentials file.
    #[must_use]
    pub fn is_protected_path(&self, path: &Path) -> bool {
        if path.is_absolute() {
            self.protected_paths.matches(path)
        } else {
            self.protected_paths
                .matches(&self.workspace_root.join(path))
        }
    }

    /// Returns whether `path` lies inside a `.git` directory and is write-protected.
    #[must_use]
    pub fn is_git_internal_path(&self, path: &Path) -> bool {
        self.is_git_internal(path)
    }

    /// Evaluates one host tool call under `mode`, honoring existing exact session grants.
    ///
    /// Hard denials are decided before approvals and grants: the protected credentials file
    /// (reads and writes), `.git` internals (writes), symlink escapes, and read-only mode.
    /// A matching session grant only satisfies the approval gate for the exact canonical call
    /// shown on the approval card.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::PathEscape`] for symlink escapes, [`ToolError::Validation`] for
    /// invalid path arguments, and [`ToolError::Io`] when symlink resolution fails.
    pub fn evaluate(
        &self,
        call: &HostToolCall,
        mode: PermissionMode,
        grants: &SessionGrantStore,
    ) -> Result<PolicyDecision, ToolError> {
        match call {
            HostToolCall::ContextStats(_)
            | HostToolCall::ContextCompact(_)
            | HostToolCall::ContextRecall(_) => Ok(PolicyDecision::Allow),
            HostToolCall::ShellExec(args) => self.evaluate_shell(call, args, mode, grants),
            HostToolCall::FsRead(args) => {
                self.evaluate_path(call, &args.path, PathAccess::Read, mode, grants)
            }
            HostToolCall::FsList(args) => self.evaluate_path(
                call,
                args.path.as_deref().unwrap_or("."),
                PathAccess::Read,
                mode,
                grants,
            ),
            HostToolCall::FsGlob(args) => self.evaluate_path(
                call,
                args.path.as_deref().unwrap_or("."),
                PathAccess::Read,
                mode,
                grants,
            ),
            HostToolCall::FsGrep(args) => self.evaluate_path(
                call,
                args.path.as_deref().unwrap_or("."),
                PathAccess::Read,
                mode,
                grants,
            ),
            HostToolCall::FsWrite(args) => {
                self.evaluate_path(call, &args.path, PathAccess::Write, mode, grants)
            }
            HostToolCall::FsEdit(args) => {
                self.evaluate_path(call, &args.path, PathAccess::Write, mode, grants)
            }
        }
    }

    fn resolve_target(&self, raw: &str) -> Result<ResolvedPath, ToolError> {
        if raw.contains('\0') {
            return Err(ToolError::Validation {
                message: "path contains a NUL byte".to_owned(),
            });
        }
        let requested = PathBuf::from(raw);
        let lexical = if requested.is_absolute() {
            normalize_lexical(&requested)
        } else {
            normalize_lexical(&self.workspace_root.join(&requested))
        };
        let canonical = resolve_symlinks(&lexical)?;
        let lexical_inside = lexical.starts_with(&self.workspace_root);
        let inside_workspace = canonical.starts_with(&self.workspace_root);
        let escaped_via_symlink = lexical_inside && !inside_workspace;
        Ok(ResolvedPath {
            requested,
            lexical,
            canonical,
            inside_workspace,
            escaped_via_symlink,
        })
    }

    fn evaluate_path(
        &self,
        call: &HostToolCall,
        raw_path: &str,
        access: PathAccess,
        mode: PermissionMode,
        grants: &SessionGrantStore,
    ) -> Result<PolicyDecision, ToolError> {
        let tool = call.tool_name();
        let resolved = self.resolve_target(raw_path)?;
        if self.protected_paths.matches(&resolved.canonical) {
            return Ok(deny(
                "the Harutal credentials file is protected from file tools in all modes",
            ));
        }
        if access == PathAccess::Write && self.is_git_internal(&resolved.canonical) {
            return Ok(deny("writes to .git internals are denied in all modes"));
        }
        if resolved.escaped_via_symlink {
            return Err(ToolError::PathEscape {
                path: resolved.canonical,
            });
        }
        if resolved.inside_workspace {
            return match access {
                PathAccess::Read => Ok(PolicyDecision::Allow),
                PathAccess::Write => match mode {
                    PermissionMode::ReadOnly => Ok(deny("read-only mode denies writes")),
                    PermissionMode::WorkspaceWrite | PermissionMode::DangerFullAccess => {
                        Ok(PolicyDecision::Allow)
                    }
                },
            };
        }
        match mode {
            PermissionMode::ReadOnly => Ok(deny(match access {
                PathAccess::Read => "read-only mode denies access outside the workspace",
                PathAccess::Write => "read-only mode denies writes outside the workspace",
            })),
            PermissionMode::DangerFullAccess => Ok(PolicyDecision::Allow),
            PermissionMode::WorkspaceWrite => {
                let reason = match access {
                    PathAccess::Read => "read outside the workspace",
                    PathAccess::Write => "write outside the workspace",
                };
                let grant_key = match access {
                    PathAccess::Read => SessionGrantKey::outside_workspace_read(
                        tool.clone(),
                        resolved.canonical.clone(),
                    ),
                    PathAccess::Write => SessionGrantKey::outside_workspace_write(
                        tool.clone(),
                        resolved.canonical.clone(),
                    ),
                };
                Ok(ask_or_grant(call, reason, grant_key, grants))
            }
        }
    }

    fn evaluate_shell(
        &self,
        call: &HostToolCall,
        args: &ShellExecArgs,
        mode: PermissionMode,
        grants: &SessionGrantStore,
    ) -> Result<PolicyDecision, ToolError> {
        let raw_cwd = args.cwd.as_deref().unwrap_or(".");
        let resolved = self.resolve_target(raw_cwd)?;
        if resolved.escaped_via_symlink {
            return Err(ToolError::PathEscape {
                path: resolved.canonical,
            });
        }
        match mode {
            PermissionMode::ReadOnly => Ok(deny("read-only mode denies shell execution")),
            PermissionMode::DangerFullAccess => Ok(PolicyDecision::Allow),
            PermissionMode::WorkspaceWrite => {
                let reason = if resolved.inside_workspace {
                    "run a shell command in the workspace"
                } else {
                    "run a shell command outside the workspace"
                };
                let grant_key =
                    SessionGrantKey::shell_exec(args.command.clone(), resolved.canonical);
                Ok(ask_or_grant(call, reason, grant_key, grants))
            }
        }
    }

    fn is_git_internal(&self, path: &Path) -> bool {
        let relative = path.strip_prefix(&self.workspace_root).unwrap_or(path);
        relative
            .components()
            .any(|component| component.as_os_str() == ".git")
    }
}

/// In-memory exact-call session grants, cleared on mode change and session end.
#[derive(Debug, Clone, Default)]
pub struct SessionGrantStore {
    grants: HashSet<SessionGrantKey>,
}

impl SessionGrantStore {
    /// Creates an empty grant store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one exact-call grant key.
    pub fn insert(&mut self, key: SessionGrantKey) {
        self.grants.insert(key);
    }

    /// Returns whether an exact-call grant key is present.
    #[must_use]
    pub fn contains(&self, key: &SessionGrantKey) -> bool {
        self.grants.contains(key)
    }

    /// Records the user decision for one approval prompt.
    ///
    /// Only [`ApprovalDecision::Session`] adds a grant; `Once` and `Deny` add nothing.
    pub fn record_decision(&mut self, decision: ApprovalDecision, key: SessionGrantKey) {
        if decision == ApprovalDecision::Session {
            self.insert(key);
        }
    }

    /// Removes every stored grant.
    pub fn clear(&mut self) {
        self.grants.clear();
    }

    /// Clears every stored grant when the permission mode changes.
    pub fn clear_on_mode_change(&mut self, previous: PermissionMode, current: PermissionMode) {
        if previous != current {
            self.clear();
        }
    }

    /// Clears every stored grant when the session ends.
    pub fn clear_on_session_end(&mut self) {
        self.clear();
    }

    /// Returns the number of stored grants.
    #[must_use]
    pub fn len(&self) -> usize {
        self.grants.len()
    }

    /// Returns whether no grants are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }
}

fn deny(reason: &str) -> PolicyDecision {
    PolicyDecision::Deny {
        reason: reason.to_owned(),
    }
}

fn ask_or_grant(
    call: &HostToolCall,
    reason: &str,
    grant_key: SessionGrantKey,
    grants: &SessionGrantStore,
) -> PolicyDecision {
    if grants.contains(&grant_key) {
        return PolicyDecision::Allow;
    }
    PolicyDecision::Ask {
        prompt: ApprovalPrompt {
            tool: call.tool_name(),
            call: call.clone(),
            reason: reason.to_owned(),
        },
        grant_key,
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

fn resolve_symlinks(path: &Path) -> Result<PathBuf, ToolError> {
    const MAX_SYMLINKS: usize = 40;
    let mut queue: VecDeque<OsString> = path
        .components()
        .map(|component| component.as_os_str().to_os_string())
        .collect();
    let mut resolved = PathBuf::new();
    let mut followed = 0usize;
    while let Some(component) = queue.pop_front() {
        let component_path = Path::new(&component);
        if component_path == Path::new("/") {
            resolved.push(Path::new("/"));
            continue;
        }
        if component_path == Path::new(".") {
            continue;
        }
        if component_path == Path::new("..") {
            resolved.pop();
            continue;
        }
        let candidate = resolved.join(component_path);
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                followed += 1;
                if followed > MAX_SYMLINKS {
                    return Err(ToolError::Io {
                        message: "too many levels of symbolic links".to_owned(),
                    });
                }
                let target = fs::read_link(&candidate).map_err(|error| ToolError::Io {
                    message: format!("cannot read symlink {}: {error}", candidate.display()),
                })?;
                if target.is_absolute() {
                    resolved.clear();
                }
                for target_component in target.components().rev() {
                    queue.push_front(target_component.as_os_str().to_os_string());
                }
            }
            _ => {
                resolved.push(component_path);
            }
        }
    }
    Ok(resolved)
}

fn canonical_candidate(path: &Path) -> PathBuf {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match fs::canonicalize(parent) {
        Ok(canonical_parent) => match path.file_name() {
            Some(name) => canonical_parent.join(name),
            None => path.to_path_buf(),
        },
        Err(_) => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use harutal_config::XdgRoots;
    use harutal_core::ids::{BlockId, ToolName};
    use harutal_core::tools::{
        ContextCompactArgs, ContextRecallArgs, ContextStatsArgs, FsEditArgs, FsGlobArgs,
        FsGrepArgs, FsListArgs, FsReadArgs, FsWriteArgs, HostToolCall, ShellExecArgs,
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
            HostToolCall::ContextStats(ContextStatsArgs { range: None }),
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
        let engine =
            PolicyEngine::with_protected_paths(temp.path(), Vec::<PathBuf>::new()).unwrap();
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
}
