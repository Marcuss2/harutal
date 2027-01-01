//! Full-width Skills Browser screen (ADR 0005/0013/0023).
//!
//! Tabs:
//! - **Global skills**: native global, user, extra-path, and bundled read-only skills.
//! - **Project skills**: workspace `.agents/skills` gated by explicit ADR 0005 workspace trust.
//! - **Discover Skills**: **Git Repos** (Phase 4a, pinned SHAs, scan-before-install) with
//!   **`ClawHub`** and **skills.sh** marked as optional Phase 4b providers.
//! - **Trash**: recoverable deleted/replaced bundles with restore & confirmed permanent delete.
//! - **Pending**: all pending skill suggestions reusing [`crate::suggestion_popover`].

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use egui::{CornerRadius, Margin, RichText, ScrollArea, Sense, Stroke, Ui};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use egui_phosphor::regular as icon;
use harutal_core::ids::SkillTrashId;
use harutal_core::skills::{
    DiscoverSkillStatus, GitSkillRepoView, PendingSkillSuggestion, SkillLintSeverity, SkillName,
    SkillOrigin, SkillPreviewDocument, SkillPreviewTarget, SkillScope, SkillStatus, SkillSummary,
    SkillTrashEntry, SkillsCatalogView, skill_finding_doc, validate_git_skill_repo_url,
};

use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, phosphor_family};
use crate::paradox_tooltip::{ParadoxTooltipState, SkillFindingTone, TipId};
use crate::suggestion_popover::{
    SuggestionAction, SuggestionEditorState, show_suggestion_editor_body,
};

/// Primary tab inside the Skills Browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkillsTab {
    /// Global, user, extra-path, and bundled skills.
    #[default]
    Global,
    /// Workspace-local `.agents/skills` (trust-gated).
    Project,
    /// Subscribed Git repositories and future registry providers.
    Discover,
    /// Recoverable Trash entries.
    Trash,
    /// Pending skill suggestions queued for review.
    Pending,
}

/// Source provider sub-tab under **Discover Skills**.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiscoverProvider {
    /// Subscribed Git repositories (implemented in Phase 4a).
    #[default]
    GitRepos,
    /// `ClawHub` community registry (Phase 4b).
    ClawHub,
    /// skills.sh community registry (Phase 4b).
    SkillsSh,
}

/// Status filter pill for Global/Project skill lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkillStatusFilter {
    /// Show every status.
    #[default]
    All,
    /// Show enabled skills.
    Enabled,
    /// Show disabled skills.
    Disabled,
    /// Show locked skills.
    Locked,
    /// Show stale skills.
    Stale,
    /// Show archived skills.
    Archived,
}

/// Availability filter for Discover Skills.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiscoverStatusFilter {
    /// Show every discoverable skill.
    #[default]
    All,
    /// Available to install.
    Available,
    /// Already installed at pinned SHA.
    Installed,
    /// Upstream commit differs from pinned SHA.
    UpdateAvailable,
}

/// Client-local state for the read-only Skill Preview modal.
#[derive(Debug, Clone)]
pub struct SkillPreviewModalState {
    /// Monotonic request id used to ignore stale async responses.
    pub request_id: u64,
    /// Skill name shown immediately while loading.
    pub title: String,
    /// Whether the preview RPC is currently in flight.
    pub loading: bool,
    /// Loaded skill preview document, when available.
    pub document: Option<SkillPreviewDocument>,
    /// Error message when loading failed.
    pub error: Option<String>,
    /// `false` = raw `SKILL.md` (default), `true` = rendered Markdown body.
    pub show_rendered: bool,
}

impl SkillPreviewModalState {
    /// Creates a loading modal state for `title`.
    #[must_use]
    pub fn loading(title: String, request_id: u64) -> Self {
        Self {
            request_id,
            title,
            loading: true,
            document: None,
            error: None,
            show_rendered: false,
        }
    }
}

/// Client-local state owned by the Skills Browser screen.
#[derive(Debug, Default, Clone)]
pub struct SkillsBrowserState {
    /// Active primary tab.
    pub tab: SkillsTab,
    /// Active Discover provider sub-tab.
    pub discover_provider: DiscoverProvider,
    /// Global/Project status filter.
    pub status_filter: SkillStatusFilter,
    /// Global/Project search query.
    pub search_query: String,
    /// Discover availability filter.
    pub discover_status_filter: DiscoverStatusFilter,
    /// Discover repository filter (`None` = all repos).
    pub repo_filter: Option<String>,
    /// Discover search query.
    pub discover_search: String,
    /// Latest catalog snapshot from `skills.list` / `skills.reload`.
    pub catalog: Option<SkillsCatalogView>,
    /// Latest Trash snapshot from `skills.trash_list`.
    pub trash: Vec<SkillTrashEntry>,
    /// Latest subscribed Git repositories from `skills.repos_list`.
    pub repos: Vec<GitSkillRepoView>,
    /// Latest pending skill suggestions from `skills.suggestions_list`.
    pub pending_suggestions: Vec<PendingSkillSuggestion>,
    /// Expanded Git repo card IDs in Discover Skills.
    pub expanded_repos: BTreeSet<String>,
    /// Selected `(repo_id, skill_name)` checkboxes for batch install.
    pub selected_repo_skills: BTreeSet<(String, SkillName)>,
    /// Whether the inline `+ Add repo` form is open.
    pub add_repo_open: bool,
    /// Draft repository URL.
    pub add_repo_url: String,
    /// Optional draft repository label.
    pub add_repo_label: String,
    /// Trash entry currently awaiting two-step permanent delete confirmation.
    pub confirm_delete_trash: Option<SkillTrashId>,
    /// Skill finding keys expanded in place (`"<origin>:<name>"`).
    pub expanded_findings: BTreeSet<String>,
    /// Shared suggestion editor state used on the **Pending** tab.
    pub pending_editor: SuggestionEditorState,
    /// Whether a Git update check is currently in flight.
    pub checking_updates: bool,
    /// Optional short status message for an in-flight async RPC.
    pub busy_label: Option<String>,
    /// Optional `(is_error, message)` banner displayed under the header.
    pub status_banner: Option<(bool, String)>,
    /// Open read-only Skill Preview modal state.
    pub preview: Option<SkillPreviewModalState>,
    /// Monotonic counter assigned to outgoing `skills.preview` requests.
    pub next_preview_request_id: u64,
}

/// Actions emitted by the Skills Browser screen to the app shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillsBrowserAction {
    /// Close the Skills Browser and return to the active session.
    Close,
    /// Re-scan all roots from disk via `skills.reload`.
    Reload,
    /// Open the native global skills folder in the OS file manager.
    OpenSkillsFolder,
    /// Grant or revoke workspace trust via `workspace.set_trust`.
    SetWorkspaceTrust(bool),
    /// Change a skill's status via `skills.set_status`.
    SetSkillStatus {
        /// Validated skill name.
        name: SkillName,
        /// Target scope.
        scope: SkillScope,
        /// New status.
        status: SkillStatus,
    },
    /// Move a native-store skill bundle to Trash via `skills.move_to_trash`.
    MoveToTrash {
        /// Validated skill name.
        name: SkillName,
        /// Native scope.
        scope: SkillScope,
    },
    /// Restore a Trash entry via `skills.trash_restore`.
    RestoreTrash(SkillTrashId),
    /// Permanently delete a Trash entry via `skills.trash_delete`.
    DeleteTrashPermanently(SkillTrashId),
    /// Explicitly check upstream HEAD SHAs without changing local files.
    CheckRepoUpdates(Option<String>),
    /// Add a new Git repository subscription.
    AddRepo {
        /// Validated repository URL.
        url: String,
        /// Optional label.
        label: Option<String>,
    },
    /// Remove a repository subscription without deleting installed skills.
    RemoveRepo(String),
    /// Install one or more pinned skills from subscribed Git repositories.
    InstallRepoSkills {
        /// `(repo_id, skill_name)` pairs to install.
        items: Vec<(String, SkillName)>,
        /// Target native store scope.
        scope: SkillScope,
    },
    /// Request a read-only preview of a skill's `SKILL.md` and bundle files.
    PreviewSkill(SkillPreviewTarget),
    /// Suggestion editor action emitted from the **Pending** tab.
    Suggestion(SuggestionAction),
}

