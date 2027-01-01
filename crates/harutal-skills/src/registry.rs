//! Pinned Git repository skill registry provider.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use harutal_config::{ConfigError, ConfigStore, ConfigV1, XdgRoots};
use harutal_core::ids::{MillisTimestamp, Sha256Digest};
use harutal_core::skills::{
    DiscoverSkillStatus, DiscoverableSkill, GitSkillRepoConfig, GitSkillRepoId, GitSkillRepoUrl,
    GitSkillRepoView, SkillName, SkillOrigin, SkillPreviewDocument, SkillScope, SkillStatus,
    SkillSummary,
};
use harutal_core::subagent::GitCommitOid;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value};

use crate::bundle::{
    MAX_SKILL_FILE_BYTES, SKILL_FILE_NAME, read_file_no_follow, validate_bundle,
    validate_bundle_and_scan,
};
use crate::discovery::{NATIVE_GLOBAL_RANK, PROJECT_RANK, SkillsEngine};
use crate::error::SkillError;
use crate::fsutil;
use crate::ledger::{SkillInstallRecord, SkillLedger};
use crate::linter;
use crate::scanner;

/// Explicit timeout applied to every Git subprocess.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum depth searched for skill bundles inside a repository checkout.
const MAX_REPO_SKILL_DEPTH: usize = 4;

/// Registry provider interface used by the host skill browser.
pub trait SkillRegistryProvider {
    /// Lists subscribed repositories with pinned SHAs and discovered skills.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError`] when configuration or cached checkouts cannot be read.
    fn list_repos(&self) -> Result<Vec<GitSkillRepoView>, SkillError>;

    /// Validates, clones, pins, and persists a new repository subscription.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::InvalidRepoUrl`] for rejected URLs, or clone/config errors.
    fn add_repo(&self, url: &str, label: Option<&str>) -> Result<GitSkillRepoView, SkillError>;

    /// Removes a repository subscription without touching installed skills or cache.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::RepoNotFound`] when absent, or config errors.
    fn remove_repo(&self, repo_id: &str) -> Result<(), SkillError>;

    /// Checks upstream HEADs non-destructively without modifying config, cache, or installed files.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::RepoNotFound`] or Git errors.
    fn check_updates(&self, repo_id: Option<&str>) -> Result<Vec<GitSkillRepoView>, SkillError>;

    /// Validates, scans, installs, and logs one skill from a pinned repository checkout.
    ///
    /// # Errors
    ///
    /// Returns scan, validation, trust, Git, or IO errors.
    fn install(
        &self,
        repo_id: &str,
        skill_name: &SkillName,
        scope: SkillScope,
        workspace: Option<&Path>,
    ) -> Result<SkillSummary, SkillError>;
}

/// Git-backed skill registry provider storing subscriptions in `config.toml`.
#[derive(Debug, Clone)]
pub struct GitRepoSkillProvider {
    xdg: XdgRoots,
    config_store: ConfigStore,
}

impl GitRepoSkillProvider {
    /// Creates a provider using `xdg` roots and `config_store`.
    #[must_use]
    pub fn new(xdg: XdgRoots, config_store: ConfigStore) -> Self {
        Self { xdg, config_store }
    }

    /// Lists subscribed repositories.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError`] when configuration or cached checkouts cannot be read.
    pub fn list_repos(&self) -> Result<Vec<GitSkillRepoView>, SkillError> {
        list_repos_impl(self)
    }

    /// Adds a repository subscription.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::InvalidRepoUrl`] for rejected URLs, or clone/config errors.
    pub fn add_repo(&self, url: &str, label: Option<&str>) -> Result<GitSkillRepoView, SkillError> {
        add_repo_impl(self, url, label)
    }

    /// Removes a repository subscription.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::RepoNotFound`] when absent, or config errors.
    pub fn remove_repo(&self, repo_id: &str) -> Result<(), SkillError> {
        remove_repo_impl(self, repo_id)
    }

    /// Checks upstream HEADs without modifying state.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::RepoNotFound`] or Git errors.
    pub fn check_updates(
        &self,
        repo_id: Option<&str>,
    ) -> Result<Vec<GitSkillRepoView>, SkillError> {
        check_updates_impl(self, repo_id)
    }

    /// Installs one skill from a pinned repository checkout.
    ///
    /// # Errors
    ///
    /// Returns scan, validation, trust, Git, or IO errors.
    pub fn install(
        &self,
        repo_id: &str,
        skill_name: &SkillName,
        scope: SkillScope,
        workspace: Option<&Path>,
    ) -> Result<SkillSummary, SkillError> {
        install_impl(self, repo_id, skill_name, scope, workspace)
    }

    /// Loads a read-only preview of one skill's `SKILL.md` from a pinned repository checkout.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::RepoNotFound`], [`SkillError::SkillNotFoundInRepo`], path-escape,
    /// validation, Git, or IO errors.
    pub fn preview_skill(
        &self,
        repo_id: &GitSkillRepoId,
        skill_name: &SkillName,
    ) -> Result<SkillPreviewDocument, SkillError> {
        preview_skill_impl(self, repo_id, skill_name)
    }

