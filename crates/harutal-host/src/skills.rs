//! Skills, workspace trust, suggestions, Git registry, and app-diagnostic host RPCs (host.md §3.5).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use harutal_agent::tools::context_read::{ContextBudget, ContextTools};
use harutal_config::schema::ConfigDiagnosticKind;
use harutal_config::{ConfigError, ConfigStore, XdgRoots, detect_claude_md};
use harutal_core::error::ToolError;
use harutal_core::ids::{BlockId, MillisTimestamp, SessionId, SkillSuggestionId, SkillTrashId};
use harutal_core::skills::{
    AppWarning, AppWarningAction, AppWarningKind, GitSkillRepoView, PendingSkillSuggestion,
    RecalledBlockExcerpt, SkillDescription, SkillName, SkillScope, SkillStatus, SkillSummary,
    SkillTrashEntry, SkillsCatalogView, TrustStatus,
};
use harutal_host_proto::{FieldError, HostError, HostEvent, SendMessageRequest, SessionListItem};
use harutal_skills::{
    GitRepoSkillProvider, PendingSuggestionsStore, SkillApprovalAction, SkillApprovalRecord,
    SkillError, SkillLedger, SkillsEngine, TrashStore, WorkspaceTrustLedger,
};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use jiff::Timestamp;
use toml_edit::{Array, DocumentMut, Item, Table, Value};

use crate::service::HostService;

/// Maximum characters returned per previewed/handoff block excerpt.
const PREVIEW_CHAR_LIMIT: u64 = 16_000;

/// Active handoff authoring session metadata used to promote a staged bundle on completion.
#[derive(Debug, Clone)]
pub(crate) struct HandoffPlan {
    pub(crate) suggestion: PendingSkillSuggestion,
    pub(crate) target_path: PathBuf,
    pub(crate) staging_path: PathBuf,
    pub(crate) scope: SkillScope,
    pub(crate) workspace: Option<PathBuf>,
}