/// Renders the full-width Skills Browser stage.
pub fn show_skills_browser(
    ui: &mut Ui,
    theme: &HarutalTheme,
    state: &mut SkillsBrowserState,
    has_workspace: bool,
    tooltips: Option<&mut ParadoxTooltipState>,
) -> Vec<SkillsBrowserAction> {
    let mut actions = Vec::new();
    let max_w = 1040.0_f32.min((ui.available_width() - 32.0).max(320.0));

    ScrollArea::vertical()
        .id_salt("harutal_skills_browser_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let side_pad = ((ui.available_width() - max_w) * 0.5).max(16.0);
            egui::Frame::new()
                .inner_margin(Margin::symmetric(side_pad as i8, 16))
                .show(ui, |ui| {
                    ui.set_max_width(max_w);
                    ui.set_min_width(max_w.min(ui.available_width()));
                    ui.spacing_mut().item_spacing.y = 12.0;

                    render_header(ui, theme, state, &mut actions);
                    if let Some((is_error, msg)) = &state.status_banner {
                        let (fg, bg, border) = if *is_error {
                            (theme.danger, theme.danger_soft, theme.danger_border)
                        } else {
                            (theme.pos, theme.pos_soft, theme.pos)
                        };
                        egui::Frame::new()
                            .fill(bg)
                            .stroke(Stroke::new(1.0, border))
                            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                            .inner_margin(Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.label(RichText::new(msg).small().color(fg));
                            });
                    }
                    if let Some(busy) = &state.busy_label {
                        ui.label(RichText::new(busy).small().color(theme.fg_muted));
                    }

                    render_primary_tabs(ui, theme, state);

                    match state.tab {
                        SkillsTab::Global => {
                            render_installed_tab(
                                ui,
                                theme,
                                state,
                                SkillScope::Global,
                                has_workspace,
                                &mut actions,
                                tooltips,
                            );
                        }
                        SkillsTab::Project => {
                            render_installed_tab(
                                ui,
                                theme,
                                state,
                                SkillScope::Project,
                                has_workspace,
                                &mut actions,
                                tooltips,
                            );
                        }
                        SkillsTab::Discover => {
                            render_discover_tab(ui, theme, state, has_workspace, &mut actions);
                        }
                        SkillsTab::Trash => {
                            render_trash_tab(ui, theme, state, &mut actions);
                        }
                        SkillsTab::Pending => {
                            render_pending_tab(ui, theme, state, has_workspace, &mut actions);
                        }
                    }
                });
        });

    if state.preview.is_some() {
        render_skill_preview_modal(ui.ctx(), theme, state);
    }

    actions
}

fn render_header(
    ui: &mut Ui,
    theme: &HarutalTheme,
    state: &SkillsBrowserState,
    actions: &mut Vec<SkillsBrowserAction>,
) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(icon::SPARKLE)
                        .family(phosphor_family())
                        .size(18.0)
                        .color(theme.accent),
                );
                ui.label(
                    RichText::new("Skills")
                        .size(20.0)
                        .strong()
                        .color(theme.fg),
                );
                if state.checking_updates {
                    ui.label(RichText::new("Checking…").small().color(theme.fg_muted));
                }
            },
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui
                    .add(
                        theme
                            .quiet_button("Close skills", false)
                            .icon_only(icon::X)
                            .with_accessible_label("Close skills")
                            .min_size(egui::vec2(26.0, 26.0)),
                    )
                    .clicked()
                {
                    actions.push(SkillsBrowserAction::Close);
                }
                if ui
                    .add(
                        theme
                            .secondary_button("Reload")
                            .with_icon(icon::ARROWS_CLOCKWISE),
                    )
                    .clicked()
                {
                    actions.push(SkillsBrowserAction::Reload);
                }
                if ui
                    .add(
                        theme
                            .secondary_button("Open skills folder")
                            .with_icon(icon::FOLDER),
                    )
                    .clicked()
                {
                    actions.push(SkillsBrowserAction::OpenSkillsFolder);
                }
            },
        );
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Browse, manage, and install reusable skills for your global setup and workspaces.",
                )
                .small()
                .color(theme.fg_muted),
            )
            .wrap(),
        );
    });
}

fn render_primary_tabs(ui: &mut Ui, theme: &HarutalTheme, state: &mut SkillsBrowserState) {
    let pending_n = state.pending_suggestions.len();
    let trash_n = state.trash.len();
    let tabs = [
        (SkillsTab::Global, "Global skills".to_owned()),
        (SkillsTab::Project, "Project skills".to_owned()),
        (SkillsTab::Discover, "Discover Skills".to_owned()),
        (
            SkillsTab::Trash,
            if trash_n > 0 {
                format!("Trash ({trash_n})")
            } else {
                "Trash".to_owned()
            },
        ),
        (
            SkillsTab::Pending,
            if pending_n > 0 {
                format!("Pending ({pending_n})")
            } else {
                "Pending".to_owned()
            },
        ),
    ];
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
        for (tab, label) in tabs {
            if theme.tab_button(ui, &label, state.tab == tab).clicked() {
                state.tab = tab;
            }
        }
    });
    paint_hline(ui, theme.hairline);
}

fn render_installed_tab(
    ui: &mut Ui,
    theme: &HarutalTheme,
    state: &mut SkillsBrowserState,
    scope: SkillScope,
    has_workspace: bool,
    actions: &mut Vec<SkillsBrowserAction>,
    mut tooltips: Option<&mut ParadoxTooltipState>,
) {
    let Some(catalog) = state.catalog.clone() else {
        ui.label(
            RichText::new("Loading skills catalog…")
                .small()
                .color(theme.fg_muted),
        );
        return;
    };

    if scope == SkillScope::Project {
        if !has_workspace {
            ui.add_space(12.0);
            ui.label(
                RichText::new("Open a workspace to view project skills in .agents/skills.")
                    .color(theme.fg_muted),
            );
            return;
        }
        if !catalog.workspace_trusted {
            egui::Frame::new()
                .fill(theme.warn_soft)
                .stroke(Stroke::new(1.0, theme.warn_border))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(icon::WARNING)
                                .family(phosphor_family())
                                .color(theme.warn),
                        );
                        ui.label(
                            RichText::new("Workspace not trusted yet")
                                .strong()
                                .color(theme.warn),
                        );
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "To keep you safe, Harutal won't load skills from .agents/skills until you trust this folder.",
                            )
                            .small()
                            .color(theme.fg_sec),
                        )
                        .wrap(),
                    );
                    if ui
                        .add(theme.primary_button("Trust this workspace"))
                        .clicked()
                    {
                        actions.push(SkillsBrowserAction::SetWorkspaceTrust(true));
                    }
                });
            return;
        }
        ui.horizontal_wrapped(|ui| {
            theme.paint_pill(
                ui,
                "Trusted workspace",
                theme.pos,
                theme.pos_soft,
                theme.pos,
            );
            if let Some(ws) = &catalog.workspace {
                ui.label(
                    RichText::new(ws.display().to_string())
                        .monospace()
                        .small()
                        .color(theme.fg_muted),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(theme.secondary_button("Revoke trust")).clicked() {
                    actions.push(SkillsBrowserAction::SetWorkspaceTrust(false));
                }
            });
        });
    }

    // Collision summary banner.
    if !catalog.collisions.is_empty() {
        let count = catalog.collisions.len();
        let message = if count == 1 {
            "Two or more skills share a similar name. Review them below to avoid confusion."
                .to_owned()
        } else {
            format!(
                "{count} groups of skills share similar names. Review them below to avoid confusion."
            )
        };
        egui::Frame::new()
            .fill(theme.warn_soft)
            .stroke(Stroke::new(1.0, theme.warn_border))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new(message).small().color(theme.warn));
            });
    }

    // Search + status filter bar.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
        ui.add(
            egui::TextEdit::singleline(&mut state.search_query)
                .id_salt(("skills_search", scope))
                .hint_text("Search skills…")
                .desired_width(240.0)
                .margin(Margin::symmetric(8, 4)),
        );
        for (filter, label) in [
            (SkillStatusFilter::All, "All"),
            (SkillStatusFilter::Enabled, "Enabled"),
            (SkillStatusFilter::Disabled, "Disabled"),
            (SkillStatusFilter::Locked, "Locked"),
            (SkillStatusFilter::Stale, "Stale"),
            (SkillStatusFilter::Archived, "Archived"),
        ] {
            if ui
                .add(
                    theme
                        .quiet_button(label, state.status_filter == filter)
                        .min_size(egui::vec2(0.0, 24.0)),
                )
                .clicked()
            {
                state.status_filter = filter;
            }
        }
    });

    let q = state.search_query.trim().to_ascii_lowercase();
    let visible: Vec<&SkillSummary> = catalog
        .skills
        .iter()
        .filter(|skill| skill.scope == scope)
        .filter(|skill| match state.status_filter {
            SkillStatusFilter::All => true,
            SkillStatusFilter::Enabled => skill.status == SkillStatus::Enabled,
            SkillStatusFilter::Disabled => skill.status == SkillStatus::Disabled,
            SkillStatusFilter::Locked => skill.status == SkillStatus::Locked,
            SkillStatusFilter::Stale => skill.status == SkillStatus::Stale,
            SkillStatusFilter::Archived => skill.status == SkillStatus::Archived,
        })
        .filter(|skill| {
            q.is_empty()
                || skill.name.as_ref().to_ascii_lowercase().contains(&q)
                || skill.description.as_ref().to_ascii_lowercase().contains(&q)
        })
        .collect();

    if visible.is_empty() {
        ui.add_space(12.0);
        ui.label(
            RichText::new(match scope {
                SkillScope::Global => "No global skills match the current filter.",
                SkillScope::Project => "No project skills found under .agents/skills.",
            })
            .color(theme.fg_muted),
        );
        return;
    }

    for skill in visible {
        render_skill_card(ui, theme, skill, state, actions, tooltips.as_deref_mut());
    }
}