    pub(crate) fn cache_dir_for(&self, repo_id: &GitSkillRepoId) -> PathBuf {
        let slug: String = repo_id
            .as_ref()
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                    ch
                } else {
                    '-'
                }
            })
            .collect();
        let slug = slug.trim_matches('-');
        let slug: String = slug.chars().take(32).collect();
        let digest = Sha256Digest::from_bytes(repo_id.as_ref().as_bytes()).to_hex();
        let name = if slug.is_empty() {
            format!("repo-{}", &digest[..16])
        } else {
            format!("{slug}-{}", &digest[..16])
        };
        self.xdg.skills_repo_cache_dir().join(name)
    }
}

impl SkillRegistryProvider for GitRepoSkillProvider {
    fn list_repos(&self) -> Result<Vec<GitSkillRepoView>, SkillError> {
        list_repos_impl(self)
    }

    fn add_repo(&self, url: &str, label: Option<&str>) -> Result<GitSkillRepoView, SkillError> {
        add_repo_impl(self, url, label)
    }

    fn remove_repo(&self, repo_id: &str) -> Result<(), SkillError> {
        remove_repo_impl(self, repo_id)
    }

    fn check_updates(&self, repo_id: Option<&str>) -> Result<Vec<GitSkillRepoView>, SkillError> {
        check_updates_impl(self, repo_id)
    }

    fn install(
        &self,
        repo_id: &str,
        skill_name: &SkillName,
        scope: SkillScope,
        workspace: Option<&Path>,
    ) -> Result<SkillSummary, SkillError> {
        install_impl(self, repo_id, skill_name, scope, workspace)
    }
}

fn list_repos_impl(provider: &GitRepoSkillProvider) -> Result<Vec<GitSkillRepoView>, SkillError> {
    let config = provider.config_store.load()?.into_config();
    let mut views = Vec::with_capacity(config.skills.repos.len());
    for repo in &config.skills.repos {
        let state = read_repo_check_state(provider, &repo.id);
        views.push(build_view(
            provider,
            repo,
            state.as_ref().and_then(|state| state.upstream_sha),
            state.as_ref().is_some_and(|state| state.update_available),
            state.as_ref().and_then(|state| state.last_checked_at),
        ));
    }
    Ok(views)
}

fn add_repo_impl(
    provider: &GitRepoSkillProvider,
    url: &str,
    label: Option<&str>,
) -> Result<GitSkillRepoView, SkillError> {
    let validated_url =
        GitSkillRepoUrl::try_new(url.to_owned()).map_err(|error| SkillError::InvalidRepoUrl {
            reason: error.to_string(),
        })?;
    if let Some(label) = label
        && (label.trim().is_empty() || label.chars().any(char::is_control))
    {
        return Err(SkillError::InvalidInput {
            reason: "repository label must be a non-empty single line".to_owned(),
        });
    }
    let config = provider.config_store.load()?.into_config();
    let id = derive_unique_repo_id(validated_url.as_ref(), &config)?;
    let cache = provider.cache_dir_for(&id);
    let parent = cache.parent().unwrap_or_else(|| Path::new("."));
    fsutil::ensure_dir(parent)?;
    let temporary = fsutil::temp_sibling(&cache, "repo");
    let clone_args = vec![
        OsString::from("clone"),
        OsString::from("--depth"),
        OsString::from("1"),
        OsString::from("--"),
        OsString::from(validated_url.as_ref()),
        temporary.as_os_str().to_os_string(),
    ];
    if let Err(error) = run_git("clone", &clone_args) {
        cleanup_temp(&temporary);
        return Err(error);
    }
    let head = match rev_parse_head(&temporary) {
        Ok(head) => head,
        Err(error) => {
            cleanup_temp(&temporary);
            return Err(error);
        }
    };
    if let Err(error) = replace_cache_dir(&temporary, &cache) {
        cleanup_temp(&temporary);
        return Err(error);
    }
    let repo_config = GitSkillRepoConfig {
        id,
        url: validated_url,
        label: label.map(str::to_owned),
        pinned_sha: Some(head),
    };
    if let Err(error) = append_repo_config(&provider.config_store, &repo_config) {
        cleanup_temp(&cache);
        return Err(error);
    }
    Ok(build_view(provider, &repo_config, None, false, None))
}

fn remove_repo_impl(provider: &GitRepoSkillProvider, repo_id: &str) -> Result<(), SkillError> {
    let config = provider.config_store.load()?.into_config();
    if !config
        .skills
        .repos
        .iter()
        .any(|repo| repo.id.as_ref() == repo_id)
    {
        return Err(SkillError::RepoNotFound {
            id: repo_id.to_owned(),
        });
    }
    provider.config_store.edit(|document| {
        if remove_repo_from_document(document, repo_id) {
            Ok(())
        } else {
            Err(ConfigError::Edit {
                path: "skills.repos".to_owned(),
                message: format!("repository `{repo_id}` not found"),
            })
        }
    })?;
    Ok(())
}