fn scrub_host_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("://") {
        output.push_str(&rest[..index + 3]);
        let after = &rest[index + 3..];
        if let Some(at) = after.find('@') {
            let prefix = &after[..at];
            if !prefix.contains('/') && !prefix.contains(char::is_whitespace) {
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

fn map_skill_error(error: &SkillError) -> HostError {
    let message = scrub_host_text(&error.to_string());
    match &error {
        SkillError::SuggestionNotFound { .. } => HostError::Validation(vec![FieldError {
            path: "suggestion".to_owned(),
            message,
        }]),
        SkillError::TrashNotFound { .. } => HostError::Validation(vec![FieldError {
            path: "trash".to_owned(),
            message,
        }]),
        SkillError::RepoNotFound { .. } | SkillError::SkillNotFoundInRepo { .. } => {
            HostError::Validation(vec![FieldError {
                path: "repo".to_owned(),
                message,
            }])
        }
        SkillError::Io { .. }
        | SkillError::Ledger { .. }
        | SkillError::Git { .. }
        | SkillError::GitTimeout { .. }
        | SkillError::Config(_)
        | SkillError::Serde { .. } => HostError::Internal(message),
        _ => HostError::Validation(vec![FieldError {
            path: "skills".to_owned(),
            message,
        }]),
    }
}

pub(crate) fn map_handoff_error(error: &SkillError) -> HostError {
    map_skill_error(error)
}

pub(crate) fn promote_handoff_plan(
    xdg: &XdgRoots,
    config_store: &ConfigStore,
    plan: &HandoffPlan,
) -> Result<(), SkillError> {
    if !plan.staging_path.is_dir()
        || fs::symlink_metadata(&plan.staging_path)
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(SkillError::InvalidInput {
            reason: "handoff session did not produce a staged skill bundle".to_owned(),
        });
    }
    let config = config_store.load()?.into_config();
    let engine = SkillsEngine::new(xdg.clone());
    let (_target_path, bundle_sha256, previous_sha256) = engine
        .install_bundle_from_dir_with_config(
            &config,
            &plan.staging_path,
            &plan.suggestion.name,
            plan.scope,
            plan.workspace.as_deref(),
            None,
            Some("promoted from handoff staging".to_owned()),
        )?;
    let approval = SkillApprovalRecord {
        suggestion_id: Some(plan.suggestion.id),
        source_session_id: Some(plan.suggestion.source_session_id),
        blocks: plan.suggestion.blocks.clone(),
        target_path: Some(plan.target_path.clone()),
        scope: Some(plan.scope),
        bundle_sha256: Some(bundle_sha256),
        previous_sha256,
        approver: "user".to_owned(),
        action: SkillApprovalAction::Approved,
        timestamp: now_timestamp(),
        collision_warning_shown: plan.suggestion.collision_note.is_some(),
        note: Some("promoted from handoff staging".to_owned()),
    };
    let ledger = SkillLedger::new(
        xdg.skill_approvals_ledger_path(),
        xdg.skill_installs_ledger_path(),
    );
    ledger.append_approval(&approval)?;
    if plan.staging_path.is_dir()
        && fs::symlink_metadata(&plan.staging_path)
            .is_ok_and(|metadata| !metadata.file_type().is_symlink())
    {
        let _ignored = fs::remove_dir_all(&plan.staging_path);
    }
    Ok(())
}

fn map_tool_error(error: ToolError) -> HostError {
    match error {
        ToolError::Validation { message } => HostError::Validation(vec![FieldError {
            path: "block".to_owned(),
            message,
        }]),
        ToolError::Io { message } => HostError::Internal(message),
        other => HostError::Validation(vec![FieldError {
            path: "block".to_owned(),
            message: other.to_string(),
        }]),
    }
}

fn now_timestamp() -> MillisTimestamp {
    MillisTimestamp::new(Timestamp::now())
}

impl HostService {
    fn trust_ledger(&self) -> WorkspaceTrustLedger {
        WorkspaceTrustLedger::new(self.xdg().trusted_workspaces_path())
    }

    fn skills_engine(&self) -> SkillsEngine {
        SkillsEngine::new(self.xdg().clone())
    }

    fn suggestions_store(&self) -> PendingSuggestionsStore {
        PendingSuggestionsStore::new(self.xdg().pending_skills_dir())
    }

    fn trash_store(&self) -> TrashStore {
        TrashStore::new(self.xdg().trash_skills_dir())
    }

    fn skill_ledger(&self) -> SkillLedger {
        SkillLedger::new(
            self.xdg().skill_approvals_ledger_path(),
            self.xdg().skill_installs_ledger_path(),
        )
    }

    fn repo_provider(&self) -> GitRepoSkillProvider {
        GitRepoSkillProvider::new(self.xdg().clone(), self.config_store_handle())
    }

    fn catalog_for(
        &self,
        workspace: Option<&std::path::Path>,
    ) -> Result<SkillsCatalogView, HostError> {
        let config = self.skills_config_snapshot();
        self.skills_engine()
            .catalog(&config, workspace)
            .map_err(|error| map_skill_error(&error))
    }

    fn preview_tools(&self) -> Result<ContextTools, HostError> {
        Ok(ContextTools::new(
            self.xdg().sessions_dir(),
            self.resolved_redactor()?,
            ContextBudget::default(),
        ))
    }

    /// Reads the workspace trust status from `trusted-workspaces.toml`.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when the trust ledger cannot be parsed.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn workspace_trust_status(&self, workspace: PathBuf) -> Result<TrustStatus, HostError> {
        self.trust_ledger()
            .status(&workspace)
            .map_err(|error| map_skill_error(&error))
    }

    /// Atomically grants or revokes workspace trust and emits `SkillsCatalogUpdated`.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when the trust ledger cannot be written.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn workspace_set_trust(
        &self,
        workspace: PathBuf,
        trusted: bool,
    ) -> Result<TrustStatus, HostError> {
        let status = self
            .trust_ledger()
            .set_trust(&workspace, trusted)
            .map_err(|error| map_skill_error(&error))?;
        self.broadcast_host_event(&HostEvent::SkillsCatalogUpdated);
        Ok(status)
    }

    /// Lists global, project (trust-gated), and bundled skills with lint/scan findings.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when a discovery root cannot be scanned.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn skills_list(&self, workspace: Option<PathBuf>) -> Result<SkillsCatalogView, HostError> {
        self.catalog_for(workspace.as_deref())
    }

    /// Re-scans all roots from disk and broadcasts `SkillsCatalogUpdated`.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when a discovery root cannot be scanned.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn skills_reload(
        &self,
        workspace: Option<PathBuf>,
    ) -> Result<SkillsCatalogView, HostError> {
        let view = self.catalog_for(workspace.as_deref())?;
        self.broadcast_host_event(&HostEvent::SkillsCatalogUpdated);
        Ok(view)
    }

    /// Enables, disables, or locks a skill via `config.toml`.
    ///
    /// # Errors
    ///
    /// Returns a typed host error for unsupported statuses or config write failures.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn skills_set_status(
        &self,
        name: SkillName,
        scope: SkillScope,
        status: SkillStatus,
    ) -> Result<SkillsCatalogView, HostError> {
        if !matches!(
            status,
            SkillStatus::Enabled | SkillStatus::Disabled | SkillStatus::Locked
        ) {
            return Err(HostError::Validation(vec![FieldError {
                path: "status".to_owned(),
                message: format!("status `{}` cannot be set directly", status.as_str()),
            }]));
        }
        self.apply_skills_config_edit(|document| {
            edit_skills_status_document(document, &name, scope, status)
        })?;
        let view = self.catalog_for(None)?;
        self.broadcast_host_event(&HostEvent::SkillsCatalogUpdated);
        Ok(view)
    }

    /// Moves a native-store skill bundle into the recoverable Trash.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when the skill is not in a native store, is locked, or the move
    /// fails.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn skills_move_to_trash(
        &self,
        name: SkillName,
        scope: SkillScope,
        workspace: Option<PathBuf>,
    ) -> Result<SkillTrashEntry, HostError> {
        let config = self.skills_config_snapshot();
        let entry = self
            .skills_engine()
            .move_to_trash(&config, &name, scope, workspace.as_deref())
            .map_err(|error| map_skill_error(&error))?;
        self.broadcast_host_event(&HostEvent::SkillsCatalogUpdated);
        Ok(entry)
    }

    /// Lists recoverable Trash entries.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when the Trash directory cannot be read.
    pub fn skills_trash_list(&self) -> Result<Vec<SkillTrashEntry>, HostError> {
        self.trash_store()
            .list()
            .map_err(|error| map_skill_error(&error))
    }

    /// Restores a Trash entry to its original native store, backing up any occupant first.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when the entry is missing, the project workspace is untrusted,
    /// or the restore fails.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn skills_trash_restore(
        &self,
        trash_id: SkillTrashId,
        workspace: Option<PathBuf>,
    ) -> Result<SkillsCatalogView, HostError> {
        let config = self.skills_config_snapshot();
        let view = self
            .skills_engine()
            .trash_restore(&config, trash_id, workspace.as_deref())
            .map_err(|error| map_skill_error(&error))?;
        self.broadcast_host_event(&HostEvent::SkillsCatalogUpdated);
        Ok(view)
    }

    /// Permanently deletes one Trash entry.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when the entry is missing or cannot be removed.
    pub fn skills_trash_delete(&self, trash_id: SkillTrashId) -> Result<(), HostError> {
        self.trash_store()
            .delete(trash_id)
            .map_err(|error| map_skill_error(&error))?;
        self.broadcast_host_event(&HostEvent::SkillsCatalogUpdated);
        Ok(())
    }

    /// Lists pending skill suggestions, optionally filtered to one source session.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when a suggestion record cannot be parsed.
    pub fn skills_suggestions_list(
        &self,
        session_id: Option<SessionId>,
    ) -> Result<Vec<PendingSkillSuggestion>, HostError> {
        self.suggestions_store()
            .list(session_id)
            .map_err(|error| map_skill_error(&error))
    }

    /// Validates frontmatter rules and persists edited name/description to `suggestion.json`.
    ///
    /// # Errors
    ///
    /// Returns a typed validation error for an invalid description or missing suggestion.
    pub fn skills_suggestion_update(
        &self,
        id: SkillSuggestionId,
        name: SkillName,
        description: String,
    ) -> Result<PendingSkillSuggestion, HostError> {
        let description = SkillDescription::try_new(description).map_err(|error| {
            HostError::Validation(vec![FieldError {
                path: "description".to_owned(),
                message: format!("invalid skill description: {error}"),
            }])
        })?;
        let _guard = self.lock_suggestions();
        let existing = self
            .suggestions_store()
            .get(id)
            .map_err(|error| map_skill_error(&error))?;
        let workspace = self
            .source_session_workspace(existing.source_session_id)
            .ok();
        let config = self.skills_config_snapshot();
        let collisions = self
            .skills_engine()
            .collision_check(&config, workspace.as_deref(), name.as_ref())
            .map_err(|error| map_skill_error(&error))?;
        let collision_note = if collisions.is_empty() {
            None
        } else {
            let listed: Vec<String> = collisions
                .iter()
                .map(|entry| format!("`{}` ({})", entry.name, entry.scope))
                .collect();
            Some(format!(
                "normalized name collides with existing skill(s) {}; launching would replace or shadow the existing skill",
                listed.join(", ")
            ))
        };
        let mut updated = self
            .suggestions_store()
            .update(id, name, description)
            .map_err(|error| map_skill_error(&error))?;
        updated.collision_note = collision_note;
        self.suggestions_store()
            .save(&updated)
            .map_err(|error| map_skill_error(&error))?;
        self.broadcast_host_event(&HostEvent::SkillSuggested {
            session_id: updated.source_session_id,
            suggestion: updated.clone(),
        });
        Ok(updated)
    }

    /// Removes a pending suggestion and records the rejection in the approval ledger.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when the suggestion is missing or the ledger cannot be written.
    pub fn skills_suggestion_reject(&self, id: SkillSuggestionId) -> Result<(), HostError> {
        let _guard = self.lock_suggestions();
        let record = self
            .suggestions_store()
            .get(id)
            .map_err(|error| map_skill_error(&error))?;
        let approval = SkillApprovalRecord {
            suggestion_id: Some(record.id),
            source_session_id: Some(record.source_session_id),
            blocks: record.blocks.clone(),
            target_path: None,
            scope: None,
            bundle_sha256: None,
            previous_sha256: None,
            approver: "user".to_owned(),
            action: SkillApprovalAction::Rejected,
            timestamp: now_timestamp(),
            collision_warning_shown: record.collision_note.is_some(),
            note: Some("rejected by user".to_owned()),
        };
        self.skill_ledger()
            .append_approval(&approval)
            .map_err(|error| map_skill_error(&error))?;
        self.suggestions_store()
            .remove(id)
            .map_err(|error| map_skill_error(&error))?;
        Ok(())
    }

    /// Reads one redacted raw cited block from the source session log (including sealed segments).
    ///
    /// # Errors
    ///
    /// Returns a typed validation error when the suggestion or cited block is missing, or an I/O
    /// error when the source session log cannot be read.
    pub fn skills_suggestion_preview_block(
        &self,
        id: SkillSuggestionId,
        block_id: BlockId,
    ) -> Result<RecalledBlockExcerpt, HostError> {
        let suggestion = self
            .suggestions_store()
            .get(id)
            .map_err(|error| map_skill_error(&error))?;
        if !suggestion
            .blocks
            .iter()
            .any(|range| range.contains(block_id))
        {
            return Err(HostError::Validation(vec![FieldError {
                path: "block_id".to_owned(),
                message: format!("{block_id} is not cited by suggestion {id}"),
            }]));
        }
        self.preview_tools()?
            .preview_block(suggestion.source_session_id, block_id, PREVIEW_CHAR_LIMIT)
            .map_err(map_tool_error)
    }

    /// Creates a visible handoff session seeded with recalled cited blocks, pinned
    /// `writing-for-agents`, and the target store path; records the approval ledger entry.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when the suggestion is missing, the target store is unavailable
    /// or untrusted, or session creation/message submission fails.
    pub async fn skills_suggestion_launch_handoff(
        &self,
        id: SkillSuggestionId,
        scope: SkillScope,
        workspace: Option<PathBuf>,
    ) -> Result<SessionListItem, HostError> {
        let (suggestion, target_path, staging_path, plan_workspace) = {
            let _guard = self.lock_suggestions();
            let suggestion = self
                .suggestions_store()
                .remove(id)
                .map_err(|error| map_skill_error(&error))?;
            let plan_workspace = match scope {
                SkillScope::Project => workspace
                    .as_deref()
                    .map(harutal_skills::canonical_workspace_path),
                SkillScope::Global => None,
            };
            let target_path = self
                .skills_engine()
                .native_skill_dir(scope, plan_workspace.as_deref(), &suggestion.name)
                .map_err(|error| {
                    let _ignored = self.suggestions_store().save(&suggestion);
                    map_skill_error(&error)
                })?;
            let staging_path: PathBuf = self
                .xdg()
                .data_dir()
                .join("staging")
                .join("skills")
                .join(suggestion.id.to_string());
            if let Err(error) = prepare_staging_dir(&staging_path) {
                let _ignored = self.suggestions_store().save(&suggestion);
                return Err(map_skill_error(&error));
            }
            (suggestion, target_path, staging_path, plan_workspace)
        };
        let session_workspace = if let Some(path) = workspace {
            path
        } else {
            let dir =
                SessionDir::for_session(&self.xdg().sessions_dir(), &suggestion.source_session_id);
            JsonlLog::for_session(&dir)
                .read_header()
                .map_err(|_err| HostError::SessionNotFound(suggestion.source_session_id))?
                .workspace
        };
        let tools = self.preview_tools()?;
        let mut recalled = String::new();
        let mut cited_blocks = BTreeSet::new();
        for range in &suggestion.blocks {
            for raw in range.from.0..=range.to.0 {
                cited_blocks.insert(raw);
            }
        }
        if cited_blocks.len() > 256 {
            let _ignored = self.suggestions_store().save(&suggestion);
            cleanup_staging(&staging_path);
            return Err(HostError::Validation(vec![FieldError {
                path: "blocks".to_owned(),
                message: "a suggestion may cite at most 256 blocks for handoff".to_owned(),
            }]));
        }
        for raw in cited_blocks {
            let block_id = BlockId::new(raw);
            let excerpt = tools
                .preview_block(suggestion.source_session_id, block_id, PREVIEW_CHAR_LIMIT)
                .map_err(map_tool_error)?;
            recalled.push_str(&format!(
                "### {block_id}

{}

",
                excerpt.text.trim_end()
            ));
            if excerpt.truncated {
                recalled.push_str(
                    "[excerpt truncated at the preview character limit; inspect the full block in the source session log]\n\n",
                );
            }
        }
        let bundled = harutal_skills::bundled_writing_for_agents();
        let seed = format!(
            "Author a Harutal skill bundle for the approved suggestion below.\n\n- Approved name: `{name}`\n- Approved description: `{description}`\n- Target scope: {scope}\n- Target destination (metadata only): `{target}`\n- Staging bundle directory: `{staging}`\n- Suggestion id: `{id}`\n- Source session: `{source}`\n\nWrite the complete skill bundle (SKILL.md plus any references/scripts/assets) into the host-provided staging bundle directory `{staging}`. Do not write into the live target destination. When this turn completes, the host validates frontmatter, runs the blocking secret/content scan, records the approval ledger entry with bundle hashes, backs up any prior live copy to Trash, and atomically promotes the staged bundle into `{target}`.\n\n## Pinned bundled skill: writing-for-agents\n\n{bundled}\n\n## Recalled cited blocks (already redacted)\n\n{recalled}",
            name = suggestion.name,
            description = suggestion.description,
            scope = scope.as_str(),
            target = target_path.display(),
            staging = staging_path.display(),
            source = suggestion.source_session_id,
            bundled = bundled.trim_end(),
            recalled = recalled.trim_end(),
        );
        let item = match self.create_session(session_workspace) {
            Ok(item) => item,
            Err(error) => {
                let _ignored = self.suggestions_store().save(&suggestion);
                cleanup_staging(&staging_path);
                return Err(error);
            }
        };
        let plan = HandoffPlan {
            suggestion: suggestion.clone(),
            target_path: target_path.clone(),
            staging_path: staging_path.clone(),
            scope,
            workspace: plan_workspace,
        };
        lock_poison(self.handoffs()).insert(item.session_id, plan);
        let approval = SkillApprovalRecord {
            suggestion_id: Some(suggestion.id),
            source_session_id: Some(suggestion.source_session_id),
            blocks: suggestion.blocks.clone(),
            target_path: Some(target_path),
            scope: Some(scope),
            bundle_sha256: None,
            previous_sha256: None,
            approver: "user".to_owned(),
            action: SkillApprovalAction::HandoffLaunched,
            timestamp: now_timestamp(),
            collision_warning_shown: suggestion.collision_note.is_some(),
            note: Some(format!("handoff session {}", item.session_id)),
        };
        if let Err(error) = self.skill_ledger().append_approval(&approval) {
            lock_poison(self.handoffs()).remove(&item.session_id);
            let _ignored = self.suggestions_store().save(&suggestion);
            cleanup_staging(&staging_path);
            return Err(map_skill_error(&error));
        }
        if let Err(error) = self
            .send_message(SendMessageRequest {
                session_id: item.session_id,
                expected_last_seq: None,
                text: seed,
                attachments: Vec::new(),
                reattachments: Vec::new(),
            })
            .await
        {
            lock_poison(self.handoffs()).remove(&item.session_id);
            let _ignored = self.suggestions_store().save(&suggestion);
            cleanup_staging(&staging_path);
            return Err(error);
        }
        Ok(item)
    }

    fn source_session_workspace(&self, session_id: SessionId) -> Result<PathBuf, HostError> {
        let dir = SessionDir::for_session(&self.xdg().sessions_dir(), &session_id);
        JsonlLog::for_session(&dir)
            .read_header()
            .map(|header| header.workspace)
            .map_err(|_err| HostError::SessionNotFound(session_id))
    }

    /// Lists subscribed Git skill repositories, pinned SHAs, and discovered skills.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when config or a cached checkout cannot be read.
    pub fn skills_repos_list(&self) -> Result<Vec<GitSkillRepoView>, HostError> {
        self.repo_provider()
            .list_repos()
            .map_err(|error| map_skill_error(&error))
    }

    /// Validates a repository URL and persists the subscription; no background polling.
    ///
    /// # Errors
    ///
    /// Returns a typed host error for invalid URLs, clone failures, or config write failures.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn skills_repo_add(
        &self,
        url: String,
        label: Option<String>,
    ) -> Result<GitSkillRepoView, HostError> {
        let mut guard = self.lock_config();
        let view = self
            .repo_provider()
            .add_repo(&url, label.as_deref())
            .map_err(|error| map_skill_error(&error))?;
        let loaded = self
            .config_store_handle()
            .load()
            .map_err(|error| HostError::Internal(format!("config reload failed: {error}")))?;
        self.replace_loaded_config_locked(&mut guard, loaded)?;
        drop(guard);
        self.broadcast_host_event(&HostEvent::SkillsCatalogUpdated);
        Ok(view)
    }

    /// Removes a subscription without deleting installed skills.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when the repository is unknown or config write fails.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn skills_repo_remove(&self, repo_id: String) -> Result<(), HostError> {
        let mut guard = self.lock_config();
        self.repo_provider()
            .remove_repo(&repo_id)
            .map_err(|error| map_skill_error(&error))?;
        let loaded = self
            .config_store_handle()
            .load()
            .map_err(|error| HostError::Internal(format!("config reload failed: {error}")))?;
        self.replace_loaded_config_locked(&mut guard, loaded)?;
        drop(guard);
        self.broadcast_host_event(&HostEvent::SkillsCatalogUpdated);
        Ok(())
    }

    /// Explicitly fetches upstream HEAD SHAs and diffs against pinned SHAs without local changes.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when git cannot be run or the repository is unknown.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn skills_repos_check_updates(
        &self,
        repo_id: Option<String>,
    ) -> Result<Vec<GitSkillRepoView>, HostError> {
        self.repo_provider()
            .check_updates(repo_id.as_deref())
            .map_err(|error| map_skill_error(&error))
    }

    /// Secret-scans, validates, backs up any prior copy, installs the pinned SHA, and logs
    /// `skill-installs.jsonl`.
    ///
    /// # Errors
    ///
    /// Returns a typed host error when the repository/skill is missing, the workspace is
    /// untrusted for a project install, scanning blocks, or installation fails.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn skills_repo_install(
        &self,
        repo_id: String,
        skill_name: SkillName,
        scope: SkillScope,
        workspace: Option<PathBuf>,
    ) -> Result<SkillSummary, HostError> {
        let summary = self
            .repo_provider()
            .install(&repo_id, &skill_name, scope, workspace.as_deref())
            .map_err(|error| map_skill_error(&error))?;
        self.broadcast_host_event(&HostEvent::SkillsCatalogUpdated);
        Ok(summary)
    }

    /// Returns read-only app/workspace diagnostics (credential fallback, unknown config keys,
    /// `CLAUDE.md` detected, and skill advisory lint/scan findings).
    ///
    /// # Errors
    ///
    /// Returns a typed host error when config or skills roots cannot be inspected.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "host RPC handlers accept owned request values from the HostClient seam"
    )]
    pub fn warnings_app_diagnostics(
        &self,
        workspace: Option<PathBuf>,
    ) -> Result<Vec<AppWarning>, HostError> {
        let mut warnings = Vec::new();
        let credentials_path = self.xdg().credentials_file();
        let fallback_warning = credential_fallback_warning(&credentials_path);
        if let Some((mode_note, has_entries, insecure)) = fallback_warning
            && (has_entries || insecure)
        {
            warnings.push(AppWarning {
                    id: "credential-fallback-active".to_owned(),
                    kind: AppWarningKind::CredentialFallback,
                    title: if has_entries {
                        "Credential fallback file in use".to_owned()
                    } else {
                        "Credential fallback file permissions are too broad".to_owned()
                    },
                    source: "credentials".to_owned(),
                    message: format!(
                        "The fallback credentials file {} ({mode_note}) stores unencrypted credentials readable by the user process; prefer the OS keychain.",
                        credentials_path.display()
                    ),
                    detail: Some(
                        "The OS keychain is preferred; saving a credential to the keychain removes the fallback entry. Restrict the file to 0600 (or 0400)."
                            .to_owned(),
                    ),
                action: Some(AppWarningAction::OpenCredentials),
            });
        }
        let diagnostics = match self.config_store_handle().load() {
            Ok(loaded) => loaded.diagnostics().to_vec(),
            Err(_) => self.config_diagnostics(),
        };
        for diagnostic in diagnostics {
            if diagnostic.kind != ConfigDiagnosticKind::UnknownKey {
                continue;
            }
            warnings.push(AppWarning {
                id: format!("unknown-config-key:{}", diagnostic.path),
                kind: AppWarningKind::UnknownConfigKey,
                title: "Unknown configuration key".to_owned(),
                source: "config.toml".to_owned(),
                message: diagnostic.message.clone(),
                detail: Some(diagnostic.path),
                action: None,
            });
        }
        if let Some(workspace) = &workspace
            && let Some(path) = detect_claude_md(workspace)
        {
            warnings.push(AppWarning {
                id: "claude-md-detected".to_owned(),
                kind: AppWarningKind::ClaudeMdDetected,
                title: "CLAUDE.md detected".to_owned(),
                source: "workspace".to_owned(),
                message: format!(
                    "Found {} while AGENTS.md is missing. Harutal never reads or loads CLAUDE.md.",
                    path.display()
                ),
                detail: Some(
                    "Use the Move action to rename it to AGENTS.md after explicit confirmation."
                        .to_owned(),
                ),
                action: Some(AppWarningAction::MoveClaudeMdToAgentsMd),
            });
        }
        let config = self.skills_config_snapshot();
        let view = self
            .skills_engine()
            .catalog(&config, workspace.as_deref())
            .map_err(|error| map_skill_error(&error))?;
        for skill in &view.skills {
            let path_hash = path_warning_hash(&skill.path);
            if !skill.lint_findings.is_empty() {
                let details: Vec<String> = skill
                    .lint_findings
                    .iter()
                    .map(|finding| {
                        format!(
                            "{} ({}): {}",
                            finding.code,
                            finding.path.as_deref().unwrap_or("SKILL.md"),
                            finding.message
                        )
                    })
                    .collect();
                warnings.push(AppWarning {
                    id: format!(
                        "skill-lint:{}:{}:{}:{}",
                        skill.scope.as_str(),
                        skill.origin.as_str(),
                        skill.name,
                        path_hash
                    ),
                    kind: AppWarningKind::SkillLint,
                    title: format!("Skill lint findings: {}", skill.name),
                    source: "skills".to_owned(),
                    message: format!(
                        "{} advisory finding(s) for `{}`: {}",
                        skill.lint_findings.len(),
                        skill.name,
                        details.join("; ")
                    ),
                    detail: Some(skill.path.display().to_string()),
                    action: Some(AppWarningAction::OpenSkills),
                });
            }
            if !skill.scan_findings.is_empty() {
                let details: Vec<String> = skill
                    .scan_findings
                    .iter()
                    .map(|finding| {
                        format!(
                            "{} ({}): {}",
                            finding.code,
                            finding.path.as_deref().unwrap_or("SKILL.md"),
                            finding.message
                        )
                    })
                    .collect();
                warnings.push(AppWarning {
                    id: format!(
                        "skill-scan:{}:{}:{}:{}",
                        skill.scope.as_str(),
                        skill.origin.as_str(),
                        skill.name,
                        path_hash
                    ),
                    kind: AppWarningKind::SkillScan,
                    title: format!("Skill security findings: {}", skill.name),
                    source: "skills".to_owned(),
                    message: details.join("; "),
                    detail: Some(skill.path.display().to_string()),
                    action: Some(AppWarningAction::OpenSkills),
                });
            }
        }
        Ok(warnings)
    }
}