fn finding_tip(code: &str, tone: SkillFindingTone) -> TipId {
    let static_code = skill_finding_doc(code).map_or("unknown", |doc| doc.code);
    TipId::SkillFinding(static_code, tone)
}

fn render_skill_card(
    ui: &mut Ui,
    theme: &HarutalTheme,
    skill: &SkillSummary,
    state: &mut SkillsBrowserState,
    actions: &mut Vec<SkillsBrowserAction>,
    mut tooltips: Option<&mut ParadoxTooltipState>,
) {
    let key = format!("{}:{}", skill.origin.as_str(), skill.name);
    let is_bundled = skill.origin == SkillOrigin::Bundled;
    let is_locked = skill.status == SkillStatus::Locked;
    let is_disabled = skill.status == SkillStatus::Disabled;

    egui::Frame::new()
        .fill(theme.view_bg)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 5.0;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                ui.label(
                    RichText::new(skill.name.to_string())
                        .monospace()
                        .strong()
                        .color(theme.fg),
                );
                let (st_fg, st_bg) = match skill.status {
                    SkillStatus::Enabled => (theme.pos, theme.pos_soft),
                    SkillStatus::Disabled | SkillStatus::Archived => {
                        (theme.fg_muted, theme.code_bg)
                    }
                    SkillStatus::Locked => (theme.accent, theme.accent_soft),
                    SkillStatus::Stale => (theme.warn, theme.warn_soft),
                };
                theme.paint_pill(ui, friendly_status_label(skill.status), st_fg, st_bg, st_fg);
                theme.paint_pill(
                    ui,
                    friendly_origin_label(skill.origin),
                    theme.fg_muted,
                    theme.code_bg,
                    theme.hairline,
                );
                if is_bundled || skill.read_only {
                    theme.paint_pill(
                        ui,
                        "Read-only",
                        theme.fg_muted,
                        theme.win_alt,
                        theme.hairline,
                    );
                }
                if !skill.lint_findings.is_empty() || !skill.scan_findings.is_empty() {
                    let count = skill.lint_findings.len() + skill.scan_findings.len();
                    let label = if count == 1 {
                        "1 issue".to_owned()
                    } else {
                        format!("{count} issues")
                    };
                    let pill = theme.paint_pill(
                        ui,
                        &label,
                        theme.warn,
                        theme.warn_soft,
                        theme.warn_border,
                    );
                    if let Some(tips) = tooltips.as_deref_mut() {
                        tips.register_trigger(&pill, TipId::SkillIssuesSummary);
                    }
                }
            });
            ui.add(
                egui::Label::new(
                    RichText::new(skill.description.to_string())
                        .small()
                        .color(theme.fg_sec),
                )
                .wrap(),
            );
            ui.label(
                RichText::new(skill.path.display().to_string())
                    .monospace()
                    .size(10.5)
                    .color(theme.fg_muted),
            );

            // Action row.
            let preview_workspace = state.catalog.as_ref().and_then(|c| c.workspace.clone());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                if ui
                    .add(
                        theme
                            .secondary_button("Preview")
                            .with_icon(icon::EYE)
                            .min_size(egui::vec2(0.0, 24.0)),
                    )
                    .clicked()
                {
                    actions.push(SkillsBrowserAction::PreviewSkill(
                        SkillPreviewTarget::Catalog {
                            name: skill.name.clone(),
                            scope: skill.scope,
                            origin: skill.origin,
                            workspace: preview_workspace,
                        },
                    ));
                }
                if !is_bundled {
                    let toggle_label = if is_disabled { "Enable" } else { "Disable" };
                    let next_status = if is_disabled {
                        SkillStatus::Enabled
                    } else {
                        SkillStatus::Disabled
                    };
                    if ui
                        .add(
                            theme
                                .secondary_button(toggle_label)
                                .min_size(egui::vec2(0.0, 24.0)),
                        )
                        .clicked()
                    {
                        actions.push(SkillsBrowserAction::SetSkillStatus {
                            name: skill.name.clone(),
                            scope: skill.scope,
                            status: next_status,
                        });
                    }
                    let lock_label = if is_locked { "Unlock" } else { "Lock" };
                    let lock_next = if is_locked {
                        SkillStatus::Enabled
                    } else {
                        SkillStatus::Locked
                    };
                    if ui
                        .add(
                            theme
                                .secondary_button(lock_label)
                                .min_size(egui::vec2(0.0, 24.0)),
                        )
                        .clicked()
                    {
                        actions.push(SkillsBrowserAction::SetSkillStatus {
                            name: skill.name.clone(),
                            scope: skill.scope,
                            status: lock_next,
                        });
                    }
                }
                if !skill.read_only && !is_bundled {
                    let trash_btn = ui.add_enabled(
                        !is_locked,
                        theme
                            .danger_outline_button("Move to Trash")
                            .with_icon(icon::TRASH)
                            .min_size(egui::vec2(0.0, 24.0)),
                    );
                    if trash_btn.clicked() {
                        actions.push(SkillsBrowserAction::MoveToTrash {
                            name: skill.name.clone(),
                            scope: skill.scope,
                        });
                    }
                    if is_locked {
                        let _tip = trash_btn
                            .on_disabled_hover_text("Unlock this skill before moving it to Trash.");
                    }
                }
                if !skill.lint_findings.is_empty() || !skill.scan_findings.is_empty() {
                    let expanded = state.expanded_findings.contains(&key);
                    if ui
                        .add(
                            theme
                                .quiet_button(
                                    if expanded {
                                        "Hide issues"
                                    } else {
                                        "Show issues"
                                    },
                                    false,
                                )
                                .min_size(egui::vec2(0.0, 24.0)),
                        )
                        .clicked()
                    {
                        if expanded {
                            state.expanded_findings.remove(&key);
                        } else {
                            state.expanded_findings.insert(key.clone());
                        }
                    }
                }
            });

            if state.expanded_findings.contains(&key) {
                egui::Frame::new()
                    .fill(theme.code_bg)
                    .stroke(Stroke::new(1.0, theme.hairline))
                    .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 3.0;
                        let mut finding_index = 0usize;
                        for finding in &skill.lint_findings {
                            let color = match finding.severity {
                                SkillLintSeverity::Warning => theme.warn,
                                SkillLintSeverity::Info => theme.fg_muted,
                            };
                            let tone = match finding.severity {
                                SkillLintSeverity::Warning => SkillFindingTone::Advisory,
                                SkillLintSeverity::Info => SkillFindingTone::Info,
                            };
                            render_finding_row(
                                ui,
                                &format!("Advisory: {}", finding.message),
                                color,
                                &key,
                                finding_index,
                                finding_tip(&finding.code, tone),
                                tooltips.as_deref_mut(),
                            );
                            finding_index += 1;
                        }
                        for finding in &skill.scan_findings {
                            let color = if finding.blocking {
                                theme.danger
                            } else {
                                theme.warn
                            };
                            let prefix = if finding.blocking {
                                "Security (blocked)"
                            } else {
                                "Security"
                            };
                            let tone = if finding.blocking {
                                SkillFindingTone::Blocked
                            } else {
                                SkillFindingTone::Security
                            };
                            render_finding_row(
                                ui,
                                &format!("{prefix}: {}", finding.message),
                                color,
                                &key,
                                finding_index,
                                finding_tip(&finding.code, tone),
                                tooltips.as_deref_mut(),
                            );
                            finding_index += 1;
                        }
                    });
            }
        });
}

