//! Deny-first policy, canonical path containment, approvals, and exact session grants.

use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use harutal_config::XdgRoots;
use harutal_core::error::ToolError;
use harutal_core::ids::ToolName;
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
            | HostToolCall::ContextRecall(_)
            | HostToolCall::ContextSource(_)
            | HostToolCall::AgentsSpawnRlm(_)
            | HostToolCall::AgentsGetResult(_)
            | HostToolCall::AgentsCancel(_)
            | HostToolCall::AgentsSetResult(_)
            | HostToolCall::AgentsListModels(_)
            | HostToolCall::AgentsListAgents(_)
            | HostToolCall::SwarmPost(_)
            | HostToolCall::SwarmRead(_)
            | HostToolCall::SkillsLoad(_)
            | HostToolCall::SkillsSuggest(_)
            | HostToolCall::GitStatus(_)
            | HostToolCall::GitDiff(_)
            | HostToolCall::GitLog(_)
            | HostToolCall::GitShow(_) => Ok(PolicyDecision::Allow),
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
            HostToolCall::FsGrep(args) => match &args.paths {
                Some(paths) => self.evaluate_grep_paths(call, paths),
                None => self.evaluate_path(
                    call,
                    args.path.as_deref().unwrap_or("."),
                    PathAccess::Read,
                    mode,
                    grants,
                ),
            },
            HostToolCall::AstSearch(args) => match &args.paths {
                Some(paths) => self.evaluate_grep_paths(call, paths),
                None => self.evaluate_path(
                    call,
                    args.path.as_deref().unwrap_or("."),
                    PathAccess::Read,
                    mode,
                    grants,
                ),
            },
            HostToolCall::AstReplace(args) => {
                let access = if args.dry_run == Some(true) {
                    PathAccess::Read
                } else {
                    PathAccess::Write
                };
                match &args.paths {
                    Some(paths) => {
                        let mut first_ask = None;
                        for path in paths {
                            match self.evaluate_path(call, path, access, mode, grants)? {
                                PolicyDecision::Allow => {}
                                PolicyDecision::Deny { reason } => {
                                    return Ok(PolicyDecision::Deny { reason });
                                }
                                PolicyDecision::Ask { prompt, grant_key } => {
                                    if first_ask.is_none() {
                                        first_ask = Some((prompt, grant_key));
                                    }
                                }
                            }
                        }
                        if let Some((prompt, grant_key)) = first_ask {
                            Ok(PolicyDecision::Ask { prompt, grant_key })
                        } else {
                            Ok(PolicyDecision::Allow)
                        }
                    }
                    None => self.evaluate_path(
                        call,
                        args.path.as_deref().unwrap_or("."),
                        access,
                        mode,
                        grants,
                    ),
                }
            }
            HostToolCall::FsWrite(args) => {
                self.evaluate_path(call, &args.path, PathAccess::Write, mode, grants)
            }
            HostToolCall::FsEdit(args) => {
                self.evaluate_path(call, &args.path, PathAccess::Write, mode, grants)
            }
        }
    }

    /// Resolves `raw` and requires it to remain inside the canonical workspace root both
    /// lexically and after symlink resolution, rejecting escapes and protected credential
    /// paths with no approval path (ADR 0054). Returns the canonical target path.
    pub(crate) fn resolve_confined_path(
        &self,
        tool: &ToolName,
        raw: &str,
    ) -> Result<PathBuf, ToolError> {
        if raw.is_empty() {
            return Err(ToolError::Validation {
                message: "path must not be empty".to_owned(),
            });
        }
        let resolved = self.resolve_target(raw)?;
        if self.protected_paths.matches(&resolved.canonical) {
            return Err(ToolError::PermissionDenied {
                tool: tool.clone(),
                reason: "the Harutal credentials file is protected from file tools in all modes"
                    .to_owned(),
            });
        }
        if resolved.escaped_via_symlink
            || !resolved.inside_workspace
            || !resolved.lexical.starts_with(&self.workspace_root)
        {
            return Err(ToolError::PathEscape {
                path: resolved.canonical,
            });
        }
        Ok(resolved.canonical)
    }

    fn evaluate_grep_paths(
        &self,
        call: &HostToolCall,
        paths: &[String],
    ) -> Result<PolicyDecision, ToolError> {
        for raw in paths {
            self.resolve_confined_path(&call.tool_name(), raw)?;
        }
        Ok(PolicyDecision::Allow)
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
mod tests;