fn check_updates_impl(
    provider: &GitRepoSkillProvider,
    repo_id: Option<&str>,
) -> Result<Vec<GitSkillRepoView>, SkillError> {
    let config = provider.config_store.load()?.into_config();
    let repos: Vec<&GitSkillRepoConfig> = match repo_id {
        Some(wanted) => vec![
            config
                .skills
                .repos
                .iter()
                .find(|repo| repo.id.as_ref() == wanted)
                .ok_or_else(|| SkillError::RepoNotFound {
                    id: wanted.to_owned(),
                })?,
        ],
        None => config.skills.repos.iter().collect(),
    };
    let now = MillisTimestamp::new(jiff::Timestamp::now());
    let mut views = Vec::with_capacity(repos.len());
    for repo in repos {
        let upstream = match ls_remote_head(repo.url.as_ref()) {
            Ok(upstream) => Some(upstream),
            Err(error) => {
                tracing::warn!(repo = %repo.id, error = %error, "update check failed for repository");
                None
            }
        };
        let update_available = upstream
            .zip(repo.pinned_sha)
            .is_some_and(|(upstream, pinned)| pinned != upstream);
        if let Some(upstream) = upstream {
            write_repo_check_state(
                provider,
                &repo.id,
                Some(upstream),
                update_available,
                Some(now),
            );
        }
        views.push(build_view(
            provider,
            repo,
            upstream,
            update_available,
            Some(now),
        ));
    }
    Ok(views)
}

fn preview_skill_impl(
    provider: &GitRepoSkillProvider,
    repo_id: &GitSkillRepoId,
    skill_name: &SkillName,
) -> Result<SkillPreviewDocument, SkillError> {
    let config = provider.config_store.load()?.into_config();
    let repo = config
        .skills
        .repos
        .iter()
        .find(|repo| repo.id == *repo_id)
        .cloned()
        .ok_or_else(|| SkillError::RepoNotFound {
            id: repo_id.to_string(),
        })?;
    let pinned = repo.pinned_sha.ok_or_else(|| SkillError::InvalidInput {
        reason: "repo has no pinned commit; add the repository again".to_owned(),
    })?;
    let cache = ensure_cache_checkout(provider, &repo, pinned)?;
    let skills = discover_repo_skills(&cache, Some(pinned), &provider.xdg);
    let found = skills
        .into_iter()
        .find(|skill| skill.name == *skill_name)
        .ok_or_else(|| SkillError::SkillNotFoundInRepo {
            name: skill_name.to_string(),
        })?;
    let relative = PathBuf::from(&found.path);
    if found.path != "." {
        for component in relative.components() {
            if !matches!(component, Component::Normal(_)) {
                return Err(SkillError::PathEscape {
                    path: cache.join(&relative),
                });
            }
        }
    }
    let mut staged_root: Option<PathBuf> = None;
    let source = if found.path == "." {
        let staging = fsutil::temp_sibling(&cache, "root-skill-preview");
        if let Err(error) = stage_root_skill_bundle(&cache, &staging) {
            cleanup_temp(&staging);
            return Err(error);
        }
        staged_root = Some(staging.clone());
        staging
    } else {
        cache.join(&relative)
    };
    let result = (|| {
        let validated = validate_bundle(&source)?;
        let skill_md_path = source.join(SKILL_FILE_NAME);
        let bytes = read_file_no_follow(&skill_md_path, MAX_SKILL_FILE_BYTES)?;
        let raw_markdown = String::from_utf8(bytes).map_err(|_utf8| SkillError::InvalidBundle {
            reason: format!("{SKILL_FILE_NAME} is not valid UTF-8"),
        })?;
        let location = if found.path == "." {
            SKILL_FILE_NAME.to_owned()
        } else {
            format!("{}/{SKILL_FILE_NAME}", found.path)
        };
        let files = validated
            .files
            .into_iter()
            .map(|file| file.relative_path)
            .collect();
        Ok(SkillPreviewDocument {
            name: validated.parsed.frontmatter.name,
            description: validated.parsed.frontmatter.description,
            source_label: format!("Git repo · {} @ {}", repo.id, pinned.short_hex()),
            location,
            raw_markdown,
            body: validated.parsed.body,
            files,
        })
    })();
    if let Some(staging) = &staged_root {
        cleanup_temp(staging);
    }
    result
}