fn render_finding_row(
    ui: &mut Ui,
    text: &str,
    color: egui::Color32,
    skill_key: &str,
    index: usize,
    tip: TipId,
    tooltips: Option<&mut ParadoxTooltipState>,
) {
    let row = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        ui.label(
            RichText::new(icon::INFO)
                .family(phosphor_family())
                .small()
                .color(color),
        );
        ui.add(egui::Label::new(RichText::new(text).small().color(color)).wrap());
    });
    let response = ui.interact(
        row.response.rect,
        ui.scope_id().with(("skill_finding", skill_key, index)),
        Sense::hover(),
    );
    if let Some(tips) = tooltips {
        tips.register_trigger(&response, tip);
    }
}

fn render_discover_tab(
    ui: &mut Ui,
    theme: &HarutalTheme,
    state: &mut SkillsBrowserState,
    has_workspace: bool,
    actions: &mut Vec<SkillsBrowserAction>,
) {
    // Provider sub-tabs: Git Repos first, then optional Phase 4b registries.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
        for (provider, label) in [
            (
                DiscoverProvider::GitRepos,
                format!("Git Repos ({})", state.repos.len()),
            ),
            (DiscoverProvider::ClawHub, "ClawHub".to_owned()),
            (DiscoverProvider::SkillsSh, "skills.sh".to_owned()),
        ] {
            if ui
                .add(
                    theme
                        .quiet_button(label, state.discover_provider == provider)
                        .min_size(egui::vec2(0.0, 26.0)),
                )
                .clicked()
            {
                state.discover_provider = provider;
            }
        }
    });

    match state.discover_provider {
        DiscoverProvider::ClawHub | DiscoverProvider::SkillsSh => {
            let name = if state.discover_provider == DiscoverProvider::ClawHub {
                "ClawHub"
            } else {
                "skills.sh"
            };
            egui::Frame::new()
                .fill(theme.view_bg)
                .stroke(Stroke::new(1.0, theme.border))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(14, 12))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(name).strong().color(theme.fg));
                        theme.paint_pill(
                            ui,
                            "Coming soon",
                            theme.fg_muted,
                            theme.code_bg,
                            theme.hairline,
                        );
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "Support for the {name} community registry is coming soon. In the meantime, use Git Repos to add and install skills safely from Git."
                            ))
                            .small()
                            .color(theme.fg_sec),
                        )
                        .wrap(),
                    );
                });
        }
        DiscoverProvider::GitRepos => {
            render_git_repos(ui, theme, state, has_workspace, actions);
        }
    }
}

fn render_git_repos(
    ui: &mut Ui,
    theme: &HarutalTheme,
    state: &mut SkillsBrowserState,
    has_workspace: bool,
    actions: &mut Vec<SkillsBrowserAction>,
) {
    let workspace_trusted = state
        .catalog
        .as_ref()
        .is_some_and(|catalog| catalog.workspace_trusted);

    // Toolbar: repo filter, status filter, search, Check updates, + Add repo.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
        let selected_repo_label = state
            .repo_filter
            .as_deref()
            .unwrap_or("All repos")
            .to_owned();
        let repo_combo = egui::ComboBox::from_id_salt("skills_discover_repo_filter")
            .selected_text(selected_repo_label)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(state.repo_filter.is_none(), "All repos")
                    .clicked()
                {
                    state.repo_filter = None;
                }
                for repo in &state.repos {
                    let id = repo.id.to_string();
                    if ui
                        .selectable_label(state.repo_filter.as_deref() == Some(&id), &id)
                        .clicked()
                    {
                        state.repo_filter = Some(id);
                    }
                }
            })
            .response;
        repo_combo.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::ComboBox, true, "Filter by repository")
        });
        let status_label = match state.discover_status_filter {
            DiscoverStatusFilter::All => "All statuses",
            DiscoverStatusFilter::Available => "Available",
            DiscoverStatusFilter::Installed => "Installed",
            DiscoverStatusFilter::UpdateAvailable => "Update available",
        };
        let status_combo = egui::ComboBox::from_id_salt("skills_discover_status_filter")
            .selected_text(status_label)
            .show_ui(ui, |ui| {
                for (filter, label) in [
                    (DiscoverStatusFilter::All, "All statuses"),
                    (DiscoverStatusFilter::Available, "Available"),
                    (DiscoverStatusFilter::Installed, "Installed"),
                    (DiscoverStatusFilter::UpdateAvailable, "Update available"),
                ] {
                    if ui
                        .selectable_label(state.discover_status_filter == filter, label)
                        .clicked()
                    {
                        state.discover_status_filter = filter;
                    }
                }
            })
            .response;
        status_combo.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::ComboBox, true, "Filter by status")
        });
        ui.add(
            egui::TextEdit::singleline(&mut state.discover_search)
                .id_salt("skills_discover_search")
                .hint_text("Search repository skills…")
                .desired_width(210.0)
                .margin(Margin::symmetric(8, 4)),
        );
        if ui
            .add_enabled(
                !state.checking_updates,
                theme
                    .secondary_button("Check updates")
                    .with_icon(icon::ARROWS_CLOCKWISE),
            )
            .clicked()
        {
            actions.push(SkillsBrowserAction::CheckRepoUpdates(None));
        }
        if ui
            .add(theme.primary_button("Add repo").with_icon(icon::PLUS))
            .clicked()
        {
            state.add_repo_open = !state.add_repo_open;
        }
    });

    // Inline Add Repo form with live URL validation.
    if state.add_repo_open {
        let url_trimmed = state.add_repo_url.trim().to_owned();
        let url_check = validate_git_skill_repo_url(&url_trimmed);
        egui::Frame::new()
            .fill(theme.view_bg)
            .stroke(Stroke::new(1.0, theme.border))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.label(
                    RichText::new("Subscribe to a Git repository")
                        .small()
                        .strong()
                        .color(theme.fg),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut state.add_repo_url)
                        .id_salt("skills_add_repo_url")
                        .hint_text("https://github.com/owner/repo.git")
                        .desired_width(ui.available_width())
                        .margin(Margin::symmetric(8, 5)),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut state.add_repo_label)
                        .id_salt("skills_add_repo_label")
                        .hint_text("Optional label")
                        .desired_width(260.0)
                        .margin(Margin::symmetric(8, 5)),
                );
                if !url_trimmed.is_empty()
                    && let Err(reason) = &url_check
                {
                    ui.label(RichText::new(reason).small().color(theme.danger));
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(url_check.is_ok(), theme.primary_button("Subscribe"))
                        .clicked()
                    {
                        let label_trimmed = state.add_repo_label.trim();
                        let label = (!label_trimmed.is_empty()).then(|| label_trimmed.to_owned());
                        actions.push(SkillsBrowserAction::AddRepo {
                            url: url_trimmed,
                            label,
                        });
                        state.add_repo_url.clear();
                        state.add_repo_label.clear();
                        state.add_repo_open = false;
                    }
                    if ui.add(theme.quiet_button("Cancel", false)).clicked() {
                        state.add_repo_open = false;
                    }
                });
            });
    }

    // Batch install bar when skills are selected.
    if !state.selected_repo_skills.is_empty() {
        let count = state.selected_repo_skills.len();
        egui::Frame::new()
            .fill(theme.accent_soft)
            .stroke(Stroke::new(1.0, theme.accent))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    let selected_label = if count == 1 {
                        "1 skill selected".to_owned()
                    } else {
                        format!("{count} skills selected")
                    };
                    ui.label(
                        RichText::new(selected_label)
                            .small()
                            .strong()
                            .color(theme.fg),
                    );
                    if ui
                        .add(theme.primary_button("Install selected to Global"))
                        .clicked()
                    {
                        let items: Vec<(String, SkillName)> =
                            state.selected_repo_skills.iter().cloned().collect();
                        actions.push(SkillsBrowserAction::InstallRepoSkills {
                            items,
                            scope: SkillScope::Global,
                        });
                    }
                    let proj_btn = ui.add_enabled(
                        has_workspace && workspace_trusted,
                        theme.secondary_button("Install selected to Project"),
                    );
                    if proj_btn.clicked() {
                        let items: Vec<(String, SkillName)> =
                            state.selected_repo_skills.iter().cloned().collect();
                        actions.push(SkillsBrowserAction::InstallRepoSkills {
                            items,
                            scope: SkillScope::Project,
                        });
                    }
                    if !(has_workspace && workspace_trusted) {
                        let _tip = proj_btn.on_disabled_hover_text(
                            "Open a workspace and trust it in the Project skills tab first.",
                        );
                    }
                    if ui.add(theme.quiet_button("Clear", false)).clicked() {
                        state.selected_repo_skills.clear();
                    }
                });
            });
    }

    let q = state.discover_search.trim().to_ascii_lowercase();
    let repos: Vec<GitSkillRepoView> = state.repos.clone();
    let mut rendered_any = false;
    for repo in &repos {
        let repo_id = repo.id.to_string();
        if let Some(filter_id) = &state.repo_filter
            && *filter_id != repo_id
        {
            continue;
        }
        rendered_any = true;
        render_repo_card(
            ui,
            theme,
            repo,
            &q,
            has_workspace && workspace_trusted,
            state,
            actions,
        );
    }
    if !rendered_any {
        ui.add_space(10.0);
        ui.label(
            RichText::new(
                "No Git repositories added yet. Click Add repo to discover and install skills.",
            )
            .color(theme.fg_muted),
        );
    }

    ui.add_space(4.0);
    ui.label(
        RichText::new(
            "Checking for updates never overwrites your local files. Whenever you replace an installed skill, the previous version is saved in Trash.",
        )
        .small()
        .color(theme.fg_muted),
    );
}

