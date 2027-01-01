//! Async `HostClient` orchestration for Skills, Suggestions, Trust, Git Repos, Warnings,
//! and host-owned handoff sessions.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use harutal_agent::protocol::{SessionStatus, StreamChannel as AgentStreamChannel, UiEvent};
use harutal_core::events::SessionEvent;
use harutal_core::ids::{BlockId, Seq, SessionId, Sha256Digest, SkillSuggestionId, SkillTrashId};
use harutal_core::skills::{
    AppWarning, GitSkillRepoView, PendingSkillSuggestion, RecalledBlockExcerpt, SkillName,
    SkillPreviewDocument, SkillPreviewTarget, SkillScope, SkillStatus, SkillTrashEntry,
    SkillsCatalogView,
};
use harutal_host_proto::{
    BlobPutChunkRequest, CompactionState, HostClient, HostError, HostEvent, SendMessageRequest,
    SessionActivity, SessionListItem as HostSessionItem, SourceReattachmentDto, StagedBlobRef,
    StreamChannel as HostStreamChannel, SubscribeRequest, UploadId,
    types::MAX_BLOB_CHUNK_RAW_BYTES,
};
use tokio::sync::mpsc;

use super::{HarutalApp, Notice};
use crate::skills_browser::{SkillPreviewModalState, SkillsBrowserAction, SkillsTab};
use crate::suggestion_popover::SuggestionAction;
use crate::timeline::request_turn_warning_jump;
use crate::view_model::SessionViewModel;
use crate::warnings_drawer::WarningsDrawerAction;

/// Outcome delivered from an off-thread `HostClient` RPC back into the UI loop.
pub(super) enum SkillsAsyncResult {
    Catalog(Result<SkillsCatalogView, HostError>),
    Reloaded(Result<SkillsCatalogView, HostError>),
    Trash(Result<Vec<SkillTrashEntry>, HostError>),
    Repos(Result<Vec<GitSkillRepoView>, HostError>),
    Suggestions(Result<Vec<PendingSkillSuggestion>, HostError>),
    AppWarnings(Result<Vec<AppWarning>, HostError>),
    PreviewBlock {
        id: SkillSuggestionId,
        block_id: BlockId,
        result: Result<RecalledBlockExcerpt, HostError>,
    },
    SuggestionUpdated {
        result: Result<PendingSkillSuggestion, HostError>,
        launch_after: Option<(SkillScope, Option<PathBuf>)>,
    },
    SuggestionRejected {
        id: SkillSuggestionId,
        result: Result<(), HostError>,
    },
    HandoffLaunched {
        id: SkillSuggestionId,
        result: Result<(HostSessionItem, mpsc::Receiver<HostEvent>), HostError>,
    },
    StatusUpdated {
        result: Result<SkillsCatalogView, HostError>,
    },
    TrustUpdated {
        result: Result<bool, HostError>,
    },
    TrashMoved {
        result: Result<SkillTrashEntry, HostError>,
    },
    TrashRestored {
        result: Result<SkillsCatalogView, HostError>,
    },
    TrashDeleted {
        result: Result<(), HostError>,
    },
    RepoAdded {
        result: Result<GitSkillRepoView, HostError>,
    },
    RepoRemoved {
        result: Result<(), HostError>,
    },
    RepoUpdatesChecked {
        result: Result<Vec<GitSkillRepoView>, HostError>,
    },
    RepoSkillsInstalled {
        installed: usize,
        errors: Vec<String>,
    },
    SkillPreview {
        request_id: u64,
        result: Result<SkillPreviewDocument, HostError>,
    },
    HostMessageSendFailed {
        session_id: SessionId,
        message: String,
    },
}

impl HarutalApp {
    /// Dispatches a user message (including staged image uploads and source reattachments)
    /// to a host-managed session via `HostClient`.
    pub(super) fn dispatch_host_send(
        &mut self,
        session_id: SessionId,
        client: Arc<dyn HostClient>,
        request: crate::composer::SendRequest,
        ctx: &egui::Context,
    ) {
        self.reload_session(session_id);
        self.refresh_session_list();
        let expected_last_seq = self
            .view
            .session(session_id)
            .and_then(|s| s.raw_events().last().map(|e| e.seq));
        self.view.apply_ui_event(
            session_id,
            &UiEvent::StatusChanged(SessionStatus::RunningTurn),
        );
        self.view.set_session_running(session_id, true);
        let tx = self.skills_async_tx.clone();
        let repaint_ctx = ctx.clone();
        self.runtime.spawn(async move {
            if let Err(err) =
                send_host_session_message(client, session_id, expected_last_seq, request).await
            {
                let _ignored = tx.send(SkillsAsyncResult::HostMessageSendFailed {
                    session_id,
                    message: format!("Couldn't send your message: {err}"),
                });
            }
            repaint_ctx.request_repaint();
        });
        ctx.request_repaint();
    }