fn install_impl(
    provider: &GitRepoSkillProvider,
    repo_id: &str,
    skill_name: &SkillName,
    scope: SkillScope,
    workspace: Option<&Path>,
) -> Result<SkillSummary, SkillError> {
    let config = provider.config_store.load()?.into_config();
    let repo = config
        .skills
        .repos
        .iter()
        .find(|repo| repo.id.as_ref() == repo_id)
        .cloned()
        .ok_or_else(|| SkillError::RepoNotFound {
            id: repo_id.to_owned(),
        })?;
    let pinned = repo.pinned_sha.ok_or_else(|| SkillError::InvalidInput {
        reason: "repo has no pinned commit; run repo_add".to_owned(),
    })?;
    let cache = ensure_cache_checkout(provider, &repo, pinned)?;
    let skills = discover_repo_skills(&cache, Some(pinned), &provider.xdg);
    let found = skills
        .into_iter()
        .find(|skill| skill.name == *skill_name)
        .ok_or_else(|| SkillError::SkillNotFoundInRepo {
            name: skill_name.to_string(),
        })?;
    let relative = PathBuf::from(&found.path);
    if found.path != "." {
        for component in relative.components() {
            if !matches!(component, Component::Normal(_)) {
                return Err(SkillError::PathEscape {
                    path: cache.join(&relative),
                });
            }
        }
    }
    let mut staged_root: Option<PathBuf> = None;
    let source = if found.path == "." {
        let staging = fsutil::temp_sibling(&cache, "root-skill");
        if let Err(error) = stage_root_skill_bundle(&cache, &staging) {
            cleanup_temp(&staging);
            return Err(error);
        }
        staged_root = Some(staging.clone());
        staging
    } else {
        cache.join(&relative)
    };
    let validated = match validate_bundle_and_scan(&source, Some(skill_name.as_ref())) {
        Ok(validated) => validated,
        Err(error) => {
            if let Some(staging) = &staged_root {
                cleanup_temp(staging);
            }
            return Err(error);
        }
    };
    let engine = SkillsEngine::new(provider.xdg.clone());
    let install_result = engine.install_bundle_from_dir_with_config(
        &config,
        &source,
        skill_name,
        scope,
        workspace,
        None,
        Some("replaced by repo install".to_owned()),
    );
    if let Some(staging) = &staged_root {
        cleanup_temp(staging);
    }
    let (target_path, bundle_sha256, previous_sha256) = install_result?;
    let ledger = SkillLedger::new(
        provider.xdg.skill_approvals_ledger_path(),
        provider.xdg.skill_installs_ledger_path(),
    );
    let record = SkillInstallRecord {
        repo_id: repo.id.clone(),
        repo_url: repo.url.clone(),
        skill_name: skill_name.clone(),
        commit_sha: pinned,
        scope,
        target_path: target_path.clone(),
        bundle_sha256,
        previous_sha256,
        installed_at: MillisTimestamp::new(jiff::Timestamp::now()),
    };
    ledger.append_install(&record)?;
    let origin = match scope {
        SkillScope::Project => SkillOrigin::Project,
        SkillScope::Global => SkillOrigin::NativeGlobal,
    };
    let rank = match scope {
        SkillScope::Project => PROJECT_RANK,
        SkillScope::Global => NATIVE_GLOBAL_RANK,
    };
    let lint_findings = linter::lint_skill(&validated.parsed, &validated);
    let scan_findings = scanner::scan_validated_bundle(&validated)?;
    let frontmatter = &validated.parsed.frontmatter;
    Ok(SkillSummary {
        name: frontmatter.name.clone(),
        description: frontmatter.description.clone(),
        scope,
        origin,
        status: SkillStatus::Enabled,
        rank,
        path: target_path,
        read_only: false,
        model_invocable: !frontmatter.disable_model_invocation,
        user_invocable: frontmatter.user_invocable,
        lint_findings,
        scan_findings,
    })
}

fn build_view(
    provider: &GitRepoSkillProvider,
    repo: &GitSkillRepoConfig,
    upstream_sha: Option<GitCommitOid>,
    update_available: bool,
    last_checked_at: Option<MillisTimestamp>,
) -> GitSkillRepoView {
    let cache = provider.cache_dir_for(&repo.id);
    let mut skills = Vec::new();
    if cache.is_dir() {
        let head = rev_parse_head(&cache).ok();
        let usable = match (repo.pinned_sha, head) {
            (Some(pinned), Some(head)) => head == pinned,
            (None, Some(_)) => true,
            _ => false,
        };
        if usable {
            let commit = repo.pinned_sha.or(head);
            skills = discover_repo_skills(&cache, commit, &provider.xdg);
        }
    }
    GitSkillRepoView {
        id: repo.id.clone(),
        url: repo.url.clone(),
        label: repo.label.clone(),
        pinned_sha: repo.pinned_sha,
        upstream_sha,
        update_available,
        skills,
        last_checked_at,
    }
}