fn render_repo_card(
    ui: &mut Ui,
    theme: &HarutalTheme,
    repo: &GitSkillRepoView,
    query: &str,
    can_install_project: bool,
    state: &mut SkillsBrowserState,
    actions: &mut Vec<SkillsBrowserAction>,
) {
    let repo_id = repo.id.to_string();
    let expanded = state.expanded_repos.contains(&repo_id);
    let filtered_skills: Vec<_> = repo
        .skills
        .iter()
        .filter(|skill| match state.discover_status_filter {
            DiscoverStatusFilter::All => true,
            DiscoverStatusFilter::Available => skill.status == DiscoverSkillStatus::Available,
            DiscoverStatusFilter::Installed => skill.status == DiscoverSkillStatus::Installed,
            DiscoverStatusFilter::UpdateAvailable => {
                skill.status == DiscoverSkillStatus::UpdateAvailable
            }
        })
        .filter(|skill| {
            query.is_empty()
                || skill.name.as_ref().to_ascii_lowercase().contains(query)
                || skill
                    .description
                    .as_ref()
                    .to_ascii_lowercase()
                    .contains(query)
        })
        .collect();
    let all_selected = !filtered_skills.is_empty()
        && filtered_skills.iter().all(|s| {
            state
                .selected_repo_skills
                .contains(&(repo_id.clone(), s.name.clone()))
        });

    egui::Frame::new()
        .fill(theme.view_bg)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                if ui
                    .add(
                        theme
                            .quiet_button(
                                if expanded {
                                    "Collapse repo"
                                } else {
                                    "Expand repo"
                                },
                                false,
                            )
                            .icon_only(if expanded {
                                icon::CARET_DOWN
                            } else {
                                icon::CARET_RIGHT
                            })
                            .with_accessible_label(format!("Toggle {}", repo.id))
                            .min_size(egui::vec2(22.0, 22.0)),
                    )
                    .clicked()
                {
                    if expanded {
                        state.expanded_repos.remove(&repo_id);
                    } else {
                        state.expanded_repos.insert(repo_id.clone());
                    }
                }
                let heading = repo.label.as_deref().unwrap_or_else(|| repo.id.as_ref());
                ui.label(RichText::new(heading).strong().color(theme.fg));
                let skills_count_label = if repo.skills.len() == 1 {
                    "1 skill".to_owned()
                } else {
                    format!("{} skills", repo.skills.len())
                };
                ui.label(
                    RichText::new(skills_count_label)
                        .small()
                        .color(theme.fg_muted),
                );
                if let Some(sha) = &repo.pinned_sha {
                    let short = sha.short_hex();
                    theme.paint_pill(ui, &short, theme.fg_muted, theme.code_bg, theme.hairline);
                }
                if repo.update_available {
                    theme.paint_pill(
                        ui,
                        "Update available",
                        theme.warn,
                        theme.warn_soft,
                        theme.warn_border,
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if ui
                        .add(
                            theme
                                .danger_outline_button("Remove")
                                .min_size(egui::vec2(0.0, 22.0)),
                        )
                        .clicked()
                    {
                        actions.push(SkillsBrowserAction::RemoveRepo(repo_id.clone()));
                    }
                    let mut checked = all_selected;
                    if ui.checkbox(&mut checked, "Select all").changed() {
                        for skill in &filtered_skills {
                            let pair = (repo_id.clone(), skill.name.clone());
                            if checked {
                                state.selected_repo_skills.insert(pair);
                            } else {
                                state.selected_repo_skills.remove(&pair);
                            }
                        }
                    }
                });
            });

            if expanded {
                ui.label(
                    RichText::new(repo.url.to_string())
                        .monospace()
                        .size(10.5)
                        .color(theme.fg_muted),
                );
                if filtered_skills.is_empty() {
                    ui.label(
                        RichText::new(
                            "No skills found yet. Click Check updates to fetch the latest list from this repository.",
                        )
                        .small()
                        .color(theme.fg_muted),
                    );
                } else {
                    for skill in filtered_skills {
                        let pair = (repo_id.clone(), skill.name.clone());
                        let mut is_sel = state.selected_repo_skills.contains(&pair);
                        egui::Frame::new()
                            .fill(theme.win_alt)
                            .stroke(Stroke::new(1.0, theme.hairline))
                            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                            .inner_margin(Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                                    let cb_resp = ui.checkbox(&mut is_sel, "");
                                    cb_resp.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::Role::CheckBox,
                                            true,
                                            format!("Select {}", skill.name),
                                        )
                                    });
                                    if cb_resp.changed() {
                                        if is_sel {
                                            state.selected_repo_skills.insert(pair.clone());
                                        } else {
                                            state.selected_repo_skills.remove(&pair);
                                        }
                                    }
                                    ui.label(
                                        RichText::new(skill.name.to_string())
                                            .monospace()
                                            .small()
                                            .strong()
                                            .color(theme.fg),
                                    );
                                    let (label, fg, bg) = match skill.status {
                                        DiscoverSkillStatus::Available => {
                                            ("Available", theme.accent, theme.accent_soft)
                                        }
                                        DiscoverSkillStatus::Installed => {
                                            ("Installed", theme.pos, theme.pos_soft)
                                        }
                                        DiscoverSkillStatus::UpdateAvailable => {
                                            ("Update available", theme.warn, theme.warn_soft)
                                        }
                                    };
                                    theme.paint_pill(ui, label, fg, bg, fg);
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 4.0;
                                            let proj = ui.add_enabled(
                                                can_install_project,
                                                theme
                                                    .secondary_button("Install Project")
                                                    .min_size(egui::vec2(0.0, 22.0)),
                                            );
                                            if proj.clicked() {
                                                actions.push(
                                                    SkillsBrowserAction::InstallRepoSkills {
                                                        items: vec![pair.clone()],
                                                        scope: SkillScope::Project,
                                                    },
                                                );
                                            }
                                            if ui
                                                .add(
                                                    theme
                                                        .secondary_button("Install Global")
                                                        .min_size(egui::vec2(0.0, 22.0)),
                                                )
                                                .clicked()
                                            {
                                                actions.push(
                                                    SkillsBrowserAction::InstallRepoSkills {
                                                        items: vec![pair.clone()],
                                                        scope: SkillScope::Global,
                                                    },
                                                );
                                            }
                                            if ui
                                                .add(
                                                    theme
                                                        .secondary_button("Preview")
                                                        .with_icon(icon::EYE)
                                                        .min_size(egui::vec2(0.0, 22.0)),
                                                )
                                                .clicked()
                                            {
                                                actions.push(SkillsBrowserAction::PreviewSkill(
                                                    SkillPreviewTarget::Repo {
                                                        repo_id: repo.id.clone(),
                                                        name: skill.name.clone(),
                                                    },
                                                ));
                                            }
                                        },
                                    );
                                });
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(skill.description.to_string())
                                            .small()
                                            .color(theme.fg_sec),
                                    )
                                    .wrap(),
                                );
                            });
                    }
                }
            }
        });
}