    /// Schedules background refreshes of skills catalog, suggestions, and app diagnostics.
    pub(super) fn refresh_skills_and_warnings(&self) {
        let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace = self.view.workspace.clone();
        let tx = self.skills_async_tx.clone();
        let ctx = self.ctx.clone();
        self.runtime.spawn(async move {
            let ws_cat = workspace.clone();
            let cat = client.skills_list(ws_cat).await;
            let _ignored = tx.send(SkillsAsyncResult::Catalog(cat));

            let sugg = client.skills_suggestions_list(None).await;
            let _ignored = tx.send(SkillsAsyncResult::Suggestions(sugg));

            let warn = client.warnings_app_diagnostics(workspace).await;
            let _ignored = tx.send(SkillsAsyncResult::AppWarnings(warn));

            ctx.request_repaint();
        });
    }

    /// Schedules full refresh of Skills Browser data (including Trash and Git Repos).
    pub(super) fn refresh_skills_browser_all(&self) {
        let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace = self.view.workspace.clone();
        let tx = self.skills_async_tx.clone();
        let ctx = self.ctx.clone();
        self.runtime.spawn(async move {
            let cat = client.skills_list(workspace.clone()).await;
            let _ignored = tx.send(SkillsAsyncResult::Catalog(cat));
            let trash = client.skills_trash_list().await;
            let _ignored = tx.send(SkillsAsyncResult::Trash(trash));
            let repos = client.skills_repos_list().await;
            let _ignored = tx.send(SkillsAsyncResult::Repos(repos));
            let sugg = client.skills_suggestions_list(None).await;
            let _ignored = tx.send(SkillsAsyncResult::Suggestions(sugg));
            let warn = client.warnings_app_diagnostics(workspace).await;
            let _ignored = tx.send(SkillsAsyncResult::AppWarnings(warn));
            ctx.request_repaint();
        });
    }

    /// Schedules an app-diagnostics refresh only.
    pub(super) fn refresh_app_warnings(&self) {
        let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace = self.view.workspace.clone();
        let tx = self.skills_async_tx.clone();
        let ctx = self.ctx.clone();
        self.runtime.spawn(async move {
            let warn = client.warnings_app_diagnostics(workspace).await;
            let _ignored = tx.send(SkillsAsyncResult::AppWarnings(warn));
            ctx.request_repaint();
        });
    }