fn ensure_cache_checkout(
    provider: &GitRepoSkillProvider,
    repo: &GitSkillRepoConfig,
    pinned: GitCommitOid,
) -> Result<PathBuf, SkillError> {
    let cache = provider.cache_dir_for(&repo.id);
    if cache.is_dir() && rev_parse_head(&cache).ok() == Some(pinned) {
        reset_and_clean_checkout(&cache, &pinned)?;
        return Ok(cache);
    }
    let parent = cache.parent().unwrap_or_else(|| Path::new("."));
    fsutil::ensure_dir(parent)?;
    let temporary = fsutil::temp_sibling(&cache, "checkout");
    let pinned_hex = pinned.to_hex();
    let url = repo.url.as_ref();
    let shallow = vec![
        OsString::from("clone"),
        OsString::from("--no-checkout"),
        OsString::from("--depth"),
        OsString::from("1"),
        OsString::from("--"),
        OsString::from(url),
        temporary.as_os_str().to_os_string(),
    ];
    let mut ready = false;
    if run_git("clone", &shallow).is_ok() {
        let head = rev_parse_head(&temporary).ok();
        if head == Some(pinned) {
            if checkout_commit(&temporary, &pinned_hex).is_ok()
                && rev_parse_head(&temporary).ok() == Some(pinned)
            {
                ready = true;
            }
        } else {
            let fetch_args = vec![
                OsString::from("-C"),
                temporary.as_os_str().to_os_string(),
                OsString::from("fetch"),
                OsString::from("--depth"),
                OsString::from("1"),
                OsString::from("origin"),
                OsString::from(&pinned_hex),
            ];
            if run_git("fetch", &fetch_args).is_ok()
                && checkout_commit(&temporary, &pinned_hex).is_ok()
                && rev_parse_head(&temporary).ok() == Some(pinned)
            {
                ready = true;
            }
        }
    }
    if !ready {
        cleanup_temp(&temporary);
        let full_clone = vec![
            OsString::from("clone"),
            OsString::from("--no-checkout"),
            OsString::from("--"),
            OsString::from(url),
            temporary.as_os_str().to_os_string(),
        ];
        if let Err(error) = run_git("clone", &full_clone) {
            cleanup_temp(&temporary);
            return Err(error);
        }
        if let Err(error) = checkout_commit(&temporary, &pinned_hex) {
            cleanup_temp(&temporary);
            return Err(error);
        }
        let head = match rev_parse_head(&temporary) {
            Ok(head) => head,
            Err(error) => {
                cleanup_temp(&temporary);
                return Err(error);
            }
        };
        if head != pinned {
            cleanup_temp(&temporary);
            return Err(SkillError::Git {
                message: format!(
                    "cached checkout HEAD {head} does not match pinned commit {pinned}"
                ),
            });
        }
    }
    if let Err(error) = replace_cache_dir(&temporary, &cache) {
        cleanup_temp(&temporary);
        return Err(error);
    }
    Ok(cache)
}

fn checkout_commit(directory: &Path, commit: &str) -> Result<(), SkillError> {
    let args = vec![
        OsString::from("-C"),
        directory.as_os_str().to_os_string(),
        OsString::from("checkout"),
        OsString::from("--detach"),
        OsString::from(commit),
    ];
    run_git("checkout", &args)?;
    let clean_args = vec![
        OsString::from("-C"),
        directory.as_os_str().to_os_string(),
        OsString::from("clean"),
        OsString::from("-fdx"),
    ];
    let _ignored = run_git("clean", &clean_args);
    Ok(())
}

fn rev_parse_head(directory: &Path) -> Result<GitCommitOid, SkillError> {
    let args = vec![
        OsString::from("-C"),
        directory.as_os_str().to_os_string(),
        OsString::from("rev-parse"),
        OsString::from("HEAD"),
    ];
    let output = run_git("rev-parse", &args)?;
    GitCommitOid::from_hex(output.trim()).map_err(|error| SkillError::Git {
        message: format!("invalid commit SHA from git: {error}"),
    })
}

fn ls_remote_head(url: &str) -> Result<GitCommitOid, SkillError> {
    let args = vec![
        OsString::from("ls-remote"),
        OsString::from("--"),
        OsString::from(url),
        OsString::from("HEAD"),
    ];
    let output = run_git("ls-remote", &args)?;
    let token = output
        .lines()
        .find_map(|line| line.split_whitespace().next())
        .ok_or_else(|| SkillError::Git {
            message: "git ls-remote returned no HEAD commit".to_owned(),
        })?;
    GitCommitOid::from_hex(token).map_err(|error| SkillError::Git {
        message: format!("invalid upstream commit SHA: {error}"),
    })
}