fn render_trash_tab(
    ui: &mut Ui,
    theme: &HarutalTheme,
    state: &mut SkillsBrowserState,
    actions: &mut Vec<SkillsBrowserAction>,
) {
    if state.trash.is_empty() {
        ui.add_space(12.0);
        ui.label(
            RichText::new(
                "Trash is empty. Skills you remove or replace will appear here so you can restore them anytime.",
            )
            .color(theme.fg_muted),
        );
        return;
    }
    let entries = state.trash.clone();
    for entry in &entries {
        egui::Frame::new()
            .fill(theme.view_bg)
            .stroke(Stroke::new(1.0, theme.border))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(entry.name.to_string())
                            .monospace()
                            .strong()
                            .color(theme.fg),
                    );
                    theme.paint_pill(
                        ui,
                        match entry.scope {
                            SkillScope::Global => "Global",
                            SkillScope::Project => "Project",
                        },
                        theme.fg_muted,
                        theme.code_bg,
                        theme.hairline,
                    );
                    if let Some(note) = &entry.note {
                        ui.label(RichText::new(note).small().color(theme.fg_muted));
                    }
                });
                ui.label(
                    RichText::new(entry.original_path.display().to_string())
                        .monospace()
                        .size(10.5)
                        .color(theme.fg_muted),
                );
                ui.horizontal_wrapped(|ui| {
                    if ui.add(theme.secondary_button("Restore")).clicked() {
                        actions.push(SkillsBrowserAction::RestoreTrash(entry.id));
                    }
                    if state.confirm_delete_trash == Some(entry.id) {
                        if ui
                            .add(theme.danger_button("Confirm permanent delete"))
                            .clicked()
                        {
                            state.confirm_delete_trash = None;
                            actions.push(SkillsBrowserAction::DeleteTrashPermanently(entry.id));
                        }
                        if ui.add(theme.quiet_button("Cancel", false)).clicked() {
                            state.confirm_delete_trash = None;
                        }
                    } else if ui
                        .add(
                            theme
                                .danger_outline_button("Delete permanently")
                                .with_icon(icon::TRASH),
                        )
                        .clicked()
                    {
                        state.confirm_delete_trash = Some(entry.id);
                    }
                });
            });
    }
}

fn render_pending_tab(
    ui: &mut Ui,
    theme: &HarutalTheme,
    state: &mut SkillsBrowserState,
    has_workspace: bool,
    actions: &mut Vec<SkillsBrowserAction>,
) {
    if state.pending_suggestions.is_empty() {
        ui.add_space(12.0);
        ui.label(
            RichText::new(
                "No pending skill suggestions yet. When Harutal notices a reusable workflow during a session, it will suggest turning it into a skill here.",
            )
            .color(theme.fg_muted),
        );
        return;
    }
    let suggestions = state.pending_suggestions.clone();
    state.pending_editor.sync_selection(&suggestions);
    let mut suggestion_actions = Vec::new();

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
        for item in &suggestions {
            let active = state.pending_editor.selected_id == Some(item.id);
            if ui
                .add(
                    theme
                        .quiet_button(item.name.to_string(), active)
                        .min_size(egui::vec2(0.0, 26.0)),
                )
                .clicked()
            {
                state.pending_editor.select(item);
                suggestion_actions.push(SuggestionAction::SelectSuggestion(item.id));
            }
        }
    });

    if let Some(active) = state
        .pending_editor
        .selected_id
        .and_then(|id| suggestions.iter().find(|s| s.id == id))
        .or_else(|| suggestions.first())
    {
        egui::Frame::new()
            .fill(theme.view_bg)
            .stroke(Stroke::new(1.0, theme.border))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                show_suggestion_editor_body(
                    ui,
                    theme,
                    &mut state.pending_editor,
                    active,
                    state.catalog.as_ref(),
                    has_workspace,
                    &mut suggestion_actions,
                );
            });
    }
    for act in suggestion_actions {
        actions.push(SkillsBrowserAction::Suggestion(act));
    }
}

/// Returns a human-friendly display label for a [`SkillOrigin`].
pub(crate) const fn friendly_origin_label(origin: SkillOrigin) -> &'static str {
    match origin {
        SkillOrigin::Project => "Project",
        SkillOrigin::ExtraPath => "Extra folder",
        SkillOrigin::NativeGlobal => "Global",
        SkillOrigin::UserAgents => "~/.agents",
        SkillOrigin::UserSkills => "~/.skills",
        SkillOrigin::Bundled => "Built-in",
    }
}

const fn friendly_status_label(status: SkillStatus) -> &'static str {
    match status {
        SkillStatus::Enabled => "Enabled",
        SkillStatus::Disabled => "Disabled",
        SkillStatus::Stale => "Stale",
        SkillStatus::Locked => "Locked",
        SkillStatus::Archived => "Archived",
    }
}

fn paint_hline(ui: &mut Ui, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, Stroke::new(1.0, color));
}

fn preview_markdown_cache(ctx: &egui::Context) -> Arc<Mutex<CommonMarkCache>> {
    let id = egui::Id::unique("harutal_skill_preview_commonmark_cache");
    if let Some(cache) = ctx.data(|data| data.get_temp::<Arc<Mutex<CommonMarkCache>>>(id)) {
        return cache;
    }
    let cache = Arc::new(Mutex::new(CommonMarkCache::default()));
    ctx.data_mut(|data| data.insert_temp(id, Arc::clone(&cache)));
    cache
}