fn lock_poison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn prepare_staging_dir(path: &Path) -> Result<(), SkillError> {
    if path.exists() {
        let metadata = fs::symlink_metadata(path).map_err(|source| SkillError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if metadata.file_type().is_symlink() {
            return Err(SkillError::SymlinkRejected {
                path: path.to_path_buf(),
            });
        }
        fs::remove_dir_all(path).map_err(|source| SkillError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|source| SkillError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn cleanup_staging(path: &Path) {
    if let Ok(metadata) = fs::symlink_metadata(path)
        && !metadata.file_type().is_symlink()
        && metadata.is_dir()
    {
        let _ignored = fs::remove_dir_all(path);
    }
}

fn edit_skills_status_document(
    document: &mut DocumentMut,
    name: &SkillName,
    scope: SkillScope,
    status: SkillStatus,
) -> Result<(), ConfigError> {
    let root = document.as_table_mut();
    if !root.contains_key("skills") {
        root.insert("skills", Item::Table(Table::new()));
    }
    let skills = root
        .get_mut("skills")
        .and_then(Item::as_table_mut)
        .ok_or_else(|| ConfigError::Edit {
            path: "skills".to_owned(),
            message: "`skills` must be a table".to_owned(),
        })?;
    let scoped = format!("{}:{}", scope.as_str(), name);
    let bare = name.to_string();
    update_skill_key_list(
        skills,
        "disabled",
        &scoped,
        &bare,
        matches!(status, SkillStatus::Disabled),
    )?;
    update_skill_key_list(
        skills,
        "locked",
        &scoped,
        &bare,
        matches!(status, SkillStatus::Locked),
    )?;
    Ok(())
}

fn update_skill_key_list(
    skills: &mut Table,
    field: &str,
    scoped: &str,
    bare: &str,
    add: bool,
) -> Result<(), ConfigError> {
    let array = match skills.get(field) {
        Some(Item::Value(value)) => value.as_array().cloned().ok_or_else(|| ConfigError::Edit {
            path: format!("skills.{field}"),
            message: format!("`skills.{field}` must be an array of strings"),
        })?,
        Some(_) => {
            return Err(ConfigError::Edit {
                path: format!("skills.{field}"),
                message: format!("`skills.{field}` must be an array of strings"),
            });
        }
        None => Array::new(),
    };
    let mut kept = Array::new();
    for item in &array {
        let text = item.as_str().unwrap_or("");
        if text == scoped || text == bare {
            continue;
        }
        kept.push(item.clone());
    }
    if add {
        kept.push(scoped);
    }
    if kept.is_empty() {
        if skills.contains_key(field) {
            skills.remove(field);
        }
    } else {
        skills.insert(field, Item::Value(Value::Array(kept)));
    }
    Ok(())
}

fn credential_fallback_warning(path: &Path) -> Option<(String, bool, bool)> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() {
        return Some((
            "symlink (rejected by the credential store)".to_owned(),
            true,
            true,
        ));
    }
    if !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o777
    };
    #[cfg(not(unix))]
    let mode = 0o600u32;
    let insecure = mode & 0o077 != 0;
    let mode_note = if insecure {
        format!("permissions {mode:04o}, expected 0600 or 0400")
    } else {
        format!("permissions {mode:04o}")
    };
    let has_entries = fs::read(path)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .is_some_and(|text| {
            let mut in_credentials = false;
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('[') {
                    in_credentials = trimmed == "[credentials]";
                    continue;
                }
                if in_credentials && trimmed.contains('=') && !trimmed.starts_with('#') {
                    return true;
                }
            }
            false
        });
    Some((mode_note, has_entries, insecure))
}

fn path_warning_hash(path: &Path) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use harutal_core::ids::Seq;
    use harutal_core::skills::PendingSkillSuggestion;
    use tempfile::TempDir;

    #[test]
    fn promoted_handoff_installs_staged_bundle_and_records_hashes() {
        let temp = TempDir::new().unwrap();
        let xdg = XdgRoots::from_paths(Some(temp.path()), None, None, None, None).unwrap();
        let config_store = ConfigStore::from_roots(&xdg);
        let id = SkillSuggestionId::from_u128(7);
        let staging = xdg
            .data_dir()
            .join("staging")
            .join("skills")
            .join(id.to_string());
        fs::create_dir_all(&staging).unwrap();
        fs::write(
            staging.join("SKILL.md"),
            "---\nname: promoted-skill\ndescription: Use when promoting staged skills.\n---\nBody\n",
        )
        .unwrap();
        let now = now_timestamp();
        let suggestion = PendingSkillSuggestion {
            id,
            source_session_id: SessionId::from_u128(3),
            snapshot_seq: Seq(1),
            name: SkillName::try_new("promoted-skill".to_owned()).unwrap(),
            description: SkillDescription::try_new("Use when promoting staged skills.".to_owned())
                .unwrap(),
            blocks: Vec::new(),
            created_at: now,
            updated_at: now,
            collision_note: None,
        };
        let plan = HandoffPlan {
            target_path: xdg.skills_dir().join("promoted-skill"),
            staging_path: staging,
            scope: SkillScope::Global,
            workspace: None,
            suggestion,
        };
        promote_handoff_plan(&xdg, &config_store, &plan).unwrap();
        assert!(xdg.skills_dir().join("promoted-skill/SKILL.md").is_file());
        let ledger = fs::read_to_string(xdg.skill_approvals_ledger_path()).unwrap();
        assert!(ledger.contains("\"approved\""));
        assert!(ledger.contains("bundle_sha256"));
        assert!(!plan.staging_path.exists());
    }
}