fn run_git(operation: &str, args: &[OsString]) -> Result<String, SkillError> {
    let mut command = Command::new("git");
    command.arg("-c").arg("core.hooksPath=/dev/null");
    command.args(args);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
    ] {
        command.env_remove(key);
    }
    command.env("GIT_TERMINAL_PROMPT", "0");
    command.env("GIT_ASKPASS", "/bin/true");
    command.env("GIT_PAGER", "cat");
    command.env("PAGER", "cat");
    command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    command.env("LC_ALL", "C");
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.process_group(0);
    let mut child = command.spawn().map_err(|error| SkillError::Git {
        message: format!("failed to spawn git {operation}: {error}"),
    })?;
    let child_id = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    if let Some(mut pipe) = stdout {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ignored = pipe.by_ref().take(4 * 1024 * 1024).read_to_end(&mut buffer);
            let _ignored = out_tx.send(buffer);
        });
    } else {
        let _ignored = out_tx.send(Vec::new());
    }
    if let Some(mut pipe) = stderr {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ignored = pipe.by_ref().take(4 * 1024 * 1024).read_to_end(&mut buffer);
            let _ignored = err_tx.send(buffer);
        });
    } else {
        let _ignored = err_tx.send(Vec::new());
    }
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= GIT_TIMEOUT {
                    kill_process_group(child_id);
                    drop(child.kill());
                    drop(child.wait());
                    return Err(SkillError::GitTimeout {
                        operation: operation.to_owned(),
                    });
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                kill_process_group(child_id);
                drop(child.kill());
                drop(child.wait());
                return Err(SkillError::Git {
                    message: format!("git {operation} wait failed: {error}"),
                });
            }
        }
    };
    let remaining = GIT_TIMEOUT.saturating_sub(started.elapsed());
    let Ok(stdout) = out_rx.recv_timeout(remaining) else {
        kill_process_group(child_id);
        return Err(SkillError::GitTimeout {
            operation: format!("{operation} stdout"),
        });
    };
    let Ok(stderr) = err_rx.recv_timeout(Duration::from_secs(1)) else {
        kill_process_group(child_id);
        return Err(SkillError::GitTimeout {
            operation: format!("{operation} stderr"),
        });
    };
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        let stdout = String::from_utf8_lossy(&stdout);
        return Err(SkillError::Git {
            message: format!(
                "git {operation} failed: {}",
                sanitize_git_text(&stderr, &stdout)
            ),
        });
    }
    String::from_utf8(stdout).map_err(|error| SkillError::Git {
        message: format!("git {operation} produced non-UTF-8 output: {error}"),
    })
}

fn kill_process_group(child_id: u32) {
    if let Ok(pid) = i32::try_from(child_id) {
        let _ignored = killpg(Pid::from_raw(pid), Signal::SIGKILL);
    }
}

fn sanitize_git_text(stderr: &str, stdout: &str) -> String {
    let source = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    let mut cleaned: String = source
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    cleaned = scrub_url_credentials(&cleaned);
    cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() > 400 {
        cleaned = cleaned.chars().take(400).collect();
    }
    if cleaned.is_empty() {
        "unknown git failure".to_owned()
    } else {
        cleaned
    }
}

fn replace_cache_dir(temporary: &Path, cache: &Path) -> Result<(), SkillError> {
    match fs::symlink_metadata(cache) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(SkillError::SymlinkRejected {
                    path: cache.to_path_buf(),
                });
            }
            fsutil::remove_dir_safe(cache)?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(source) => {
            return Err(SkillError::Io {
                path: cache.to_path_buf(),
                source,
            });
        }
    }
    if let Err(source) = fs::rename(temporary, cache) {
        cleanup_temp(temporary);
        return Err(SkillError::Io {
            path: cache.to_path_buf(),
            source,
        });
    }
    Ok(())
}

fn cleanup_temp(path: &Path) {
    if path.exists() {
        drop(fsutil::remove_dir_safe(path));
    }
}

fn scrub_url_credentials(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("://") {
        output.push_str(&rest[..index + 3]);
        let after = &rest[index + 3..];
        if let Some(at) = after.find('@') {
            let authority_prefix = &after[..at];
            if !authority_prefix.contains('/') && !authority_prefix.contains(char::is_whitespace) {
                output.push_str("[REDACTED]@");
                rest = &after[at + 1..];
                continue;
            }
        }
        rest = after;
    }
    output.push_str(rest);
    output
}

fn reset_and_clean_checkout(directory: &Path, pinned: &GitCommitOid) -> Result<(), SkillError> {
    let pinned_hex = pinned.to_hex();
    let reset_args = vec![
        OsString::from("-C"),
        directory.as_os_str().to_os_string(),
        OsString::from("reset"),
        OsString::from("--hard"),
        OsString::from(&pinned_hex),
    ];
    run_git("reset", &reset_args)?;
    let clean_args = vec![
        OsString::from("-C"),
        directory.as_os_str().to_os_string(),
        OsString::from("clean"),
        OsString::from("-fdx"),
    ];
    run_git("clean", &clean_args)?;
    Ok(())
}