    /// Schedules a pending suggestions refresh only.
    pub(super) fn refresh_pending_suggestions(&self) {
        let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
            return;
        };
        let tx = self.skills_async_tx.clone();
        let ctx = self.ctx.clone();
        self.runtime.spawn(async move {
            let sugg = client.skills_suggestions_list(None).await;
            let _ignored = tx.send(SkillsAsyncResult::Suggestions(sugg));
            ctx.request_repaint();
        });
    }

    /// Drains async skills/warnings RPC results and live host-subscription events.
    pub(super) fn poll_skills_and_host(&mut self, ctx: &egui::Context) {
        let mut results = Vec::new();
        while let Ok(item) = self.skills_async_rx.try_recv() {
            results.push(item);
        }
        for result in results {
            self.apply_skills_async_result(result, ctx);
        }

        // Drain events from any host-managed handoff sessions.
        let mut events = Vec::new();
        let mut disconnected = Vec::new();
        for (session_id, rx) in &mut self.host_subscriptions {
            loop {
                match rx.try_recv() {
                    Ok(ev) => events.push((*session_id, ev)),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnected.push(*session_id);
                        break;
                    }
                }
            }
        }
        let mut durable: BTreeMap<SessionId, bool> = BTreeMap::new();
        let mut refresh_list = false;
        let mut refresh_skills = false;
        for (sub_session_id, event) in events {
            match event {
                HostEvent::EventAppended {
                    session_id,
                    envelope,
                } => {
                    if matches!(envelope.event, SessionEvent::SkillSuggested { .. }) {
                        refresh_skills = true;
                    }
                    self.handle_ui_event(
                        session_id,
                        &UiEvent::EventAppended(envelope),
                        &mut durable,
                        &mut refresh_list,
                    );
                }
                HostEvent::StreamDelta {
                    session_id,
                    turn_id,
                    step_id,
                    channel,
                    text,
                } => {
                    let ch = match channel {
                        HostStreamChannel::Text => AgentStreamChannel::Text,
                        HostStreamChannel::Reasoning => AgentStreamChannel::Reasoning,
                    };
                    self.handle_ui_event(
                        session_id,
                        &UiEvent::StreamDelta {
                            turn_id,
                            step_id,
                            channel: ch,
                            text,
                        },
                        &mut durable,
                        &mut refresh_list,
                    );
                }
                HostEvent::ApprovalRequired {
                    session_id,
                    approval_id,
                    prompt,
                    child_session_id,
                } => {
                    self.handle_ui_event(
                        session_id,
                        &UiEvent::ApprovalRequired {
                            approval_id,
                            prompt,
                            child_session_id,
                        },
                        &mut durable,
                        &mut refresh_list,
                    );
                }
                HostEvent::ApprovalDecided {
                    session_id,
                    approval_id,
                    decision,
                } => {
                    self.handle_ui_event(
                        session_id,
                        &UiEvent::ApprovalDecided {
                            approval_id,
                            decision,
                        },
                        &mut durable,
                        &mut refresh_list,
                    );
                }
                HostEvent::StatusChanged {
                    session_id,
                    activity,
                    compaction,
                } => {
                    let status = if matches!(compaction, Some(CompactionState::Running)) {
                        SessionStatus::Compacting
                    } else {
                        match activity {
                            SessionActivity::Idle { .. } => SessionStatus::Idle,
                            SessionActivity::Running { .. } => SessionStatus::RunningTurn,
                            SessionActivity::WaitingForChildren { running } => {
                                SessionStatus::WaitingForChildren { running }
                            }
                            SessionActivity::Closed => SessionStatus::Closed,
                        }
                    };
                    self.handle_ui_event(
                        session_id,
                        &UiEvent::StatusChanged(status),
                        &mut durable,
                        &mut refresh_list,
                    );
                }
                HostEvent::RetryScheduled { session_id, retry } => {
                    self.handle_ui_event(
                        session_id,
                        &UiEvent::RetryScheduled {
                            request_id: retry.request_id,
                            attempt: retry.attempt,
                            max_attempts: retry.max_attempts,
                            delay: retry.delay,
                            error: retry.error,
                        },
                        &mut durable,
                        &mut refresh_list,
                    );
                }
                HostEvent::SkillSuggested { .. } | HostEvent::SkillsCatalogUpdated => {
                    refresh_skills = true;
                }
                HostEvent::HostError { session_id, error } => {
                    let target = session_id.unwrap_or(sub_session_id);
                    self.push_session_notice(target, Notice::error(error.to_string()));
                }
                HostEvent::SnapshotChunk(_)
                | HostEvent::ResyncRequired { .. }
                | HostEvent::ConfigUpdated { .. }
                | HostEvent::SessionListUpdated { .. }
                | HostEvent::ModelRefreshFinished { .. } => {}
            }
        }
        for session_id in disconnected {
            self.host_subscriptions.remove(&session_id);
        }
        for (session_id, force) in durable {
            self.pending_reloads
                .entry(session_id)
                .and_modify(|pending| *pending |= force)
                .or_insert(force);
        }
        self.flush_pending_reloads(ctx);
        if refresh_list {
            self.refresh_session_list();
        }
        if refresh_skills {
            self.refresh_skills_browser_all();
        }
    }

    fn apply_skills_async_result(&mut self, result: SkillsAsyncResult, ctx: &egui::Context) {
        match result {
            SkillsAsyncResult::Catalog(Ok(catalog)) => {
                self.skills_browser.catalog = Some(catalog);
            }
            SkillsAsyncResult::Catalog(Err(error))
            | SkillsAsyncResult::Trash(Err(error))
            | SkillsAsyncResult::Repos(Err(error)) => {
                self.skills_browser.status_banner = Some((true, error.to_string()));
            }
            SkillsAsyncResult::Reloaded(Ok(catalog)) => {
                self.skills_browser.busy_label = None;
                self.skills_browser.catalog = Some(catalog);
                self.skills_browser.status_banner = Some((false, "Skills refreshed.".to_owned()));
                self.refresh_app_warnings();
            }
            SkillsAsyncResult::Reloaded(Err(error)) => {
                self.skills_browser.busy_label = None;
                self.skills_browser.status_banner = Some((true, error.to_string()));
            }
            SkillsAsyncResult::Trash(Ok(entries)) => {
                self.skills_browser.trash = entries;
            }
            SkillsAsyncResult::Repos(Ok(repos)) => {
                self.skills_browser.repos = repos;
            }
            SkillsAsyncResult::Suggestions(Ok(suggestions)) => {
                self.skills_browser.pending_suggestions = suggestions;
                if self.skills_browser.pending_suggestions.is_empty() {
                    self.suggestion_popover.open = false;
                }
            }
            SkillsAsyncResult::Suggestions(Err(error)) => {
                self.suggestion_popover.editor.error = Some(error.to_string());
            }
            SkillsAsyncResult::AppWarnings(Ok(warnings)) => {
                self.warnings_drawer.app_warnings = warnings;
            }
            SkillsAsyncResult::AppWarnings(Err(error)) => {
                self.warnings_drawer.status_error = Some(error.to_string());
            }
            SkillsAsyncResult::PreviewBlock {
                id,
                block_id,
                result,
            } => {
                let key = (id, block_id);
                if self.suggestion_popover.editor.preview_loading == Some(key) {
                    self.suggestion_popover.editor.preview_loading = None;
                }
                if self.skills_browser.pending_editor.preview_loading == Some(key) {
                    self.skills_browser.pending_editor.preview_loading = None;
                }
                match result {
                    Ok(excerpt) => {
                        self.suggestion_popover
                            .editor
                            .preview_cache
                            .insert(key, excerpt.clone());
                        self.skills_browser
                            .pending_editor
                            .preview_cache
                            .insert(key, excerpt);
                    }
                    Err(error) => {
                        let msg = error.to_string();
                        if self.suggestion_popover.editor.selected_block == Some(block_id) {
                            self.suggestion_popover.editor.preview_error = Some(msg.clone());
                        }
                        if self.skills_browser.pending_editor.selected_block == Some(block_id) {
                            self.skills_browser.pending_editor.preview_error = Some(msg);
                        }
                    }
                }
            }
            SkillsAsyncResult::SuggestionUpdated {
                result,
                launch_after,
            } => match result {
                Ok(updated) => {
                    self.suggestion_popover.editor.apply_updated(&updated);
                    self.skills_browser.pending_editor.apply_updated(&updated);
                    if let Some(entry) = self
                        .skills_browser
                        .pending_suggestions
                        .iter_mut()
                        .find(|s| s.id == updated.id)
                    {
                        *entry = updated.clone();
                    }
                    if let Some((scope, workspace)) = launch_after {
                        self.spawn_launch_handoff(updated.id, scope, workspace);
                    } else {
                        self.suggestion_popover.editor.busy_action = None;
                        self.skills_browser.pending_editor.busy_action = None;
                    }
                }
                Err(error) => {
                    let msg = error.to_string();
                    self.suggestion_popover.editor.busy_action = None;
                    self.suggestion_popover.editor.error = Some(msg.clone());
                    self.skills_browser.pending_editor.busy_action = None;
                    self.skills_browser.pending_editor.error = Some(msg);
                }
            },
            SkillsAsyncResult::SuggestionRejected { id, result } => {
                self.suggestion_popover.editor.busy_action = None;
                self.skills_browser.pending_editor.busy_action = None;
                match result {
                    Ok(()) => {
                        self.skills_browser
                            .pending_suggestions
                            .retain(|s| s.id != id);
                        if self.skills_browser.pending_suggestions.is_empty() {
                            self.suggestion_popover.open = false;
                        }
                        self.skills_browser.status_banner =
                            Some((false, "Skill suggestion dismissed.".to_owned()));
                    }
                    Err(error) => {
                        let msg = error.to_string();
                        self.suggestion_popover.editor.error = Some(msg.clone());
                        self.skills_browser.pending_editor.error = Some(msg);
                    }
                }
            }
            SkillsAsyncResult::HandoffLaunched { id, result } => {
                self.suggestion_popover.editor.busy_action = None;
                self.skills_browser.pending_editor.busy_action = None;
                match result {
                    Ok((item, rx)) => {
                        self.skills_browser
                            .pending_suggestions
                            .retain(|s| s.id != id);
                        self.suggestion_popover.open = false;
                        self.skills_open = false;
                        self.settings_open = false;
                        self.workspace_mode = crate::sidebar::WorkspaceMode::Session;
                        self.host_subscriptions.insert(item.session_id, rx);
                        self.refresh_session_list();
                        if self.view.session(item.session_id).is_none() {
                            self.view.upsert_session(SessionViewModel::from_events(
                                item.session_id,
                                item.workspace,
                                &[],
                            ));
                        }
                        self.select_session(item.session_id);
                        self.view.set_session_running(item.session_id, true);
                        ctx.request_repaint();
                    }
                    Err(error) => {
                        let msg = error.to_string();
                        self.suggestion_popover.editor.error = Some(msg.clone());
                        self.skills_browser.pending_editor.error = Some(msg);
                    }
                }
            }
            SkillsAsyncResult::StatusUpdated { result } => {
                self.skills_browser.busy_label = None;
                match result {
                    Ok(catalog) => {
                        self.skills_browser.catalog = Some(catalog);
                        self.reload_settings_from_host();
                        self.refresh_app_warnings();
                    }
                    Err(error) => {
                        self.skills_browser.status_banner = Some((true, error.to_string()));
                    }
                }
            }
            SkillsAsyncResult::TrustUpdated { result } => {
                self.skills_browser.busy_label = None;
                match result {
                    Ok(trusted) => {
                        self.skills_browser.status_banner = Some((
                            false,
                            if trusted {
                                "Workspace trusted. Project skills are now active.".to_owned()
                            } else {
                                "Workspace trust removed. Project skills are now turned off."
                                    .to_owned()
                            },
                        ));
                        self.refresh_skills_browser_all();
                    }
                    Err(error) => {
                        self.skills_browser.status_banner = Some((true, error.to_string()));
                    }
                }
            }
            SkillsAsyncResult::TrashMoved { result } => {
                self.skills_browser.busy_label = None;
                match result {
                    Ok(entry) => {
                        self.skills_browser.status_banner =
                            Some((false, format!("Moved {} to Trash.", entry.name)));
                        self.refresh_skills_browser_all();
                    }
                    Err(error) => {
                        self.skills_browser.status_banner = Some((true, error.to_string()));
                    }
                }
            }
            SkillsAsyncResult::TrashRestored { result } => {
                self.skills_browser.busy_label = None;
                match result {
                    Ok(catalog) => {
                        self.skills_browser.catalog = Some(catalog);
                        self.skills_browser.status_banner =
                            Some((false, "Restored skill from Trash.".to_owned()));
                        self.refresh_skills_browser_all();
                    }
                    Err(error) => {
                        self.skills_browser.status_banner = Some((true, error.to_string()));
                    }
                }
            }
            SkillsAsyncResult::TrashDeleted { result } => {
                self.skills_browser.busy_label = None;
                match result {
                    Ok(()) => {
                        self.skills_browser.status_banner =
                            Some((false, "Permanently deleted from Trash.".to_owned()));
                        self.refresh_skills_browser_all();
                    }
                    Err(error) => {
                        self.skills_browser.status_banner = Some((true, error.to_string()));
                    }
                }
            }
            SkillsAsyncResult::RepoAdded { result } => {
                self.skills_browser.busy_label = None;
                match result {
                    Ok(repo) => {
                        self.skills_browser
                            .expanded_repos
                            .insert(repo.id.to_string());
                        self.skills_browser.status_banner =
                            Some((false, format!("Added repository {}.", repo.id)));
                        self.reload_settings_from_host();
                        self.refresh_skills_browser_all();
                    }
                    Err(error) => {
                        self.skills_browser.status_banner = Some((true, error.to_string()));
                    }
                }
            }
            SkillsAsyncResult::RepoRemoved { result } => {
                self.skills_browser.busy_label = None;
                match result {
                    Ok(()) => {
                        self.skills_browser.status_banner =
                            Some((false, "Removed repository.".to_owned()));
                        self.reload_settings_from_host();
                        self.refresh_skills_browser_all();
                    }
                    Err(error) => {
                        self.skills_browser.status_banner = Some((true, error.to_string()));
                    }
                }
            }
            SkillsAsyncResult::RepoUpdatesChecked { result } => {
                self.skills_browser.checking_updates = false;
                self.skills_browser.busy_label = None;
                match result {
                    Ok(repos) => {
                        self.skills_browser.repos = repos;
                        self.skills_browser.status_banner = Some((
                            false,
                            "Checked your Git repositories for updates. Local files were not changed."
                                .to_owned(),
                        ));
                        self.reload_settings_from_host();
                    }
                    Err(error) => {
                        self.skills_browser.status_banner = Some((true, error.to_string()));
                    }
                }
            }
            SkillsAsyncResult::RepoSkillsInstalled { installed, errors } => {
                self.skills_browser.busy_label = None;
                self.skills_browser.selected_repo_skills.clear();
                let installed_label = if installed == 1 {
                    "1 skill".to_owned()
                } else {
                    format!("{installed} skills")
                };
                if errors.is_empty() {
                    self.skills_browser.status_banner =
                        Some((false, format!("Installed {installed_label}.")));
                } else {
                    self.skills_browser.status_banner = Some((
                        true,
                        format!(
                            "Installed {installed_label}; {} failed: {}",
                            errors.len(),
                            errors.join("; ")
                        ),
                    ));
                }
                self.refresh_skills_browser_all();
            }
            SkillsAsyncResult::SkillPreview { request_id, result } => {
                if let Some(modal) = self.skills_browser.preview.as_mut()
                    && modal.request_id == request_id
                {
                    modal.loading = false;
                    match result {
                        Ok(document) => {
                            modal.title = document.name.to_string();
                            modal.document = Some(document);
                            modal.error = None;
                        }
                        Err(error) => {
                            modal.document = None;
                            modal.error = Some(error.to_string());
                        }
                    }
                }
            }
            SkillsAsyncResult::HostMessageSendFailed {
                session_id,
                message,
            } => {
                self.view
                    .apply_ui_event(session_id, &UiEvent::StatusChanged(SessionStatus::Idle));
                self.view.set_session_running(session_id, false);
                self.push_session_notice(session_id, Notice::error(message));
            }
        }
    }

    fn reload_settings_from_host(&mut self) {
        self.settings.reload();
        let config = self.settings.config().clone();
        self.apply_config_snapshot(&config);
    }

    /// Handles actions emitted by the non-modal Warnings & Diagnostics drawer.
    pub(super) fn handle_warnings_action(
        &mut self,
        action: &WarningsDrawerAction,
        ctx: &egui::Context,
    ) {
        match *action {
            WarningsDrawerAction::Close => {
                self.warnings_drawer.open = false;
            }
            WarningsDrawerAction::JumpToTurn { turn_key } => {
                if let Some(session_id) = self.view.active_session_id {
                    self.skills_open = false;
                    self.settings_open = false;
                    self.workspace_mode = crate::sidebar::WorkspaceMode::Session;
                    request_turn_warning_jump(ctx, session_id, turn_key);
                }
            }
            WarningsDrawerAction::OpenSkills => {
                self.warnings_drawer.open = false;
                self.settings_open = false;
                self.skills_open = true;
                self.skills_browser.tab = SkillsTab::Global;
                self.refresh_skills_browser_all();
            }
            WarningsDrawerAction::OpenCredentials => {
                self.warnings_drawer.open = false;
                self.skills_open = false;
                self.settings
                    .select_tab(crate::settings::SettingsTab::Providers);
                self.settings_open = true;
            }
            WarningsDrawerAction::ConfirmMoveClaudeMd => {
                self.move_claude_md_to_agents_md();
            }
        }
    }

    fn move_claude_md_to_agents_md(&mut self) {
        let Some(workspace) = self.view.workspace.clone() else {
            return;
        };
        let src = workspace.join("CLAUDE.md");
        let dst = workspace.join("AGENTS.md");
        let src_meta = match std::fs::symlink_metadata(&src) {
            Ok(meta) => meta,
            Err(error) => {
                self.warnings_drawer.status_error =
                    Some(format!("Couldn't check CLAUDE.md: {error}"));
                return;
            }
        };
        if src_meta.file_type().is_symlink() || !src_meta.is_file() {
            self.warnings_drawer.status_error =
                Some("Can't rename CLAUDE.md because it isn't a regular file.".to_owned());
            return;
        }
        if std::fs::symlink_metadata(&dst).is_ok() {
            self.warnings_drawer.status_error =
                Some("AGENTS.md already exists here, so CLAUDE.md wasn't renamed.".to_owned());
            return;
        }
        if let Err(error) = std::fs::rename(&src, &dst) {
            self.warnings_drawer.status_error =
                Some(format!("Couldn't rename CLAUDE.md to AGENTS.md: {error}"));
            return;
        }
        self.warnings_drawer.status_error = None;
        self.refresh_app_warnings();
    }

    /// Handles actions emitted by either the composer suggestion popover or Pending tab.
    pub(super) fn handle_suggestion_action(&mut self, action: SuggestionAction) {
        let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
            return;
        };
        let tx = self.skills_async_tx.clone();
        let ctx = self.ctx.clone();
        match action {
            SuggestionAction::Close => {
                self.suggestion_popover.open = false;
            }
            SuggestionAction::SelectSuggestion(id) => {
                if let Some(item) = self
                    .skills_browser
                    .pending_suggestions
                    .iter()
                    .find(|s| s.id == id)
                {
                    self.suggestion_popover.editor.select(item);
                    self.skills_browser.pending_editor.select(item);
                }
            }
            SuggestionAction::PreviewBlock { id, block_id } => {
                let key = (id, block_id);
                if self
                    .suggestion_popover
                    .editor
                    .preview_cache
                    .contains_key(&key)
                {
                    return;
                }
                self.suggestion_popover.editor.preview_loading = Some(key);
                self.skills_browser.pending_editor.preview_loading = Some(key);
                self.runtime.spawn(async move {
                    let result = client.skills_suggestion_preview_block(id, block_id).await;
                    let _ignored = tx.send(SkillsAsyncResult::PreviewBlock {
                        id,
                        block_id,
                        result,
                    });
                    ctx.request_repaint();
                });
            }
            SuggestionAction::Reject(id) => {
                self.suggestion_popover.editor.busy_action = Some("Dismissing…".to_owned());
                self.skills_browser.pending_editor.busy_action = Some("Dismissing…".to_owned());
                self.runtime.spawn(async move {
                    let result = client.skills_suggestion_reject(id).await;
                    let _ignored = tx.send(SkillsAsyncResult::SuggestionRejected { id, result });
                    ctx.request_repaint();
                });
            }
            SuggestionAction::LaunchHandoff {
                id,
                name,
                description,
                dirty,
                scope,
            } => {
                let workspace = self.view.workspace.clone();
                self.suggestion_popover.editor.busy_action =
                    Some("Starting skill session…".to_owned());
                self.skills_browser.pending_editor.busy_action =
                    Some("Starting skill session…".to_owned());
                if dirty {
                    self.runtime.spawn(async move {
                        let result = client.skills_suggestion_update(id, name, description).await;
                        let _ignored = tx.send(SkillsAsyncResult::SuggestionUpdated {
                            result,
                            launch_after: Some((scope, workspace)),
                        });
                        ctx.request_repaint();
                    });
                } else {
                    self.spawn_launch_handoff(id, scope, workspace);
                }
            }
        }
    }

    fn spawn_launch_handoff(
        &self,
        id: SkillSuggestionId,
        scope: SkillScope,
        workspace: Option<PathBuf>,
    ) {
        let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
            return;
        };
        let tx = self.skills_async_tx.clone();
        let ctx = self.ctx.clone();
        self.runtime.spawn(async move {
            let result = match client
                .skills_suggestion_launch_handoff(id, scope, workspace)
                .await
            {
                Ok(item) => {
                    let sub_req = SubscribeRequest {
                        session_id: item.session_id,
                        since_seq: None,
                        generation: 1,
                        subscribe_tree: true,
                    };
                    match client.subscribe_session(sub_req).await {
                        Ok((_ack, rx)) => Ok((item, rx)),
                        Err(err) => Err(err),
                    }
                }
                Err(err) => Err(err),
            };
            let _ignored = tx.send(SkillsAsyncResult::HandoffLaunched { id, result });
            ctx.request_repaint();
        });
    }

    /// Handles actions emitted by the full-width Skills Browser screen.
    pub(super) fn handle_skills_browser_action(&mut self, action: SkillsBrowserAction) {
        match action {
            SkillsBrowserAction::Close => {
                self.skills_open = false;
            }
            SkillsBrowserAction::Reload => {
                let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
                    return;
                };
                let ws = self.view.workspace.clone();
                let tx = self.skills_async_tx.clone();
                let ctx = self.ctx.clone();
                self.skills_browser.busy_label = Some("Refreshing skills…".to_owned());
                self.runtime.spawn(async move {
                    let result = client.skills_reload(ws).await;
                    let _ignored = tx.send(SkillsAsyncResult::Reloaded(result));
                    ctx.request_repaint();
                });
            }
            SkillsBrowserAction::OpenSkillsFolder => {
                let dir = self.xdg.skills_dir();
                let _ignored = std::fs::create_dir_all(&dir);
                (self.open_logs)(&dir);
            }
            SkillsBrowserAction::SetWorkspaceTrust(trusted) => {
                let (Some(client), Some(ws)) = (
                    self.host_client.as_ref().map(Arc::clone),
                    self.view.workspace.clone(),
                ) else {
                    return;
                };
                let tx = self.skills_async_tx.clone();
                let ctx = self.ctx.clone();
                self.skills_browser.busy_label = Some("Updating workspace trust…".to_owned());
                self.runtime.spawn(async move {
                    let result = client
                        .workspace_set_trust(ws, trusted)
                        .await
                        .map(|status| status.trusted);
                    let _ignored = tx.send(SkillsAsyncResult::TrustUpdated { result });
                    ctx.request_repaint();
                });
            }
            SkillsBrowserAction::SetSkillStatus {
                name,
                scope,
                status,
            } => {
                self.spawn_set_skill_status(name, scope, status);
            }
            SkillsBrowserAction::MoveToTrash { name, scope } => {
                let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
                    return;
                };
                let ws = (scope == SkillScope::Project)
                    .then(|| self.view.workspace.clone())
                    .flatten();
                let tx = self.skills_async_tx.clone();
                let ctx = self.ctx.clone();
                self.skills_browser.busy_label = Some(format!("Moving {name} to Trash…"));
                self.runtime.spawn(async move {
                    let result = client.skills_move_to_trash(name, scope, ws).await;
                    let _ignored = tx.send(SkillsAsyncResult::TrashMoved { result });
                    ctx.request_repaint();
                });
            }
            SkillsBrowserAction::RestoreTrash(trash_id) => {
                self.spawn_restore_trash(trash_id);
            }
            SkillsBrowserAction::DeleteTrashPermanently(trash_id) => {
                let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
                    return;
                };
                let tx = self.skills_async_tx.clone();
                let ctx = self.ctx.clone();
                self.skills_browser.busy_label = Some("Deleting permanently…".to_owned());
                self.runtime.spawn(async move {
                    let result = client.skills_trash_delete(trash_id).await;
                    let _ignored = tx.send(SkillsAsyncResult::TrashDeleted { result });
                    ctx.request_repaint();
                });
            }
            SkillsBrowserAction::CheckRepoUpdates(repo_id) => {
                let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
                    return;
                };
                let tx = self.skills_async_tx.clone();
                let ctx = self.ctx.clone();
                self.skills_browser.checking_updates = true;
                self.skills_browser.busy_label =
                    Some("Checking repositories for updates…".to_owned());
                self.runtime.spawn(async move {
                    let result = client.skills_repos_check_updates(repo_id).await;
                    let _ignored = tx.send(SkillsAsyncResult::RepoUpdatesChecked { result });
                    ctx.request_repaint();
                });
            }
            SkillsBrowserAction::AddRepo { url, label } => {
                let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
                    return;
                };
                let tx = self.skills_async_tx.clone();
                let ctx = self.ctx.clone();
                self.skills_browser.busy_label = Some("Adding repository…".to_owned());
                self.runtime.spawn(async move {
                    let result = client.skills_repo_add(url, label).await;
                    let _ignored = tx.send(SkillsAsyncResult::RepoAdded { result });
                    ctx.request_repaint();
                });
            }
            SkillsBrowserAction::RemoveRepo(repo_id) => {
                let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
                    return;
                };
                let tx = self.skills_async_tx.clone();
                let ctx = self.ctx.clone();
                self.skills_browser.busy_label = Some("Removing repository…".to_owned());
                self.runtime.spawn(async move {
                    let result = client.skills_repo_remove(repo_id).await;
                    let _ignored = tx.send(SkillsAsyncResult::RepoRemoved { result });
                    ctx.request_repaint();
                });
            }
            SkillsBrowserAction::InstallRepoSkills { items, scope } => {
                let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
                    return;
                };
                let ws = (scope == SkillScope::Project)
                    .then(|| self.view.workspace.clone())
                    .flatten();
                let tx = self.skills_async_tx.clone();
                let ctx = self.ctx.clone();
                let installing_label = if items.len() == 1 {
                    "Installing 1 skill…".to_owned()
                } else {
                    format!("Installing {} skills…", items.len())
                };
                self.skills_browser.busy_label = Some(installing_label);
                self.runtime.spawn(async move {
                    let mut installed = 0usize;
                    let mut errors = Vec::new();
                    for (repo_id, skill_name) in items {
                        match client
                            .skills_repo_install(repo_id, skill_name.clone(), scope, ws.clone())
                            .await
                        {
                            Ok(_) => installed += 1,
                            Err(err) => errors.push(format!("{skill_name}: {err}")),
                        }
                    }
                    let _ignored =
                        tx.send(SkillsAsyncResult::RepoSkillsInstalled { installed, errors });
                    ctx.request_repaint();
                });
            }
            SkillsBrowserAction::PreviewSkill(target) => {
                let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
                    return;
                };
                let title = match &target {
                    SkillPreviewTarget::Catalog { name, .. }
                    | SkillPreviewTarget::Repo { name, .. } => name.to_string(),
                };
                self.skills_browser.next_preview_request_id = self
                    .skills_browser
                    .next_preview_request_id
                    .saturating_add(1);
                let request_id = self.skills_browser.next_preview_request_id;
                self.skills_browser.preview =
                    Some(SkillPreviewModalState::loading(title, request_id));
                let tx = self.skills_async_tx.clone();
                let ctx = self.ctx.clone();
                self.runtime.spawn(async move {
                    let result = client.skills_preview(target).await;
                    let _ignored = tx.send(SkillsAsyncResult::SkillPreview { request_id, result });
                    ctx.request_repaint();
                });
            }
            SkillsBrowserAction::Suggestion(action) => {
                self.handle_suggestion_action(action);
            }
        }
    }

    fn spawn_set_skill_status(&mut self, name: SkillName, scope: SkillScope, status: SkillStatus) {
        let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
            return;
        };
        let tx = self.skills_async_tx.clone();
        let ctx = self.ctx.clone();
        self.skills_browser.busy_label = Some(format!("Updating {name}…"));
        self.runtime.spawn(async move {
            let result = client.skills_set_status(name, scope, status).await;
            let _ignored = tx.send(SkillsAsyncResult::StatusUpdated { result });
            ctx.request_repaint();
        });
    }

    fn spawn_restore_trash(&mut self, trash_id: SkillTrashId) {
        let Some(client) = self.host_client.as_ref().map(Arc::clone) else {
            return;
        };
        let ws = self.view.workspace.clone();
        let tx = self.skills_async_tx.clone();
        let ctx = self.ctx.clone();
        self.skills_browser.busy_label = Some("Restoring skill from Trash…".to_owned());
        self.runtime.spawn(async move {
            let result = client.skills_trash_restore(trash_id, ws).await;
            let _ignored = tx.send(SkillsAsyncResult::TrashRestored { result });
            ctx.request_repaint();
        });
    }
}