fn render_skill_preview_modal(
    ctx: &egui::Context,
    theme: &HarutalTheme,
    state: &mut SkillsBrowserState,
) {
    let Some(modal) = state.preview.as_mut() else {
        return;
    };
    let screen = ctx.content_rect();
    let mut close = false;

    // Dim backdrop scrim; clicking outside the card dismisses the modal.
    egui::Area::new(egui::Id::unique("harutal_skill_preview_scrim"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, response) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter().rect_filled(
                rect,
                CornerRadius::ZERO,
                egui::Color32::from_black_alpha(150),
            );
            if response.clicked() {
                close = true;
            }
        });

    let card_w = 780.0_f32.min((screen.width() - 48.0).max(320.0));
    let card_h = (screen.height() * 0.78).clamp(320.0, 660.0);

    egui::Area::new(egui::Id::unique("harutal_skill_preview_modal"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme.win_bg)
                .stroke(Stroke::new(1.0, theme.border))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX + 2))
                .inner_margin(Margin::symmetric(16, 14))
                .show(ui, |ui| {
                    ui.set_width(card_w);
                    ui.set_min_width(card_w);
                    ui.set_max_height(card_h);
                    ui.spacing_mut().item_spacing.y = 8.0;

                    // Header row: skill name + source pill + × close button.
                    egui::Sides::new().shrink_left().show(
                        ui,
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let title = modal
                                .document
                                .as_ref()
                                .map_or(modal.title.as_str(), |doc| doc.name.as_ref());
                            ui.label(
                                RichText::new(title)
                                    .monospace()
                                    .size(15.0)
                                    .strong()
                                    .color(theme.fg),
                            );
                            if let Some(doc) = &modal.document {
                                theme.paint_pill(
                                    ui,
                                    &doc.source_label,
                                    theme.accent,
                                    theme.accent_soft,
                                    theme.accent,
                                );
                            }
                        },
                        |ui| {
                            if ui
                                .add(
                                    theme
                                        .quiet_button("Close skill preview", false)
                                        .icon_only(icon::X)
                                        .with_accessible_label("Close skill preview")
                                        .min_size(egui::vec2(26.0, 26.0)),
                                )
                                .clicked()
                            {
                                close = true;
                            }
                        },
                    );

                    // Location path + Raw / Rendered toggle.
                    if let Some(doc) = &modal.document {
                        egui::Sides::new().shrink_left().show(
                            ui,
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&doc.location)
                                            .monospace()
                                            .size(10.5)
                                            .color(theme.fg_muted),
                                    )
                                    .truncate(),
                                );
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                if ui
                                    .add(
                                        theme
                                            .quiet_button("Rendered", modal.show_rendered)
                                            .min_size(egui::vec2(0.0, 24.0)),
                                    )
                                    .clicked()
                                {
                                    modal.show_rendered = true;
                                }
                                if ui
                                    .add(
                                        theme
                                            .quiet_button("Raw SKILL.md", !modal.show_rendered)
                                            .min_size(egui::vec2(0.0, 24.0)),
                                    )
                                    .clicked()
                                {
                                    modal.show_rendered = false;
                                }
                            },
                        );

                        if doc.files.len() > 1 {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                                ui.label(RichText::new("Files:").small().color(theme.fg_muted));
                                for file in &doc.files {
                                    theme.paint_pill(
                                        ui,
                                        file,
                                        theme.fg_sec,
                                        theme.code_bg,
                                        theme.hairline,
                                    );
                                }
                            });
                        }
                    }

                    // Body region with explicit bounded scroll height.
                    let reserved_chrome = 152.0_f32;
                    let scroll_h = (card_h - reserved_chrome).max(160.0);
                    egui::Frame::new()
                        .fill(theme.code_bg)
                        .stroke(Stroke::new(1.0, theme.hairline))
                        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ScrollArea::vertical()
                                .id_salt("harutal_skill_preview_scroll")
                                .max_height(scroll_h)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    if modal.loading {
                                        ui.label(
                                            RichText::new("Loading skill preview…")
                                                .small()
                                                .color(theme.fg_muted),
                                        );
                                    } else if let Some(error) = &modal.error {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(error).small().color(theme.danger),
                                            )
                                            .wrap(),
                                        );
                                    } else if let Some(doc) = &modal.document {
                                        if modal.show_rendered {
                                            ui.label(
                                                RichText::new(doc.description.as_ref())
                                                    .small()
                                                    .italics()
                                                    .color(theme.fg_sec),
                                            );
                                            ui.add_space(6.0);
                                            ui.separator();
                                            ui.add_space(6.0);
                                            let cache = preview_markdown_cache(ui.ctx());
                                            if let Ok(mut guard) = cache.lock() {
                                                ui.style_mut().wrap_mode = None;
                                                ui.style_mut().spacing.scroll =
                                                    egui::style::ScrollStyle::thin();
                                                CommonMarkViewer::new()
                                                    .table_column_spacing(14.0)
                                                    .show(ui, &mut guard, &doc.body);
                                            }
                                        } else {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&doc.raw_markdown)
                                                        .monospace()
                                                        .size(12.0)
                                                        .color(theme.fg),
                                                )
                                                .wrap()
                                                .selectable(true),
                                            );
                                        }
                                    }
                                });
                        });

                    // Footer: Copy + Close.
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if ui
                                .add(
                                    theme
                                        .secondary_button("Close")
                                        .min_size(egui::vec2(0.0, 26.0)),
                                )
                                .clicked()
                            {
                                close = true;
                            }
                            if let Some(doc) = &modal.document
                                && ui
                                    .add(
                                        theme
                                            .secondary_button("Copy")
                                            .with_icon(icon::COPY)
                                            .min_size(egui::vec2(0.0, 26.0)),
                                    )
                                    .clicked()
                            {
                                ui.ctx().copy_text(doc.raw_markdown.clone());
                            }
                        });
                    });
                });
        });

    if close {
        state.preview = None;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use harutal_core::skills::{
        DiscoverableSkill, GitSkillRepoId, GitSkillRepoUrl, SkillDescription,
    };
    use harutal_core::subagent::GitCommitOid;

    use super::*;

    fn test_state(trusted: bool) -> SkillsBrowserState {
        SkillsBrowserState {
            catalog: Some(SkillsCatalogView {
                workspace: Some(PathBuf::from("/ws")),
                workspace_trusted: trusted,
                skills: vec![SkillSummary {
                    name: SkillName::try_new("writing-for-agents".to_owned()).unwrap(),
                    description: SkillDescription::try_new("Bundled authoring guide.".to_owned())
                        .unwrap(),
                    scope: SkillScope::Global,
                    origin: SkillOrigin::Bundled,
                    status: SkillStatus::Enabled,
                    rank: 600,
                    path: PathBuf::from("bundled://writing-for-agents"),
                    read_only: true,
                    model_invocable: true,
                    user_invocable: true,
                    lint_findings: Vec::new(),
                    scan_findings: Vec::new(),
                }],
                collisions: Vec::new(),
            }),
            repos: vec![GitSkillRepoView {
                id: GitSkillRepoId::try_new("owner/repo".to_owned()).unwrap(),
                url: GitSkillRepoUrl::try_new("https://github.com/owner/repo.git".to_owned())
                    .unwrap(),
                label: None,
                pinned_sha: Some(
                    GitCommitOid::from_hex("0123456789abcdef0123456789abcdef01234567").unwrap(),
                ),
                upstream_sha: None,
                update_available: true,
                skills: vec![DiscoverableSkill {
                    name: SkillName::try_new("demo-skill".to_owned()).unwrap(),
                    description: SkillDescription::try_new("Demo skill from git.".to_owned())
                        .unwrap(),
                    path: "skills/demo-skill".to_owned(),
                    status: DiscoverSkillStatus::Available,
                    commit_sha: None,
                }],
                last_checked_at: None,
            }],
            expanded_repos: BTreeSet::from(["owner/repo".to_owned()]),
            ..SkillsBrowserState::default()
        }
    }

    #[test]
    fn project_tab_shows_trust_banner_and_emits_trust_action() {
        let mut state = test_state(false);
        state.tab = SkillsTab::Project;
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1080.0, 720.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, st: &mut (SkillsBrowserState, Vec<SkillsBrowserAction>)| {
                    let theme = HarutalTheme::breeze_dark();
                    theme.apply_to_ctx(ui.ctx());
                    st.1 = show_skills_browser(ui, &theme, &mut st.0, true, None);
                },
                (state, Vec::new()),
            );
        harness.step();
        assert!(
            harness
                .query_by_label_contains("Workspace not trusted yet")
                .is_some()
        );
        harness.get_by_label("Trust this workspace").click();
        harness.step();
        assert!(
            harness
                .state()
                .1
                .contains(&SkillsBrowserAction::SetWorkspaceTrust(true))
        );
    }

    #[test]
    fn discover_tab_shows_git_repos_and_phase_4b_providers() {
        let mut state = test_state(true);
        state.tab = SkillsTab::Discover;
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1080.0, 720.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, st: &mut (SkillsBrowserState, Vec<SkillsBrowserAction>)| {
                    let theme = HarutalTheme::breeze_dark();
                    theme.apply_to_ctx(ui.ctx());
                    st.1 = show_skills_browser(ui, &theme, &mut st.0, true, None);
                },
                (state, Vec::new()),
            );
        harness.step();
        assert!(
            harness
                .query_all_by_label_contains("demo-skill")
                .next()
                .is_some()
        );
        assert!(harness.query_by_label_contains("0123456").is_some());
        harness.get_by_label("ClawHub").click();
        harness.step();
        assert!(
            harness
                .query_all_by_label_contains("Coming soon")
                .next()
                .is_some()
        );
    }

    #[test]
    fn discover_add_repo_validates_url_before_subscribing() {
        let mut state = test_state(true);
        state.tab = SkillsTab::Discover;
        state.add_repo_open = true;
        state.add_repo_url = "ftp://example.com/bad.git".to_owned();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1080.0, 720.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, st: &mut (SkillsBrowserState, Vec<SkillsBrowserAction>)| {
                    let theme = HarutalTheme::breeze_dark();
                    theme.apply_to_ctx(ui.ctx());
                    st.1 = show_skills_browser(ui, &theme, &mut st.0, true, None);
                },
                (state, Vec::new()),
            );
        harness.step();
        assert!(
            harness
                .query_by_label_contains("must use https://")
                .is_some()
        );
        harness.state_mut().0.add_repo_url = "https://github.com/owner/new-repo.git".to_owned();
        harness.state_mut().0.add_repo_label = "Team skills".to_owned();
        harness.step();
        harness.get_by_label("Subscribe").click();
        harness.step();
        assert!(harness.state().1.contains(&SkillsBrowserAction::AddRepo {
            url: "https://github.com/owner/new-repo.git".to_owned(),
            label: Some("Team skills".to_owned()),
        }));
    }

    #[test]
    fn trash_tab_supports_restore_and_two_step_permanent_delete() {
        let trash_id = SkillTrashId::from_u128(42);
        let mut state = test_state(true);
        state.tab = SkillsTab::Trash;
        state.trash = vec![SkillTrashEntry {
            id: trash_id,
            name: SkillName::try_new("old-skill".to_owned()).unwrap(),
            scope: SkillScope::Global,
            origin: SkillOrigin::NativeGlobal,
            original_path: PathBuf::from("/skills/old-skill"),
            workspace: None,
            deleted_at: harutal_core::ids::MillisTimestamp::new(
                jiff::Timestamp::from_second(2_000).unwrap(),
            ),
            note: Some("moved to trash".to_owned()),
        }];
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1080.0, 720.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, st: &mut (SkillsBrowserState, Vec<SkillsBrowserAction>)| {
                    let theme = HarutalTheme::breeze_dark();
                    theme.apply_to_ctx(ui.ctx());
                    st.1 = show_skills_browser(ui, &theme, &mut st.0, true, None);
                },
                (state, Vec::new()),
            );
        harness.step();
        harness.get_by_label("Restore").click();
        harness.step();
        assert!(
            harness
                .state()
                .1
                .contains(&SkillsBrowserAction::RestoreTrash(trash_id))
        );
        harness.get_by_label("Delete permanently").click();
        harness.step();
        harness.step();
        harness.get_by_label("Confirm permanent delete").click();
        harness.step();
        assert!(
            harness
                .state()
                .1
                .contains(&SkillsBrowserAction::DeleteTrashPermanently(trash_id))
        );
    }

    #[test]
    fn pending_tab_reuses_suggestion_editor() {
        let suggestion = PendingSkillSuggestion {
            id: harutal_core::ids::SkillSuggestionId::from_u128(77),
            source_session_id: harutal_core::ids::SessionId::from_u128(78),
            snapshot_seq: harutal_core::ids::Seq(4),
            name: SkillName::try_new("triage-pr".to_owned()).unwrap(),
            description: SkillDescription::try_new("Use when triaging PRs.".to_owned()).unwrap(),
            blocks: vec![harutal_core::ids::BlockRange {
                from: harutal_core::ids::BlockId::new(1),
                to: harutal_core::ids::BlockId::new(1),
            }],
            created_at: harutal_core::ids::MillisTimestamp::new(
                jiff::Timestamp::from_second(1_000).unwrap(),
            ),
            updated_at: harutal_core::ids::MillisTimestamp::new(
                jiff::Timestamp::from_second(1_000).unwrap(),
            ),
            collision_note: None,
        };
        let mut state = test_state(true);
        state.tab = SkillsTab::Pending;
        state.pending_suggestions = vec![suggestion.clone()];
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1080.0, 720.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, st: &mut (SkillsBrowserState, Vec<SkillsBrowserAction>)| {
                    let theme = HarutalTheme::breeze_dark();
                    theme.apply_to_ctx(ui.ctx());
                    st.1 = show_skills_browser(ui, &theme, &mut st.0, true, None);
                },
                (state, Vec::new()),
            );
        harness.step();
        assert!(harness.query_by_label_contains("triage-pr").is_some());
        harness.get_by_label("Reject").click();
        harness.step();
        assert!(harness.state().1.contains(&SkillsBrowserAction::Suggestion(
            SuggestionAction::Reject(suggestion.id)
        )));
    }

    #[test]
    fn skill_issue_row_opens_paradox_tooltip_explaining_fix() {
        use std::time::Duration;

        use harutal_core::compaction::{CacheUsage, CompactionPolicy};
        use harutal_core::skills::SkillLintFinding;

        use crate::context_meter::FullCompactionState;
        use crate::paradox_tooltip::{ParadoxTooltipState, TooltipData};

        let mut state = test_state(true);
        state.catalog.as_mut().unwrap().skills[0].lint_findings = vec![SkillLintFinding {
            code: "oversized_body".to_owned(),
            severity: SkillLintSeverity::Warning,
            message: "SKILL.md is 730 lines long — keeping it under 180 lines works best."
                .to_owned(),
            path: Some("SKILL.md".to_owned()),
        }];
        state
            .expanded_findings
            .insert("bundled:writing-for-agents".to_owned());
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1080.0, 720.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui,
                 st: &mut (
                    SkillsBrowserState,
                    Vec<SkillsBrowserAction>,
                    ParadoxTooltipState,
                )| {
                    let theme = HarutalTheme::breeze_dark();
                    theme.apply_to_ctx(ui.ctx());
                    st.2.begin_frame();
                    st.1 = show_skills_browser(ui, &theme, &mut st.0, true, Some(&mut st.2));
                    let data = TooltipData {
                        last_input_tokens: Some(1_000),
                        last_cached_input_tokens: Some(500),
                        session_cache: CacheUsage {
                            input_tokens: 1_000,
                            cached_input_tokens: 500,
                            requests: 1,
                        },
                        since_compaction_cache: CacheUsage {
                            input_tokens: 1_000,
                            cached_input_tokens: 500,
                            requests: 1,
                        },
                        effective_input_tokens: 869_952,
                        context_window: 1_000_000,
                        output_limit_tokens: 128_000,
                        policy: CompactionPolicy::default(),
                        idle: true,
                        full_compaction: FullCompactionState::Idle,
                        summaries_count: 0,
                        summaries_chars: 0,
                        provider: Some("mock"),
                        model: Some("mock-model"),
                        model_display: None,
                        reasoning: None,
                        stateful_responses: false,
                        response_state_mode: "stateless",
                        detected_response_state: None,
                        agents_md_files: Vec::new(),
                        agents_md_chars: 0,
                        workspace_path: None,
                        session_count: 0,
                        max_image_bytes: 10 * 1024 * 1024,
                        max_images_per_message: 8,
                        max_message_image_bytes: 20 * 1024 * 1024,
                    };
                    let _ = st.2.show(ui.ctx(), &theme, &data);
                },
                (state, Vec::new(), ParadoxTooltipState::default()),
            );
        harness.step();
        assert!(
            harness
                .query_by_label_contains("SKILL.md is 730 lines long")
                .is_some()
        );
        harness
            .get_by_label_contains("SKILL.md is 730 lines long")
            .hover();
        for _ in 0..30 {
            harness.step();
            std::thread::sleep(Duration::from_millis(15));
            if harness.state().2.is_open() {
                break;
            }
        }
        harness.step();
        assert!(
            harness.state().2.is_open(),
            "hovering a skill finding opens its Paradox tooltip"
        );
        assert!(
            harness
                .query_by_label_contains("SKILL.md is too long")
                .is_some(),
            "the tooltip names what the warning is"
        );
        assert!(
            harness.query_by_label_contains("Fix:").is_some(),
            "the tooltip explains how to fix it"
        );
    }

    #[test]
    fn preview_buttons_emit_catalog_and_repo_targets_and_modal_toggles() {
        use harutal_core::skills::{
            DiscoverSkillStatus, DiscoverableSkill, GitSkillRepoId, GitSkillRepoUrl,
            GitSkillRepoView,
        };

        let mut state = test_state(true);
        state.repos = vec![GitSkillRepoView {
            id: GitSkillRepoId::try_new("owner/demo".to_owned()).unwrap(),
            url: GitSkillRepoUrl::try_new("https://github.com/owner/demo.git".to_owned()).unwrap(),
            label: None,
            pinned_sha: None,
            upstream_sha: None,
            update_available: false,
            skills: vec![DiscoverableSkill {
                name: SkillName::try_new("repo-alpha".to_owned()).unwrap(),
                description: SkillDescription::try_new("Alpha skill.".to_owned()).unwrap(),
                path: "skills/repo-alpha".to_owned(),
                status: DiscoverSkillStatus::Available,
                commit_sha: None,
            }],
            last_checked_at: None,
        }];
        state.expanded_repos.insert("owner/demo".to_owned());

        let mut harness = Harness::builder()
            .with_size(egui::vec2(1080.0, 760.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, st: &mut (SkillsBrowserState, Vec<SkillsBrowserAction>)| {
                    let theme = HarutalTheme::breeze_dark();
                    theme.apply_to_ctx(ui.ctx());
                    st.1 = show_skills_browser(ui, &theme, &mut st.0, true, None);
                },
                (state, Vec::new()),
            );
        harness.step();
        harness.get_by_label("Preview").click();
        harness.step();
        assert!(matches!(
            harness.state().1.as_slice(),
            [SkillsBrowserAction::PreviewSkill(
                SkillPreviewTarget::Catalog {
                    name,
                    origin: SkillOrigin::Bundled,
                    ..
                }
            )] if name.as_ref() == "writing-for-agents"
        ));

        harness.get_by_label("Discover Skills").click();
        harness.step();
        harness.get_by_label("Preview").click();
        harness.step();
        assert!(matches!(
            harness.state().1.as_slice(),
            [SkillsBrowserAction::PreviewSkill(
                SkillPreviewTarget::Repo { repo_id, name }
            )] if repo_id.as_ref() == "owner/demo" && name.as_ref() == "repo-alpha"
        ));

        // Populate modal with a preview document and toggle Raw <-> Rendered -> Close.
        harness.state_mut().0.preview = Some(SkillPreviewModalState {
            request_id: 1,
            title: "repo-alpha".to_owned(),
            loading: false,
            document: Some(SkillPreviewDocument {
                name: SkillName::try_new("repo-alpha".to_owned()).unwrap(),
                description: SkillDescription::try_new("Alpha skill.".to_owned()).unwrap(),
                source_label: "Git repo · owner/demo @ abc1234".to_owned(),
                location: "skills/repo-alpha/SKILL.md".to_owned(),
                raw_markdown: "---\nname: repo-alpha\n---\n\n# Alpha heading\n\nBody text.\n"
                    .to_owned(),
                body: "# Alpha heading\n\nBody text.\n".to_owned(),
                files: vec!["SKILL.md".to_owned(), "references/guide.md".to_owned()],
            }),
            error: None,
            show_rendered: false,
        });
        harness.step();
        harness.step();
        assert!(
            harness
                .query_by_label_contains("name: repo-alpha")
                .is_some()
        );
        assert!(
            harness
                .query_by_label_contains("references/guide.md")
                .is_some()
        );
        harness.get_by_label("Rendered").click();
        harness.step();
        assert!(harness.state().0.preview.as_ref().unwrap().show_rendered);
        assert!(harness.query_by_label_contains("Alpha heading").is_some());
        harness.get_by_label("Close").click();
        harness.step();
        assert!(harness.state().0.preview.is_none());
    }
}