fn stage_root_skill_bundle(cache: &Path, staging: &Path) -> Result<(), SkillError> {
    fsutil::ensure_dir(staging)?;
    let skill_md = cache.join("SKILL.md");
    let bytes = crate::bundle::read_file_no_follow(&skill_md, 256 * 1024)?;
    fsutil::write_atomic(&staging.join("SKILL.md"), &bytes)?;
    for directory in ["references", "scripts", "assets"] {
        let source = cache.join(directory);
        match fs::symlink_metadata(&source) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                fsutil::copy_dir_safe(&source, &staging.join(directory))?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(source_error) => {
                return Err(SkillError::Io {
                    path: source,
                    source: source_error,
                });
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct RepoCheckState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upstream_sha: Option<GitCommitOid>,
    update_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_checked_at: Option<MillisTimestamp>,
}

fn repo_state_path(provider: &GitRepoSkillProvider, repo_id: &GitSkillRepoId) -> PathBuf {
    let cache = provider.cache_dir_for(repo_id);
    let name = cache
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("repo");
    provider
        .xdg
        .skills_repo_cache_dir()
        .join(format!("{name}.state.json"))
}

fn read_repo_check_state(
    provider: &GitRepoSkillProvider,
    repo_id: &GitSkillRepoId,
) -> Option<RepoCheckState> {
    let path = repo_state_path(provider, repo_id);
    let bytes = crate::bundle::read_file_no_follow(&path, 64 * 1024).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_repo_check_state(
    provider: &GitRepoSkillProvider,
    repo_id: &GitSkillRepoId,
    upstream_sha: Option<GitCommitOid>,
    update_available: bool,
    last_checked_at: Option<MillisTimestamp>,
) {
    let path = repo_state_path(provider, repo_id);
    let state = RepoCheckState {
        upstream_sha,
        update_available,
        last_checked_at,
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&state) {
        let _ignored = fsutil::write_atomic(&path, &bytes);
    }
}

fn derive_unique_repo_id(url: &str, config: &ConfigV1) -> Result<GitSkillRepoId, SkillError> {
    let base = derive_repo_id(url);
    let mut candidate = base.clone();
    let mut suffix = 2u32;
    while config
        .skills
        .repos
        .iter()
        .any(|repo| repo.id.as_ref() == candidate)
    {
        let trimmed: String = base.chars().take(180).collect();
        candidate = format!("{trimmed}-{suffix}");
        suffix = suffix.saturating_add(1);
    }
    GitSkillRepoId::try_new(candidate).map_err(|error| SkillError::InvalidInput {
        reason: format!("derived repository id is invalid: {error}"),
    })
}

fn derive_repo_id(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let stripped = without_query
        .split_once("://")
        .map_or(without_query, |(_, rest)| rest);
    let normalized = stripped.replace(':', "/");
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let selected: Vec<&str> = if segments.len() >= 2 {
        segments[segments.len() - 2..].to_vec()
    } else {
        segments
    };
    let mut parts = Vec::new();
    for (index, segment) in selected.iter().enumerate() {
        let mut cleaned = sanitize_id_component(segment);
        if index + 1 == selected.len() {
            if let Some(stripped) = cleaned.strip_suffix(".git") {
                cleaned = stripped.to_owned();
            }
            if cleaned.is_empty() {
                cleaned = "repo".to_owned();
            }
        }
        parts.push(cleaned);
    }
    let mut id = if parts.is_empty() {
        "repo".to_owned()
    } else {
        parts.join("/")
    };
    if id.starts_with('-') {
        id = format!("repo{id}");
    }
    if id.len() > 200 {
        id.truncate(200);
    }
    id
}

fn sanitize_id_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('-').to_owned();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "repo".to_owned()
    } else {
        cleaned
    }
}

fn append_repo_config(store: &ConfigStore, repo: &GitSkillRepoConfig) -> Result<(), SkillError> {
    store.edit(|document| append_repo_to_document(document, repo))?;
    Ok(())
}

fn append_repo_to_document(
    document: &mut DocumentMut,
    repo: &GitSkillRepoConfig,
) -> Result<(), ConfigError> {
    let root = document.as_table_mut();
    if !root.contains_key("skills") {
        root.insert("skills", Item::Table(Table::new()));
    }
    let Some(Item::Table(skills)) = root.get_mut("skills") else {
        return Err(ConfigError::Edit {
            path: "skills".to_owned(),
            message: "`skills` must be a table".to_owned(),
        });
    };
    if let Some(Item::Value(value)) = skills.get("repos")
        && value.as_array().is_some_and(|array| array.is_empty())
    {
        skills.remove("repos");
    }
    if let Some(Item::Value(value)) = skills.get("repos")
        && value.as_array().is_some_and(|array| !array.is_empty())
    {
        let mut converted = ArrayOfTables::new();
        if let Some(array) = value.as_array() {
            for entry in array {
                let Some(inline) = entry.as_inline_table() else {
                    return Err(ConfigError::Edit {
                        path: "skills.repos".to_owned(),
                        message: "`skills.repos` entries must be tables".to_owned(),
                    });
                };
                let mut table = Table::new();
                for (key, item_value) in inline {
                    table.insert(key, Item::Value(item_value.clone()));
                }
                converted.push(table);
            }
        }
        skills.insert("repos", Item::ArrayOfTables(converted));
    }
    if !skills.contains_key("repos") {
        skills.insert("repos", Item::ArrayOfTables(ArrayOfTables::new()));
    }
    let Some(Item::ArrayOfTables(repos)) = skills.get_mut("repos") else {
        return Err(ConfigError::Edit {
            path: "skills.repos".to_owned(),
            message: "`skills.repos` must be an array of tables".to_owned(),
        });
    };
    let mut table = Table::new();
    table.insert("id", Item::Value(Value::from(repo.id.as_ref())));
    table.insert("url", Item::Value(Value::from(repo.url.as_ref())));
    if let Some(label) = &repo.label {
        table.insert("label", Item::Value(Value::from(label.as_str())));
    }
    if let Some(pinned) = repo.pinned_sha {
        table.insert("pinned_sha", Item::Value(Value::from(pinned.to_hex())));
    }
    repos.push(table);
    Ok(())
}

fn remove_repo_from_document(document: &mut DocumentMut, repo_id: &str) -> bool {
    let root = document.as_table_mut();
    let Some(Item::Table(skills)) = root.get_mut("skills") else {
        return false;
    };
    if let Some(Item::Value(value)) = skills.get_mut("repos")
        && let Some(array) = value.as_array_mut()
    {
        let before = array.len();
        let mut kept = toml_edit::Array::new();
        for entry in array.iter() {
            let matches = entry
                .as_inline_table()
                .and_then(|table| table.get("id"))
                .and_then(|value| value.as_str())
                .is_some_and(|id| id == repo_id);
            if !matches {
                kept.push_formatted(entry.clone());
            }
        }
        if kept.len() != before {
            *array = kept;
            return true;
        }
        return false;
    }
    let Some(Item::ArrayOfTables(repos)) = skills.get_mut("repos") else {
        return false;
    };
    let Some(position) = repos.iter().position(|table| {
        table
            .get("id")
            .and_then(Item::as_str)
            .is_some_and(|id| id == repo_id)
    }) else {
        return false;
    };
    drop(repos.remove(position));
    true
}

fn repo_skill_path_rank(relative_path: &str) -> u8 {
    if relative_path == "." {
        return 0;
    }
    let segments: Vec<&str> = relative_path.split('/').collect();
    if segments.len() == 1 || (segments.len() == 2 && segments[0] == "skills") {
        return 0;
    }
    if segments[0] == ".agents" {
        return 1;
    }
    if segments.iter().all(|segment| !segment.starts_with('.')) {
        return 2;
    }
    3
}

fn discover_repo_skills(
    cache: &Path,
    commit_sha: Option<GitCommitOid>,
    xdg: &XdgRoots,
) -> Vec<DiscoverableSkill> {
    let mut raw_skills = Vec::new();
    if let Err(error) = walk_repo_skills(cache, cache, 0, commit_sha, xdg, &mut raw_skills) {
        tracing::warn!(path = %cache.display(), error = %error, "failed to walk repository skills");
    }
    let mut best_by_name: BTreeMap<SkillName, DiscoverableSkill> = BTreeMap::new();
    for candidate in raw_skills {
        let candidate_key = (
            repo_skill_path_rank(&candidate.path),
            candidate.path.matches('/').count(),
            candidate.path.clone(),
        );
        match best_by_name.get(&candidate.name) {
            Some(existing) => {
                let existing_key = (
                    repo_skill_path_rank(&existing.path),
                    existing.path.matches('/').count(),
                    existing.path.clone(),
                );
                if candidate_key < existing_key {
                    best_by_name.insert(candidate.name.clone(), candidate);
                }
            }
            None => {
                best_by_name.insert(candidate.name.clone(), candidate);
            }
        }
    }
    let mut skills: Vec<DiscoverableSkill> = best_by_name.into_values().collect();
    skills.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.path.cmp(&right.path))
    });
    skills
}