async fn send_host_session_message(
    client: Arc<dyn HostClient>,
    session_id: SessionId,
    expected_last_seq: Option<Seq>,
    request: crate::composer::SendRequest,
) -> Result<(), HostError> {
    let mut attachments: Vec<StagedBlobRef> = Vec::with_capacity(request.images.len());
    for image in request.images {
        let total_bytes = u64::try_from(image.bytes.len())
            .map_err(|_err| HostError::BlobIntegrity("image is too large to upload".to_owned()))?;
        let sha256 = Sha256Digest::from_bytes(&image.bytes);
        let upload_id = UploadId::new_v7(uuid::Timestamp::now(uuid::NoContext));
        let mut offset = 0_u64;
        let mut staged_ref = None;
        let chunks: Vec<&[u8]> = if image.bytes.is_empty() {
            vec![&[]]
        } else {
            image.bytes.chunks(MAX_BLOB_CHUNK_RAW_BYTES).collect()
        };
        for chunk in chunks {
            let data_b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
            let ack = client
                .put_blob_chunk(BlobPutChunkRequest {
                    session_id,
                    upload_id,
                    offset,
                    total_bytes,
                    sha256,
                    name: image.name.clone(),
                    data_b64,
                })
                .await?;
            offset = ack.next_offset;
            staged_ref = ack.staged_ref;
        }
        let staged = staged_ref
            .ok_or_else(|| HostError::BlobIntegrity("image upload did not finish".to_owned()))?;
        attachments.push(staged);
    }
    let reattachments: Vec<SourceReattachmentDto> = request
        .reattachments
        .into_iter()
        .map(|item| SourceReattachmentDto {
            source: item.source,
            state: item.state,
            quote: item.quote,
            truncated: item.truncated,
            redacted: item.redacted,
        })
        .collect();
    let _ack = client
        .send_message(SendMessageRequest {
            session_id,
            expected_last_seq,
            text: request.text,
            attachments,
            reattachments,
        })
        .await?;
    Ok(())
}