fn walk_repo_skills(
    root: &Path,
    directory: &Path,
    depth: usize,
    commit_sha: Option<GitCommitOid>,
    xdg: &XdgRoots,
    output: &mut Vec<DiscoverableSkill>,
) -> Result<(), SkillError> {
    if depth > MAX_REPO_SKILL_DEPTH {
        return Ok(());
    }
    let skill_md = directory.join("SKILL.md");
    let has_skill = fs::symlink_metadata(&skill_md)
        .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink());
    if has_skill {
        let relative = directory
            .strip_prefix(root)
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let relative = if relative.is_empty() {
            ".".to_owned()
        } else {
            relative
        };
        let directory_name = directory.file_name().and_then(|name| name.to_str());
        match validate_bundle(directory) {
            Ok(bundle) => {
                let name = bundle.parsed.frontmatter.name.clone();
                if depth > 0 && directory_name != Some(name.as_ref()) {
                    tracing::warn!(path = %directory.display(), "skipping skill with mismatched directory name");
                    return Ok(());
                }
                let status = if xdg.skills_dir().join(name.as_ref()).is_dir() {
                    DiscoverSkillStatus::Installed
                } else {
                    DiscoverSkillStatus::Available
                };
                output.push(DiscoverableSkill {
                    name,
                    description: bundle.parsed.frontmatter.description.clone(),
                    path: relative,
                    status,
                    commit_sha,
                });
            }
            Err(error) => {
                tracing::warn!(path = %directory.display(), error = %error, "skipping invalid skill in repository");
            }
        }
        return Ok(());
    }
    let Ok(read_dir) = fs::read_dir(directory) else {
        return Ok(());
    };
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        entries.push(entry);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            continue;
        };
        if name_text == ".git" {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            tracing::warn!(path = %path.display(), "skipping symlink in repository checkout");
            continue;
        }
        if metadata.is_dir() {
            walk_repo_skills(root, &path, depth + 1, commit_sha, xdg, output)?;
        }
    }
    Ok(())
}
