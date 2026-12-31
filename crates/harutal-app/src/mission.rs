//! Option B flat high-density session & subagent tree-table, right-hand Live Triage Inspector,
//! and bound approval review (`Ctrl+0`).
//!
//! Progressive disclosure inside the slide-out left sidebar:
//! - Medium (`420..879 px` or unexpanded wide): flat hairline tree-table with fixed right-side
//!   columns (`Context` + `Updated`, plus `Activity` when `>= 620 px`).
//! - Expanded Master-Detail (`expanded && >= 880 px`): flat hairline tree-table on the left
//!   paired with a live right-hand Triage Inspector showing lineage, model/context/workspace
//!   metadata, pending approval details (opening the bound focus-trapped review modal),
//!   latest activity, worktree diff / changed files, and quick child navigation.

use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::time::Duration;

use egui::{
    Color32, CornerRadius, EventFilter, FocusDirection, Id, Key, Margin, Modifiers, RichText, Role,
    ScrollArea, Sense, Stroke, Ui, WidgetInfo,
};
use egui_phosphor::regular as icon;
use harutal_core::events::SessionEvent;
use harutal_core::ids::{ApprovalId, SessionId};
use harutal_core::llm::UsageStats;
use harutal_core::policy::ApprovalDecision;
use harutal_core::subagent::{
    DataPayloadRef, SubagentStatus, SwarmAuthor, SwarmMention, WorktreeDiffSummary,
};
use harutal_store::projection::UiTimelineItem;

use crate::approval_card::{
    ApprovalCardData, no_sandbox_caveat, paint_kbd_hint, show_approval_header_and_arguments,
};
use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, mix_color};
use crate::sidebar::{
    SidebarNavState, format_updated_at, sanitize_untrusted_text, workspace_display_name,
};
use crate::view_model::{AppViewModel, SessionListItem, SessionUiStatus, SessionViewModel};

/// Actions emitted by Mission Control back to the app shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MissionAction {
    /// Zoom into the selected session view.
    OpenSession(SessionId),
    /// Create a new session in the open workspace.
    NewSession,
    /// Open or switch the workspace folder.
    OpenWorkspace,
    /// Resolve one exact pending approval from its review.
    DecideApproval {
        /// Session owning the approval gate.
        session_id: SessionId,
        /// Exact approval identifier displayed in the review.
        approval_id: ApprovalId,
        /// Allow once or deny.
        decision: ApprovalDecision,
    },
}

/// Session and approval identifiers a Mission Control review is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissionApprovalTarget {
    /// Session that owns the pending approval.
    pub session_id: SessionId,
    /// Exact pending approval identifier shown in the review.
    pub approval_id: ApprovalId,
}

/// Which review control currently holds keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ReviewButton {
    /// Approve only this exact call.
    AllowOnce,
    /// Reject this call.
    Deny,
    /// Close the review without deciding.
    #[default]
    Close,
}

impl ReviewButton {
    #[must_use]
    const fn index(self) -> usize {
        match self {
            Self::AllowOnce => 0,
            Self::Deny => 1,
            Self::Close => 2,
        }
    }

    #[must_use]
    const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::AllowOnce),
            1 => Some(Self::Deny),
            2 => Some(Self::Close),
            _ => None,
        }
    }

    #[must_use]
    const fn next(self) -> Self {
        match self {
            Self::AllowOnce => Self::Deny,
            Self::Deny => Self::Close,
            Self::Close => Self::AllowOnce,
        }
    }

    #[must_use]
    const fn previous(self) -> Self {
        match self {
            Self::AllowOnce => Self::Close,
            Self::Deny => Self::AllowOnce,
            Self::Close => Self::Deny,
        }
    }

    #[must_use]
    const fn label(self) -> &'static str {
        match self {
            Self::AllowOnce => "Allow once",
            Self::Deny => "Deny",
            Self::Close => "Close review",
        }
    }
}

/// Persistent state for Mission Control's full approval review.
///
/// The review stays bound to one session and approval identifier. If that pending approval
/// disappears or is replaced, the review closes instead of retargeting the next request.
#[derive(Debug, Default)]
pub struct MissionApprovalReviewState {
    target: Option<MissionApprovalTarget>,
    focused: ReviewButton,
    needs_initial_focus: bool,
    previous_focus: Option<Id>,
    button_ids: [Option<Id>; 3],
}

impl MissionApprovalReviewState {
    /// Returns the session and approval identifier currently under review.
    #[must_use]
    pub fn target(&self) -> Option<MissionApprovalTarget> {
        self.target
    }

    /// Returns whether a full approval review is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.target.is_some()
    }

    fn open(&mut self, target: MissionApprovalTarget, ctx: &egui::Context) {
        if self.target == Some(target) {
            return;
        }
        let focused = ctx.memory(|memory| memory.focused());
        let focused_review_button = focused.is_some_and(|id| {
            self.button_ids
                .iter()
                .flatten()
                .any(|button_id| *button_id == id)
        });
        if !focused_review_button {
            self.previous_focus = focused;
        }
        self.target = Some(target);
        self.focused = ReviewButton::Close;
        self.needs_initial_focus = true;
        self.button_ids = [None; 3];
    }

    /// Closes the review without deciding and restores the previously focused widget.
    pub fn close(&mut self, ctx: &egui::Context) {
        if self.target.is_none() {
            return;
        }
        self.restore_focus(ctx);
        self.reset();
    }

    fn reset(&mut self) {
        self.target = None;
        self.focused = ReviewButton::Close;
        self.needs_initial_focus = false;
        self.previous_focus = None;
        self.button_ids = [None; 3];
    }

    fn restore_focus(&self, ctx: &egui::Context) {
        let current = ctx.memory(|memory| memory.focused());
        let previous_is_review_button = self.previous_focus.is_some_and(|id| {
            self.button_ids
                .iter()
                .flatten()
                .any(|button_id| *button_id == id)
        });
        match self.previous_focus {
            Some(previous) if !previous_is_review_button => {
                ctx.memory_mut(|memory| memory.request_focus(previous));
            }
            _ => {
                if let Some(current_id) = current {
                    ctx.memory_mut(|memory| memory.surrender_focus(current_id));
                }
            }
        }
    }
}

/// Width breakpoint at which the slide-out sidebar reveals side-by-side table columns.
pub const SIDEBAR_MEDIUM_WIDTH: f32 = 420.0;

/// Width breakpoint at which the tree-table reveals the dedicated `Activity` column.
pub const SIDEBAR_ACTIVITY_WIDTH: f32 = 620.0;

/// Width breakpoint at which the expanded slide-out sidebar opens the right-hand Triage Inspector.
pub const SIDEBAR_MASTER_DETAIL_WIDTH: f32 = 880.0;

/// Maximum subagents expanded automatically under a root before auto-folding settled children.
pub const AUTO_EXPAND_SUBAGENT_LIMIT: usize = 4;

/// Persistent per-root fold override (`Some(true)` = expanded, `Some(false)` = collapsed).
type SubagentFoldMap = std::collections::BTreeMap<SessionId, bool>;

/// Borrowed spawn/settle metadata for a child subagent read from its parent session's timeline.
struct SubagentTimelineMeta<'a> {
    model: &'a str,
    status: Option<SubagentStatus>,
    diff_summary: Option<&'a WorktreeDiffSummary>,
    data_ref: Option<&'a DataPayloadRef>,
    duration: Option<Duration>,
}

fn subagent_timeline_meta<'a>(
    app: &'a AppViewModel,
    item: &SessionListItem,
) -> Option<SubagentTimelineMeta<'a>> {
    let lineage = item.lineage.as_ref()?;
    let parent = app.session(lineage.parent_session_id)?;
    parent.timeline().iter().rev().find_map(|entry| {
        if let UiTimelineItem::Subagent {
            child_session_id,
            model,
            status,
            diff_summary,
            data_ref,
            duration,
            ..
        } = entry
            && *child_session_id == item.session_id
        {
            Some(SubagentTimelineMeta {
                model: model.as_ref(),
                status: *status,
                diff_summary: diff_summary.as_ref(),
                data_ref: data_ref.as_ref(),
                duration: *duration,
            })
        } else {
            None
        }
    })
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 10_000 {
        format!("{:.0}k", tokens as f64 / 1_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn session_context_window(
    app: &AppViewModel,
    session: &SessionViewModel,
    item: &SessionListItem,
) -> NonZeroU64 {
    if let Some(route) = &session.projection.route {
        if let Some(window) = app
            .config_summary()
            .model_context_window(&route.provider, &route.model)
        {
            return window;
        }
        if app.top_bar.provider.as_ref() == Some(&route.provider)
            && app.top_bar.model.as_ref() == Some(&route.model)
        {
            return app.top_bar.context_window;
        }
    } else if let Some(lineage) = &item.lineage
        && let Some(parent) = app.session(lineage.parent_session_id)
        && let Some((provider, model)) =
            parent
                .timeline()
                .iter()
                .rev()
                .find_map(|entry| match entry {
                    UiTimelineItem::Subagent {
                        child_session_id,
                        provider,
                        model,
                        ..
                    } if *child_session_id == item.session_id => Some((provider, model)),
                    _ => None,
                })
        && let Some(window) = app.config_summary().model_context_window(provider, model)
    {
        return window;
    }
    app.top_bar.context_window
}

fn session_total_usage(session: &SessionViewModel) -> UsageStats {
    session
        .raw_events()
        .iter()
        .fold(session.sealed_usage(), |total, envelope| {
            match &envelope.event {
                SessionEvent::Usage {
                    input_tokens,
                    output_tokens,
                    reasoning_tokens,
                    cached_input_tokens,
                    ..
                } => total.saturating_add(UsageStats {
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    reasoning_tokens: *reasoning_tokens,
                    cached_input_tokens: *cached_input_tokens,
                }),
                _ => total,
            }
        })
}

/// Sums recorded `subagent/settled` usage entries for one child from its parent's timeline.
///
/// Used as a fallback before a child's own log `Usage` events are loaded (or when a fixture only
/// carries `subagent/spawned`/`subagent/settled` in the parent log), never summed on top of
/// non-zero child-log usage so invocations are never double-counted.
fn child_settled_usage(app: &AppViewModel, item: &SessionListItem) -> UsageStats {
    let Some(lineage) = &item.lineage else {
        return UsageStats::default();
    };
    let Some(parent) = app.session(lineage.parent_session_id) else {
        return UsageStats::default();
    };
    parent
        .timeline()
        .iter()
        .fold(UsageStats::default(), |acc, entry| match entry {
            UiTimelineItem::Subagent {
                child_session_id,
                usage: Some(usage),
                ..
            } if *child_session_id == item.session_id => acc.saturating_add(*usage),
            _ => acc,
        })
}

fn effective_item_usage(app: &AppViewModel, item: &SessionListItem) -> UsageStats {
    let from_log = app
        .session(item.session_id)
        .map(session_total_usage)
        .unwrap_or_default();
    if item.lineage.is_none() || from_log.total_tokens() > 0 {
        from_log
    } else {
        child_settled_usage(app, item)
    }
}

fn root_tree_total_usage(app: &AppViewModel, root_session_id: SessionId) -> UsageStats {
    let mut seen = BTreeSet::new();
    let mut total = UsageStats::default();
    for item in &app.sessions {
        let belongs = item.session_id == root_session_id
            || item
                .lineage
                .as_ref()
                .is_some_and(|lineage| lineage.root_session_id == root_session_id);
        if belongs && seen.insert(item.session_id) {
            total = total.saturating_add(effective_item_usage(app, item));
        }
    }
    total
}

fn format_compact_duration(duration: Duration) -> String {
    let secs = duration.as_secs_f64();
    if secs >= 60.0 {
        let mins = (secs / 60.0).floor() as u64;
        let rem = (secs % 60.0).round() as u64;
        format!("{mins}m {rem}s")
    } else if secs >= 10.0 {
        format!("{secs:.0}s")
    } else {
        format!("{secs:.1}s")
    }
}

fn session_row_title(item: &SessionListItem) -> String {
    if let Some(lineage) = &item.lineage {
        lineage.name.to_string()
    } else {
        item.title
            .as_deref()
            .map(|s| sanitize_untrusted_text(s, 72))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                item.preview
                    .as_deref()
                    .map(|s| crate::sidebar::clean_session_title(s, 72))
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "Untitled session".to_owned())
    }
}

fn session_lineage_crumb(app: &AppViewModel, item: &SessionListItem) -> String {
    let Some(mut lineage) = item.lineage.as_ref() else {
        return "Root session".to_owned();
    };
    let mut parts = vec![lineage.name.to_string()];
    let mut guard = 0usize;
    while guard < 16 {
        guard += 1;
        let parent_id = lineage.parent_session_id;
        let Some(parent_item) = app.sessions.iter().find(|s| s.session_id == parent_id) else {
            break;
        };
        if let Some(parent_lineage) = parent_item.lineage.as_ref() {
            parts.push(parent_lineage.name.to_string());
            lineage = parent_lineage;
        } else {
            parts.push(session_row_title(parent_item));
            break;
        }
    }
    parts.reverse();
    parts.join(" / ")
}

fn normalize_for_dedup(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn status_badge_spec(
    is_active: bool,
    pending_approval: bool,
    sub_meta: Option<&SubagentTimelineMeta<'_>>,
    theme: &HarutalTheme,
) -> (&'static str, Color32, Color32) {
    if pending_approval {
        return ("Approval", theme.warn, theme.warn_soft);
    }
    if is_active {
        return ("Running", theme.accent, theme.accent_soft);
    }
    if let Some(status) = sub_meta.and_then(|meta| meta.status) {
        return match status {
            SubagentStatus::Completed => ("Completed", theme.pos, theme.pos_soft),
            SubagentStatus::TimedOut => ("Timed out", theme.warn, theme.warn_soft),
            SubagentStatus::Cancelled => ("Cancelled", theme.fg_muted, theme.btn_bg),
            SubagentStatus::Failed | SubagentStatus::BudgetExhausted => {
                ("Failed", theme.danger, theme.danger_soft)
            }
            SubagentStatus::MaxStepsReached => ("Max steps", theme.warn, theme.warn_soft),
        };
    }
    ("Idle", theme.fg_muted, theme.btn_bg)
}

fn derive_non_duplicate_activity(
    app: &AppViewModel,
    item: &SessionListItem,
    row_title: &str,
    sub_meta: Option<&SubagentTimelineMeta<'_>>,
) -> Option<String> {
    let norm_title = normalize_for_dedup(row_title);
    let loaded = app.session(item.session_id);
    let candidate = loaded
        .and_then(|s| s.block_summaries.values().last().map(|b| b.preview.clone()))
        .or_else(|| item.preview.clone())
        .map(|s| sanitize_untrusted_text(&s, 72))
        .filter(|s| !s.is_empty());

    if let Some(text) = candidate
        && normalize_for_dedup(&text) != norm_title
    {
        return Some(text);
    }
    if let Some(meta) = sub_meta {
        if let Some(data_ref) = meta.data_ref {
            return Some(data_ref.shape().describe());
        }
        return Some(meta.model.to_owned());
    }
    let blocks = loaded.map_or(0, |s| s.block_summaries.len());
    if blocks > 0 {
        return Some(format!(
            "{blocks} {}",
            if blocks == 1 { "block" } else { "blocks" }
        ));
    }
    None
}

/// Renders the standalone full-width session overview (used by standalone callers and tests).
pub fn show_mission_control(
    ui: &mut Ui,
    app: &AppViewModel,
    theme: &HarutalTheme,
    review: &mut MissionApprovalReviewState,
) -> Vec<MissionAction> {
    let mut actions = Vec::new();
    let header_x = ui.max_rect().x_range();
    let header_resp = egui::Frame::new()
        .fill(theme.win_alt)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            egui::Sides::new().spacing(12.0).shrink_left().show(
                ui,
                |ui| {
                    if let Some(ws) = &app.workspace {
                        let proj_name = workspace_display_name(ws);
                        let path_str = ws.display().to_string();
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            ui.label(
                                RichText::new(&proj_name)
                                    .size(14.0)
                                    .strong()
                                    .color(theme.fg),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&path_str)
                                        .monospace()
                                        .small()
                                        .color(theme.fg_muted),
                                )
                                .truncate(),
                            );
                        });
                    } else {
                        ui.label(
                            RichText::new("Sessions")
                                .size(14.0)
                                .strong()
                                .color(theme.fg),
                        );
                    }
                },
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if ui
                            .add(theme.primary_button("New session").with_icon(icon::PLUS))
                            .clicked()
                        {
                            actions.push(MissionAction::NewSession);
                        }
                        if ui
                            .add(
                                theme
                                    .secondary_button("Open workspace…")
                                    .with_icon(icon::FOLDER),
                            )
                            .clicked()
                        {
                            actions.push(MissionAction::OpenWorkspace);
                        }
                    });
                },
            );
        });
    ui.painter().hline(
        header_x,
        header_resp.response.rect.bottom() - 0.5,
        Stroke::new(1.0, theme.hairline),
    );

    show_sessions_overview(ui, app, theme, "", true, review, None, &mut actions);
    show_mission_approval_review(ui.ctx(), app, theme, review, &mut actions);
    actions
}

struct OverviewRow<'a> {
    item: &'a SessionListItem,
    depth: u32,
    child_count: usize,
    expanded: bool,
}

struct OverviewSection<'a> {
    label: &'static str,
    color: Color32,
    rows: Vec<OverviewRow<'a>>,
    hidden_settled_by_root: std::collections::BTreeMap<SessionId, usize>,
}

/// Renders the Option B progressive-disclosure sessions overview inside the slide-out sidebar:
/// - Flat hairline tree-table on the left (`Session`, optional `Activity`, `Context`, `Updated`).
/// - Live right-hand Triage Inspector when `expanded && avail_w >= SIDEBAR_MASTER_DETAIL_WIDTH`.
#[expect(
    clippy::too_many_arguments,
    reason = "overview coordinates app state, theme, filter, expansion, approval review, typed nav state, and emitted actions"
)]
pub fn show_sessions_overview(
    ui: &mut Ui,
    app: &AppViewModel,
    theme: &HarutalTheme,
    filter_q: &str,
    expanded: bool,
    review: &mut MissionApprovalReviewState,
    nav: Option<&mut SidebarNavState>,
    actions: &mut Vec<MissionAction>,
) {
    let now = jiff::Timestamp::now();
    if app.sessions.is_empty() {
        egui::Frame::new()
            .inner_margin(Margin::symmetric(12, 12))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("No sessions in this workspace yet.")
                        .small()
                        .color(theme.fg_muted),
                );
            });
        return;
    }

    let total_avail_w = ui.available_width().max(240.0);
    let show_inspector = expanded && total_avail_w >= SIDEBAR_MASTER_DETAIL_WIDTH;

    let listed_ids: std::collections::BTreeSet<SessionId> =
        app.sessions.iter().map(|item| item.session_id).collect();
    let fold_id = Id::unique("harutal_subagent_tree_fold");
    let mut fold_map = match nav.as_ref() {
        Some(nav) => nav.subagent_folds.clone(),
        None => ui
            .ctx()
            .data(|data| data.get_temp::<SubagentFoldMap>(fold_id))
            .unwrap_or_default(),
    };
    let mut fold_changed = false;

    let matches_item = |item: &SessionListItem| -> bool {
        if filter_q.is_empty() {
            return true;
        }
        let hay_title = item.title.as_deref().unwrap_or("");
        let hay_prev = item.preview.as_deref().unwrap_or("");
        let hay_name = item
            .lineage
            .as_ref()
            .map_or("", |lineage| lineage.name.as_ref());
        hay_title.to_ascii_lowercase().contains(filter_q)
            || hay_prev.to_ascii_lowercase().contains(filter_q)
            || hay_name.to_ascii_lowercase().contains(filter_q)
    };

    let error_session = app.session_load_error.as_ref().and_then(|e| e.session_id);
    let mut attention: Vec<&SessionListItem> = Vec::new();
    let mut active: Vec<&SessionListItem> = Vec::new();
    let mut recent: Vec<&SessionListItem> = Vec::new();

    for item in &app.sessions {
        if item
            .lineage
            .as_ref()
            .is_some_and(|lineage| listed_ids.contains(&lineage.root_session_id))
        {
            continue;
        }
        let children = app.child_sessions(item.session_id);
        let matches = matches_item(item) || children.iter().any(|child| matches_item(child));
        if !matches {
            continue;
        }
        let is_selected = app.active_session_id == Some(item.session_id);
        let root_approval = app
            .session(item.session_id)
            .and_then(|s| s.pending_approval())
            .is_some()
            || (is_selected && app.top_bar.status == SessionUiStatus::AwaitingApproval);
        let child_approval = children.iter().any(|child| {
            app.session(child.session_id)
                .and_then(|s| s.pending_approval())
                .is_some()
        });
        let child_running = children.iter().any(|child| child.running);
        let is_active = item.running
            || child_running
            || app
                .session(item.session_id)
                .is_some_and(|s| s.status != SessionUiStatus::Idle);
        if error_session == Some(item.session_id) || root_approval || child_approval {
            attention.push(item);
        } else if is_active {
            active.push(item);
        } else {
            recent.push(item);
        }
    }

    let raw_sections: [(&'static str, Color32, Vec<&SessionListItem>); 3] = [
        ("Needs attention", theme.warn, attention),
        ("Active", theme.accent, active),
        ("Recent", theme.fg_muted, recent),
    ];

    let mut sections: Vec<OverviewSection<'_>> = Vec::new();
    let mut visible_ids: Vec<SessionId> = Vec::new();
    for (label, color, roots) in raw_sections {
        if roots.is_empty() {
            continue;
        }
        let mut rows = Vec::new();
        let mut hidden_settled_by_root = std::collections::BTreeMap::new();
        for root in roots {
            let children = app.child_sessions(root.session_id);
            let total_children = children.len();
            let auto_expanded =
                !filter_q.is_empty() || total_children <= AUTO_EXPAND_SUBAGENT_LIMIT;
            let is_expanded = fold_map
                .get(&root.session_id)
                .copied()
                .unwrap_or(auto_expanded);
            visible_ids.push(root.session_id);
            rows.push(OverviewRow {
                item: root,
                depth: 0,
                child_count: total_children,
                expanded: is_expanded,
            });
            if total_children > 0 {
                let mut hidden_settled = 0usize;
                for child in &children {
                    if !filter_q.is_empty() && !matches_item(child) {
                        continue;
                    }
                    let child_urgent = child.running
                        || app
                            .session(child.session_id)
                            .and_then(|s| s.pending_approval())
                            .is_some();
                    if !is_expanded && !child_urgent {
                        hidden_settled += 1;
                        continue;
                    }
                    let depth = child
                        .lineage
                        .as_ref()
                        .map_or(1, |lineage| lineage.depth.get())
                        .min(3);
                    visible_ids.push(child.session_id);
                    rows.push(OverviewRow {
                        item: child,
                        depth,
                        child_count: 0,
                        expanded: false,
                    });
                }
                if hidden_settled > 0 {
                    hidden_settled_by_root.insert(root.session_id, hidden_settled);
                }
            }
        }
        sections.push(OverviewSection {
            label,
            color,
            rows,
            hidden_settled_by_root,
        });
    }

    // Persistent selection for Option B Master-Detail Triage Inspector.
    let sel_id = Id::unique("harutal_overview_selected_session");
    let stored_sel = match nav.as_ref() {
        Some(nav) => nav.overview_selected,
        None => ui.ctx().data(|data| data.get_temp::<SessionId>(sel_id)),
    };
    let mut selected_id = stored_sel
        .filter(|id| visible_ids.contains(id))
        .or_else(|| app.active_session_id.filter(|id| visible_ids.contains(id)))
        .or_else(|| visible_ids.first().copied());

    // Keyboard navigation (↑ / ↓ / Enter) inside Option B Master-Detail when no modal or input owns focus.
    if show_inspector
        && !review.is_open()
        && !ui.ctx().egui_wants_keyboard_input()
        && !visible_ids.is_empty()
    {
        let move_down = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown));
        let move_up = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp));
        let activate = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        if (move_down || move_up)
            && let Some(cur) = selected_id
            && let Some(idx) = visible_ids.iter().position(|id| *id == cur)
        {
            let next_idx = if move_down {
                (idx + 1).min(visible_ids.len() - 1)
            } else {
                idx.saturating_sub(1)
            };
            selected_id = visible_ids.get(next_idx).copied();
        }
        if activate && let Some(cur) = selected_id {
            actions.push(MissionAction::OpenSession(cur));
        }
    }

    let mut next_selected = selected_id;

    let body_rect = ui.available_rect_before_wrap();
    ui.allocate_rect(body_rect, Sense::hover());

    let (table_rect, inspector_rect) = if show_inspector {
        let inspector_w = (body_rect.width() * 0.34)
            .clamp(320.0, 460.0)
            .min((body_rect.width() - 280.0).max(240.0));
        let split_x = (body_rect.max.x - inspector_w).round();
        (
            egui::Rect::from_min_max(body_rect.min, egui::pos2(split_x, body_rect.max.y)),
            Some(egui::Rect::from_min_max(
                egui::pos2(split_x, body_rect.min.y),
                body_rect.max,
            )),
        )
    } else {
        (body_rect, None)
    };

    // Left (or full-width) flat hairline tree-table strictly bounded and clipped to `table_rect`.
    let mut table_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("harutal_overview_table_pane")
            .max_rect(table_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    table_ui.set_clip_rect(table_rect.intersect(ui.clip_rect()));

    let list_w = table_rect.width().max(240.0);
    let show_activity_col = list_w >= SIDEBAR_ACTIVITY_WIDTH;
    let activity_col_w = if show_activity_col {
        if list_w >= 840.0 { 292.0 } else { 236.0 }
    } else {
        0.0
    };
    let ctx_col_w = 104.0;
    let age_col_w = 56.0;
    let col_gap = 10.0;
    let pad_x = 12.0;
    let scrollbar_reserve = 8.0;
    let inner_w = (list_w - pad_x * 2.0 - scrollbar_reserve).max(200.0);
    let fixed_right = activity_col_w
        + ctx_col_w
        + age_col_w
        + col_gap * if show_activity_col { 3.0 } else { 2.0 };
    let session_col_w = (inner_w - fixed_right).max(110.0);

    // Sticky column header strip.
    let header_x = table_rect.x_range();
    let header_resp = egui::Frame::new()
        .fill(theme.win_alt)
        .inner_margin(Margin {
            left: 12,
            right: 20,
            top: 5,
            bottom: 5,
        })
        .show(&mut table_ui, |ui| {
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = col_gap;
                fixed_table_cell(
                    ui,
                    session_col_w,
                    18.0,
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(RichText::new("Session").size(11.0).color(theme.fg_muted));
                    },
                );
                if show_activity_col {
                    fixed_table_cell(
                        ui,
                        activity_col_w,
                        18.0,
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.label(RichText::new("Activity").size(11.0).color(theme.fg_muted));
                        },
                    );
                }
                fixed_table_cell(
                    ui,
                    ctx_col_w,
                    18.0,
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(RichText::new("Context").size(11.0).color(theme.fg_muted));
                    },
                );
                fixed_table_cell(
                    ui,
                    age_col_w,
                    18.0,
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        ui.label(RichText::new("Updated").size(11.0).color(theme.fg_muted));
                    },
                );
            });
        });
    table_ui.painter().hline(
        header_x,
        header_resp.response.rect.bottom() - 0.5,
        Stroke::new(1.0, theme.hairline),
    );

    ScrollArea::vertical()
        .id_salt(("harutal_overview_list_scroll", expanded, show_inspector))
        .max_width(list_w)
        .auto_shrink([false, false])
        .show(&mut table_ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (sec_idx, section) in sections.iter().enumerate() {
                if sec_idx > 0 {
                    ui.add_space(6.0);
                }
                let sec_x = table_rect.x_range();
                let sec_resp = egui::Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(Margin {
                        left: 12,
                        right: 20,
                        top: 7,
                        bottom: 4,
                    })
                    .show(ui, |ui| {
                        ui.set_min_width(inner_w);
                        ui.set_max_width(inner_w);
                        ui.label(
                            RichText::new(section.label)
                                .size(11.0)
                                .strong()
                                .color(section.color),
                        );
                    });
                ui.painter().hline(
                    sec_x,
                    sec_resp.response.rect.bottom() - 0.5,
                    Stroke::new(1.0, theme.hairline),
                );

                for row in &section.rows {
                    let is_highlighted = if show_inspector {
                        selected_id == Some(row.item.session_id)
                    } else {
                        app.active_session_id == Some(row.item.session_id)
                    };
                    let outcome = render_tree_table_row(
                        ui,
                        app,
                        row,
                        is_highlighted,
                        show_inspector,
                        inner_w,
                        session_col_w,
                        show_activity_col,
                        activity_col_w,
                        ctx_col_w,
                        age_col_w,
                        col_gap,
                        theme,
                        now,
                        review,
                        actions,
                    );
                    if outcome.toggled_fold {
                        fold_map.insert(row.item.session_id, !row.expanded);
                        fold_changed = true;
                    }
                    if outcome.selected {
                        next_selected = Some(row.item.session_id);
                    }
                    if let Some(&hidden) = section.hidden_settled_by_root.get(&row.item.session_id)
                    {
                        let fold_x = table_rect.x_range();
                        let fold_resp = egui::Frame::new()
                            .inner_margin(Margin {
                                left: 34,
                                right: 20,
                                top: 3,
                                bottom: 3,
                            })
                            .show(ui, |ui| {
                                ui.set_min_width((inner_w - 22.0).max(120.0));
                                ui.set_max_width((inner_w - 22.0).max(120.0));
                                if ui
                                    .add(
                                        theme
                                            .quiet_button(
                                                format!("+{hidden} settled subagents"),
                                                false,
                                            )
                                            .min_size(egui::vec2(0.0, 20.0)),
                                    )
                                    .clicked()
                                {
                                    fold_map.insert(row.item.session_id, true);
                                    fold_changed = true;
                                }
                            });
                        ui.painter().hline(
                            fold_x,
                            fold_resp.response.rect.bottom() - 0.5,
                            Stroke::new(1.0, theme.hairline),
                        );
                    }
                }
            }
            ui.add_space(12.0);
        });

    // Right-hand Option B Live Triage Inspector strictly bounded and clipped to `inspector_rect`.
    if let Some(insp_rect) = inspector_rect {
        let mut insp_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("harutal_triage_inspector")
                .max_rect(insp_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        insp_ui.set_clip_rect(insp_rect.intersect(ui.clip_rect()));
        insp_ui
            .painter()
            .rect_filled(insp_rect, CornerRadius::ZERO, theme.win_bg);
        insp_ui.painter().vline(
            insp_rect.left() + 0.5,
            insp_rect.y_range(),
            Stroke::new(1.0, theme.hairline),
        );

        let content_left = insp_rect.left() + 1.0;
        if let Some(inspected_id) = selected_id
            && let Some(inspected_item) = app.sessions.iter().find(|s| s.session_id == inspected_id)
        {
            let elapsed = format_updated_at(inspected_item.updated_at, now);
            let footer_h = (theme.body_px() + 30.0).max(46.0).min(insp_rect.height());
            let footer_top = (insp_rect.max.y - footer_h).max(insp_rect.min.y);
            let scroll_rect = egui::Rect::from_min_max(
                egui::pos2(content_left, insp_rect.min.y),
                egui::pos2(insp_rect.max.x, footer_top),
            );
            let footer_rect =
                egui::Rect::from_min_max(egui::pos2(content_left, footer_top), insp_rect.max);

            let mut scroll_ui = insp_ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("harutal_triage_inspector_body")
                    .max_rect(scroll_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            scroll_ui.set_clip_rect(scroll_rect.intersect(insp_ui.clip_rect()));
            ScrollArea::vertical()
                .id_salt("harutal_triage_inspector_scroll")
                .max_width(scroll_rect.width())
                .auto_shrink([false, false])
                .show(&mut scroll_ui, |ui| {
                    render_triage_inspector(
                        ui,
                        scroll_rect.width(),
                        app,
                        inspected_item,
                        theme,
                        review,
                        &mut next_selected,
                        actions,
                    );
                });

            let mut footer_ui = insp_ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("harutal_triage_inspector_footer")
                    .max_rect(footer_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            footer_ui.set_clip_rect(footer_rect.intersect(insp_ui.clip_rect()));
            footer_ui
                .painter()
                .rect_filled(footer_rect, CornerRadius::ZERO, theme.win_alt);
            footer_ui.painter().hline(
                footer_rect.x_range(),
                footer_rect.top() + 0.5,
                Stroke::new(1.0, theme.hairline),
            );
            egui::Frame::new()
                .inner_margin(Margin::symmetric(14, 8))
                .show(&mut footer_ui, |ui| {
                    let f_inner_w = (footer_rect.width() - 28.0).max(80.0);
                    ui.set_min_width(f_inner_w);
                    ui.set_max_width(f_inner_w);
                    egui::Sides::new().spacing(10.0).shrink_left().show(
                        ui,
                        |ui| {
                            ui.label(
                                RichText::new(format!("Updated {elapsed}"))
                                    .monospace()
                                    .small()
                                    .color(theme.fg_muted),
                            );
                        },
                        |ui| {
                            if ui
                                .add(
                                    theme
                                        .primary_button("Open session")
                                        .with_icon(icon::ARROW_RIGHT)
                                        .min_size(egui::vec2(118.0, 28.0)),
                                )
                                .clicked()
                            {
                                actions.push(MissionAction::OpenSession(inspected_id));
                            }
                        },
                    );
                });
        } else {
            let empty_rect =
                egui::Rect::from_min_max(egui::pos2(content_left, insp_rect.min.y), insp_rect.max);
            let mut empty_ui = insp_ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(empty_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            egui::Frame::new()
                .inner_margin(Margin::symmetric(16, 16))
                .show(&mut empty_ui, |ui| {
                    ui.label(
                        RichText::new("Select a session to inspect.")
                            .small()
                            .color(theme.fg_muted),
                    );
                });
        }
    }

    if let Some(nav) = nav {
        if let Some(sel) = next_selected {
            nav.overview_selected = Some(sel);
        }
        if fold_changed {
            nav.subagent_folds = fold_map;
        }
    } else {
        if let Some(sel) = next_selected {
            ui.ctx().data_mut(|data| data.insert_temp(sel_id, sel));
        }
        if fold_changed {
            ui.ctx()
                .data_mut(|data| data.insert_temp(fold_id, fold_map));
        }
    }
}

struct RowInteractionOutcome {
    toggled_fold: bool,
    selected: bool,
}

#[expect(
    clippy::too_many_arguments,
    reason = "flat hairline tree-table row renders fixed columns, vertical tree guides, fold controls, and bound approval triage"
)]
fn render_tree_table_row(
    ui: &mut Ui,
    app: &AppViewModel,
    row: &OverviewRow<'_>,
    is_highlighted: bool,
    master_detail: bool,
    inner_w: f32,
    session_col_w: f32,
    show_activity_col: bool,
    activity_col_w: f32,
    ctx_col_w: f32,
    age_col_w: f32,
    col_gap: f32,
    theme: &HarutalTheme,
    now: jiff::Timestamp,
    review: &mut MissionApprovalReviewState,
    actions: &mut Vec<MissionAction>,
) -> RowInteractionOutcome {
    let item = row.item;
    let depth = row.depth;
    let loaded = app.session(item.session_id);
    let pending_approval = loaded.and_then(|s| s.pending_approval());
    let needs_attn = pending_approval.is_some();
    let is_active_ui = loaded.is_some_and(|s| s.status != SessionUiStatus::Idle) || item.running;
    let sub_meta = subagent_timeline_meta(app, item);

    let dot_color = if needs_attn {
        theme.warn
    } else if is_active_ui {
        theme.accent
    } else if matches!(
        sub_meta.as_ref().and_then(|m| m.status),
        Some(SubagentStatus::Completed)
    ) {
        theme.pos
    } else {
        mix_color(theme.fg_muted, theme.win_bg, 0.35)
    };

    let base_fill = if needs_attn {
        theme.warn_soft
    } else if is_highlighted {
        mix_color(theme.accent, theme.win_alt, 0.86)
    } else {
        Color32::TRANSPARENT
    };

    let row_title = session_row_title(item);
    let branch_badge = item
        .lineage
        .as_ref()
        .and_then(|lineage| lineage.workspace.branch())
        .map(|branch| match branch.as_ref().rsplit('/').next() {
            Some(tail) if tail == row_title => "worktree".to_owned(),
            Some(tail) => tail.to_owned(),
            None => "worktree".to_owned(),
        });
    let elapsed = format_updated_at(item.updated_at, now);

    let row_id = ui
        .scope_id()
        .with(("harutal_tree_table_row", item.session_id));
    let mut control_used = false;
    let mut toggled_fold = false;

    let button_pad = egui::vec2(8.0, 3.0);
    let btn_h = (theme.body_px() + button_pad.y * 2.0 + 4.0).max(24.0);
    let row_line_h = if needs_attn {
        (btn_h + 2.0).max(26.0)
    } else {
        (theme.body_px() + 10.0).max(24.0)
    };

    let mut prepared = egui::Frame::new()
        .fill(base_fill)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin {
            left: 12,
            right: 20,
            top: if depth == 0 { 6 } else { 5 },
            bottom: if depth == 0 { 6 } else { 5 },
        })
        .begin(ui);
    {
        let content_ui = &mut prepared.content_ui;
        content_ui.set_min_width(inner_w);
        content_ui.set_max_width(inner_w);
        content_ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.spacing_mut().button_padding = button_pad;
            ui.spacing_mut().interact_size.y = btn_h;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = col_gap;

                // Column 1 (flex): indent + fold caret + status square + title + worktree/sub tags.
                fixed_table_cell(
                    ui,
                    session_col_w,
                    row_line_h,
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if depth > 0 {
                            ui.add_space(16.0 * depth as f32);
                        }
                        if depth == 0 && row.child_count > 0 {
                            let caret = if row.expanded {
                                icon::CARET_DOWN
                            } else {
                                icon::CARET_RIGHT
                            };
                            let fold_btn = ui
                                .add(
                                    theme
                                        .quiet_button(caret, false)
                                        .icon_only(caret)
                                        .with_accessible_label(if row.expanded {
                                            "Collapse subagents"
                                        } else {
                                            "Expand subagents"
                                        })
                                        .min_size(egui::vec2(16.0, 16.0)),
                                )
                                .on_hover_text(if row.expanded {
                                    "Collapse subagents"
                                } else {
                                    "Expand subagents"
                                });
                            if fold_btn.clicked() {
                                toggled_fold = true;
                                control_used = true;
                            }
                        }
                        let (dot_rect, _) =
                            ui.allocate_exact_size(egui::vec2(6.0, 6.0), Sense::hover());
                        ui.painter()
                            .rect_filled(dot_rect, CornerRadius::same(1), dot_color);
                        let title_text = if depth == 0 {
                            RichText::new(&row_title).strong().color(theme.fg)
                        } else {
                            RichText::new(&row_title).small().strong().color(theme.fg)
                        };
                        ui.add(egui::Label::new(title_text).truncate());
                        if let Some(badge) = &branch_badge {
                            theme.paint_pill(
                                ui,
                                badge,
                                theme.fg_sec,
                                theme.btn_bg,
                                theme.hairline,
                            );
                        }
                        if depth == 0 && row.child_count > 0 {
                            ui.label(
                                RichText::new(format!("{} sub", row.child_count))
                                    .monospace()
                                    .size(10.5)
                                    .color(theme.fg_muted),
                            );
                        }
                    },
                );

                // Column 2 (when >= 620 px): inline approval triage or non-duplicate activity summary.
                if show_activity_col {
                    fixed_table_cell(
                        ui,
                        activity_col_w,
                        row_line_h,
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if let Some(approval) = pending_approval {
                                if let Some(data) = ApprovalCardData::from_pending(approval) {
                                    if ui
                                        .add(
                                            theme
                                                .primary_button("Review request…")
                                                .min_size(egui::vec2(0.0, btn_h)),
                                        )
                                        .clicked()
                                    {
                                        review.open(
                                            MissionApprovalTarget {
                                                session_id: item.session_id,
                                                approval_id: data.approval_id,
                                            },
                                            ui.ctx(),
                                        );
                                        control_used = true;
                                    }
                                    if activity_col_w >= 270.0
                                        && ui
                                            .add(
                                                theme
                                                    .danger_outline_button("Deny")
                                                    .with_icon(icon::X)
                                                    .min_size(egui::vec2(0.0, btn_h)),
                                            )
                                            .clicked()
                                    {
                                        actions.push(MissionAction::DecideApproval {
                                            session_id: item.session_id,
                                            approval_id: data.approval_id,
                                            decision: ApprovalDecision::Deny,
                                        });
                                        control_used = true;
                                    }
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(approval.tool.as_ref())
                                                .monospace()
                                                .small()
                                                .color(theme.warn),
                                        )
                                        .truncate(),
                                    );
                                } else {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(
                                                "Waiting for host approval details before a decision is possible.",
                                            )
                                            .small()
                                            .color(theme.warn),
                                        )
                                        .truncate(),
                                    );
                                }
                            } else {
                                let (badge_label, badge_fg, badge_bg) = status_badge_spec(
                                    is_active_ui,
                                    false,
                                    sub_meta.as_ref(),
                                    theme,
                                );
                                if badge_label != "Idle" {
                                    theme.paint_pill(
                                        ui,
                                        badge_label,
                                        badge_fg,
                                        badge_bg,
                                        Color32::TRANSPARENT,
                                    );
                                }
                                if let Some(diff) = sub_meta
                                    .as_ref()
                                    .and_then(|m| m.diff_summary)
                                    .filter(|d| d.files_changed > 0)
                                {
                                    ui.label(
                                        RichText::new(format!("+{}", diff.insertions))
                                            .monospace()
                                            .small()
                                            .color(theme.pos),
                                    );
                                    ui.label(
                                        RichText::new(format!("-{}", diff.deletions))
                                            .monospace()
                                            .small()
                                            .color(theme.danger),
                                    );
                                }
                                if let Some(activity) = derive_non_duplicate_activity(
                                    app,
                                    item,
                                    &row_title,
                                    sub_meta.as_ref(),
                                ) {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(activity)
                                                .small()
                                                .color(theme.fg_sec),
                                        )
                                        .truncate(),
                                    );
                                } else if badge_label == "Idle" {
                                    ui.label(
                                        RichText::new("Idle").small().color(theme.fg_muted),
                                    );
                                }
                            }
                        },
                    );
                }

                // Column 3: exact context bar + % when known, quiet `—` when unknown, or medium `Review…` CTA.
                fixed_table_cell(
                    ui,
                    ctx_col_w,
                    row_line_h,
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if !show_activity_col
                            && let Some(approval) = pending_approval
                            && let Some(data) = ApprovalCardData::from_pending(approval)
                        {
                            if ui
                                .add(
                                    theme
                                        .primary_button("Review…")
                                        .with_accessible_label("Review request…")
                                        .min_size(egui::vec2(0.0, btn_h)),
                                )
                                .on_hover_text("Review pending approval request")
                                .clicked()
                            {
                                review.open(
                                    MissionApprovalTarget {
                                        session_id: item.session_id,
                                        approval_id: data.approval_id,
                                    },
                                    ui.ctx(),
                                );
                                control_used = true;
                            }
                        } else if let Some(session) = loaded
                            && let Some(used) = session.projection.context.last_input_tokens
                        {
                            let window = session_context_window(app, session, item).get();
                            let bar_w = (ctx_col_w - 38.0).max(36.0);
                            let (strip_rect, _) =
                                ui.allocate_exact_size(egui::vec2(bar_w, 5.0), Sense::hover());
                            ui.painter().rect_filled(
                                strip_rect,
                                CornerRadius::same(2),
                                theme.code_bg,
                            );
                            let frac = (used as f32 / window as f32).clamp(0.03, 1.0);
                            let cached_frac = session
                                .projection
                                .context
                                .last_cached_input_tokens
                                .map_or(0.0, |c| (c as f32 / used.max(1) as f32).clamp(0.0, 1.0));
                            let total_w = strip_rect.width() * frac;
                            let cached_w = total_w * cached_frac;
                            let cached_col = mix_color(theme.accent, theme.win_bg, 0.30);
                            let uncached_col = mix_color(theme.warn, theme.win_bg, 0.44);
                            if cached_w > 0.5 {
                                ui.painter().rect_filled(
                                    egui::Rect::from_min_size(
                                        strip_rect.left_top(),
                                        egui::vec2(cached_w, strip_rect.height()),
                                    ),
                                    CornerRadius::same(2),
                                    cached_col,
                                );
                            }
                            if total_w - cached_w > 0.5 {
                                ui.painter().rect_filled(
                                    egui::Rect::from_min_size(
                                        egui::pos2(strip_rect.left() + cached_w, strip_rect.top()),
                                        egui::vec2(total_w - cached_w, strip_rect.height()),
                                    ),
                                    CornerRadius::same(2),
                                    uncached_col,
                                );
                            }
                            let pct = (used as f64 / window as f64 * 100.0).min(100.0);
                            ui.label(
                                RichText::new(format!("{pct:.0}%"))
                                    .monospace()
                                    .size(10.5)
                                    .color(theme.fg_muted),
                            );
                        } else {
                            ui.label(
                                RichText::new("—")
                                    .monospace()
                                    .small()
                                    .color(theme.fg_muted),
                            );
                        }
                    },
                );

                // Column 4 (fixed right): tabular relative timestamp.
                fixed_table_cell(
                    ui,
                    age_col_w,
                    row_line_h,
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new(&elapsed)
                                .monospace()
                                .small()
                                .color(theme.fg_muted),
                        );
                    },
                );
            });

            // Unclipped approval sub-line: `Reason:` truncates cleanly on the left; `Secrets redacted` stays pinned right.
            if let Some(approval) = pending_approval {
                let reason = approval
                    .reason
                    .as_deref()
                    .map(|raw| sanitize_untrusted_text(raw, 120))
                    .filter(|s| !s.is_empty());
                let sub_indent = 12.0 + 16.0 * depth as f32;
                egui::Sides::new().spacing(8.0).shrink_left().show(
                    ui,
                    |ui| {
                        ui.add_space(sub_indent);
                        if let Some(reason_text) = reason {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("Reason: {reason_text}"))
                                        .small()
                                        .color(theme.fg_sec),
                                )
                                .truncate(),
                            );
                        }
                    },
                    |ui| {
                        ui.label(
                            RichText::new("Secrets redacted")
                                .small()
                                .color(theme.fg_muted),
                        );
                    },
                );
            }
        });
    }

    let row_rect = prepared.allocate_space(ui).rect;
    let click_resp = ui
        .interact(row_rect, row_id, Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if click_resp.hovered() && !needs_attn && !is_highlighted {
        prepared.frame.fill = theme.hover_surface;
    }
    prepared.paint(ui);

    // Subtle flush hairlines + 2 px left accent rail (no heavy box borders).
    let painter = ui.painter();
    if needs_attn {
        painter.hline(
            row_rect.x_range(),
            row_rect.top() + 0.5,
            Stroke::new(1.0, theme.warn_border),
        );
        painter.hline(
            row_rect.x_range(),
            row_rect.bottom() - 0.5,
            Stroke::new(1.0, theme.warn_border),
        );
        painter.rect_filled(
            egui::Rect::from_min_size(row_rect.left_top(), egui::vec2(2.0, row_rect.height())),
            CornerRadius::ZERO,
            theme.warn,
        );
    } else {
        painter.hline(
            row_rect.x_range(),
            row_rect.bottom() - 0.5,
            Stroke::new(1.0, theme.hairline),
        );
        if is_highlighted {
            painter.rect_filled(
                egui::Rect::from_min_size(row_rect.left_top(), egui::vec2(2.0, row_rect.height())),
                CornerRadius::ZERO,
                theme.accent,
            );
        }
    }

    // Multi-level tree hairline guides inside the Session column indent gutter.
    if depth > 0 {
        for level in 0..depth {
            let guide_x = row_rect.left() + 18.0 + 16.0 * level as f32;
            painter.vline(
                guide_x,
                row_rect.y_range(),
                Stroke::new(1.0, theme.hairline),
            );
        }
    }

    let mut selected = false;
    if !control_used {
        if master_detail {
            if click_resp.double_clicked() {
                actions.push(MissionAction::OpenSession(item.session_id));
            } else if click_resp.clicked() {
                selected = true;
            }
        } else if click_resp.clicked() {
            actions.push(MissionAction::OpenSession(item.session_id));
        }
    }
    RowInteractionOutcome {
        toggled_fold,
        selected,
    }
}

/// Renders the read-only Swarm Board feed for the selected session's root log.
fn render_swarm_board_section(
    ui: &mut Ui,
    inner_w: f32,
    app: &AppViewModel,
    item: &SessionListItem,
    theme: &HarutalTheme,
) {
    let root_id = item
        .lineage
        .as_ref()
        .map_or(item.session_id, |lineage| lineage.root_session_id);
    let mut posts: Vec<(String, String, String)> = app
        .session(root_id)
        .map(|session| {
            session
                .timeline()
                .iter()
                .filter_map(|entry| match entry {
                    UiTimelineItem::SwarmPost {
                        author,
                        body,
                        mentions,
                        ..
                    } => {
                        let author = match author {
                            SwarmAuthor::Lead => "lead".to_owned(),
                            SwarmAuthor::Agent { name } => name.to_string(),
                        };
                        let mentions = mentions
                            .iter()
                            .map(|mention| match mention {
                                SwarmMention::Lead => "@lead".to_owned(),
                                SwarmMention::All => "@all".to_owned(),
                                SwarmMention::Agent { name } => format!("@{name}"),
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        Some((author, sanitize_untrusted_text(body, 180), mentions))
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let total = posts.len();
    if posts.len() > 3 {
        posts.drain(0..posts.len() - 3);
    }
    let board_w = (inner_w - 22.0).max(120.0);
    egui::Frame::new()
        .fill(theme.win_alt)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(board_w);
            ui.set_max_width(board_w);
            ui.spacing_mut().item_spacing.y = 6.0;
            egui::Sides::new().spacing(8.0).shrink_left().show(
                ui,
                |ui| {
                    ui.label(
                        RichText::new("Swarm Board")
                            .size(12.0)
                            .strong()
                            .color(theme.fg),
                    );
                },
                |ui| {
                    theme.paint_pill(
                        ui,
                        &format!("{total} posts"),
                        theme.fg_muted,
                        theme.btn_bg,
                        Color32::TRANSPARENT,
                    );
                },
            );
            if posts.is_empty() {
                ui.label(
                    RichText::new("No swarm board posts yet.")
                        .small()
                        .color(theme.fg_muted),
                );
                return;
            }
            for (author, body, mentions) in posts {
                ui.vertical(|ui| {
                    ui.set_min_width(board_w);
                    ui.set_max_width(board_w);
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(
                            RichText::new(format!("@{author}"))
                                .monospace()
                                .size(11.0)
                                .strong()
                                .color(theme.accent),
                        );
                        if !mentions.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(mentions)
                                        .monospace()
                                        .size(10.5)
                                        .color(theme.fg_muted),
                                )
                                .truncate(),
                            );
                        }
                    });
                    ui.add(
                        egui::Label::new(RichText::new(body).size(11.5).color(theme.fg_sec)).wrap(),
                    );
                });
            }
        });
}

/// Renders the Option B right-hand Live Triage Inspector for the currently selected row.
#[expect(
    clippy::too_many_arguments,
    reason = "inspector renders lineage, metadata, approvals, activity, changes, and direct children inside a strictly width-bounded pane"
)]
fn render_triage_inspector(
    ui: &mut Ui,
    pane_width: f32,
    app: &AppViewModel,
    item: &SessionListItem,
    theme: &HarutalTheme,
    review: &mut MissionApprovalReviewState,
    next_selected: &mut Option<SessionId>,
    actions: &mut Vec<MissionAction>,
) {
    let loaded = app.session(item.session_id);
    let pending_approval = loaded.and_then(|s| s.pending_approval());
    let is_active_ui = loaded.is_some_and(|s| s.status != SessionUiStatus::Idle) || item.running;
    let sub_meta = subagent_timeline_meta(app, item);
    let title = session_row_title(item);
    let crumb = session_lineage_crumb(app, item);
    let inner_w = (pane_width - 32.0).max(160.0);

    egui::Frame::new()
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            ui.spacing_mut().item_spacing.y = 12.0;

            // 1. Lineage breadcrumb + semantic status badge, followed by wrapped bold title.
            ui.vertical(|ui| {
                ui.set_min_width(inner_w);
                ui.set_max_width(inner_w);
                ui.spacing_mut().item_spacing.y = 4.0;
                let (badge_label, badge_fg, badge_bg) = status_badge_spec(
                    is_active_ui,
                    pending_approval.is_some(),
                    sub_meta.as_ref(),
                    theme,
                );
                egui::Sides::new().spacing(8.0).shrink_left().show(
                    ui,
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&crumb)
                                    .monospace()
                                    .size(11.0)
                                    .color(theme.fg_muted),
                            )
                            .truncate(),
                        );
                    },
                    |ui| {
                        theme.paint_pill(
                            ui,
                            badge_label,
                            badge_fg,
                            badge_bg,
                            if pending_approval.is_some() {
                                theme.warn_border
                            } else {
                                Color32::TRANSPARENT
                            },
                        );
                    },
                );
                paint_inspector_heading(ui, &title, inner_w, theme.fg);
            });

            // 2. Metadata strip: Model | Context usage | Workspace (plus Permissions when recorded).
            let session_route = loaded.and_then(|s| s.projection.route.as_ref());
            let raw_model = session_route
                .map(|r| r.model.as_ref())
                .or_else(|| sub_meta.as_ref().map(|m| m.model))
                .or_else(|| app.top_bar.model.as_ref().map(AsRef::as_ref));
            let model_text = raw_model.map_or_else(
                || "—".to_owned(),
                |raw| {
                    raw.rsplit('/')
                        .next()
                        .filter(|tail| !tail.is_empty())
                        .unwrap_or(raw)
                        .to_owned()
                },
            );
            let model_hover = raw_model.filter(|raw| *raw != model_text.as_str());
            let window = loaded.map_or_else(
                || app.top_bar.context_window.get(),
                |s| session_context_window(app, s, item).get(),
            );
            let ctx_text = loaded
                .and_then(|s| s.projection.context.last_input_tokens)
                .map_or_else(
                    || "—".to_owned(),
                    |used| {
                        let pct = (used as f64 / window as f64 * 100.0).min(100.0);
                        format!(
                            "{} / {} ({pct:.0}%)",
                            format_compact_tokens(used),
                            format_compact_tokens(window)
                        )
                    },
                );
            let ws_text = if let Some(lineage) = &item.lineage {
                lineage
                    .workspace
                    .branch()
                    .map_or_else(|| "Inherited".to_owned(), ToString::to_string)
            } else {
                workspace_display_name(&item.workspace)
            };

            let meta_inner_w = (inner_w - 22.0).max(120.0);
            egui::Frame::new()
                .fill(theme.win_alt)
                .stroke(Stroke::new(1.0, theme.hairline))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(meta_inner_w);
                    ui.set_max_width(meta_inner_w);
                    ui.spacing_mut().item_spacing.y = 6.0;
                    render_meta_kv(ui, meta_inner_w, "Model", &model_text, model_hover, true, theme);
                    render_meta_kv(ui, meta_inner_w, "Context usage", &ctx_text, None, true, theme);
                    let usage = effective_item_usage(app, item);
                    if loaded.is_some() || usage.total_tokens() > 0 {
                        let usage_value =
                            format!("{} tok", format_compact_tokens(usage.total_tokens()));
                        let usage_hover = format!(
                            "input {} / output {} tokens (total {})",
                            usage.input_tokens,
                            usage.output_tokens,
                            usage.total_tokens()
                        );
                        render_meta_kv(
                            ui,
                            meta_inner_w,
                            "Token usage",
                            &usage_value,
                            Some(&usage_hover),
                            true,
                            theme,
                        );
                    }
                    let root_session_id = item
                        .lineage
                        .as_ref()
                        .map_or(item.session_id, |lineage| lineage.root_session_id);
                    let tree_member_count = app
                        .sessions
                        .iter()
                        .filter(|entry| {
                            entry.session_id == root_session_id
                                || entry
                                    .lineage
                                    .as_ref()
                                    .is_some_and(|lineage| lineage.root_session_id == root_session_id)
                        })
                        .count();
                    if tree_member_count > 1 || item.lineage.is_some() {
                        let tree_usage = root_tree_total_usage(app, root_session_id);
                        let tree_value =
                            format!("{} tok", format_compact_tokens(tree_usage.total_tokens()));
                        let tree_hover = format!(
                            "root + all descendants: input {} / output {} tokens (total {})",
                            tree_usage.input_tokens,
                            tree_usage.output_tokens,
                            tree_usage.total_tokens()
                        );
                        render_meta_kv(
                            ui,
                            meta_inner_w,
                            "Tree usage",
                            &tree_value,
                            Some(&tree_hover),
                            true,
                            theme,
                        );
                    }
                    render_meta_kv(ui, meta_inner_w, "Workspace", &ws_text, None, true, theme);
                    if let Some(route) = session_route {
                        render_meta_kv(
                            ui,
                            meta_inner_w,
                            "Permissions",
                            route.permission_mode.as_str(),
                            None,
                            true,
                            theme,
                        );
                    }
                });

            render_swarm_board_section(ui, inner_w, app, item, theme);

            // 3. Pending host approval triage callout (opens bound review modal; never one-click Allow once).
            if let Some(approval) = pending_approval {
                egui::Frame::new()
                    .fill(theme.warn_soft)
                    .stroke(Stroke::new(1.0, theme.warn_border))
                    .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                    .inner_margin(Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        let callout_w = (inner_w - 26.0).max(120.0);
                        ui.set_min_width(callout_w);
                        ui.set_max_width(callout_w);
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                RichText::new("Pending host approval")
                                    .strong()
                                    .color(theme.warn),
                            );
                            ui.label(
                                RichText::new(approval.tool.as_ref())
                                    .monospace()
                                    .small()
                                    .color(theme.fg),
                            );
                        });
                        if let Some(reason) = approval
                            .reason
                            .as_deref()
                            .map(|raw| sanitize_untrusted_text(raw, 180))
                            .filter(|s| !s.is_empty())
                        {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("Reason: {reason}"))
                                        .small()
                                        .color(theme.fg_sec),
                                )
                                .wrap(),
                            );
                        }
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Inspect the complete redacted arguments before allowing this exact call.",
                                )
                                .small()
                                .color(theme.fg_muted),
                            )
                            .wrap(),
                        );
                        if let Some(data) = ApprovalCardData::from_pending(approval) {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                if ui
                                    .add(
                                        theme
                                            .primary_button("Open full review…")
                                            .min_size(egui::vec2(0.0, 26.0)),
                                    )
                                    .clicked()
                                {
                                    review.open(
                                        MissionApprovalTarget {
                                            session_id: item.session_id,
                                            approval_id: data.approval_id,
                                        },
                                        ui.ctx(),
                                    );
                                }
                                if ui
                                    .add(
                                        theme
                                            .danger_outline_button("Deny")
                                            .with_icon(icon::X)
                                            .min_size(egui::vec2(0.0, 26.0)),
                                    )
                                    .clicked()
                                {
                                    actions.push(MissionAction::DecideApproval {
                                        session_id: item.session_id,
                                        approval_id: data.approval_id,
                                        decision: ApprovalDecision::Deny,
                                    });
                                }
                            });
                        }
                    });
            }

            // 4. Latest activity & RLM return metadata.
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.label(
                    RichText::new("Latest activity")
                        .size(11.0)
                        .strong()
                        .color(theme.fg_muted),
                );
                let summary_text =
                    derive_non_duplicate_activity(app, item, &title, sub_meta.as_ref())
                        .unwrap_or_else(|| {
                            if pending_approval.is_some() {
                                "Awaiting host approval decision.".to_owned()
                            } else if is_active_ui {
                                "Working…".to_owned()
                            } else {
                                "Ready for instructions.".to_owned()
                            }
                        });
                ui.add(
                    egui::Label::new(RichText::new(summary_text).small().color(theme.fg_sec))
                        .wrap(),
                );
                if let Some(meta) = &sub_meta {
                    if let Some(duration) = meta.duration {
                        ui.label(
                            RichText::new(format!("Duration: {}", format_compact_duration(duration)))
                                .monospace()
                                .small()
                                .color(theme.fg_muted),
                        );
                    }
                    if let Some(data_ref) = meta.data_ref {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "Returned: {}",
                                    data_ref.prompt_metadata_summary()
                                ))
                                .monospace()
                                .small()
                                .color(theme.fg_muted),
                            )
                            .wrap(),
                        );
                    }
                }
            });

            // 5. Worktree diff / changed files (computed for the single selected row only).
            let worktree_diff = sub_meta
                .as_ref()
                .and_then(|m| m.diff_summary)
                .filter(|d| d.files_changed > 0);
            let session_changes = if worktree_diff.is_none() {
                loaded
                    .map(|s| {
                        crate::inspector::collect_session_file_changes_for_workspace(
                            s,
                            app.workspace.as_deref(),
                        )
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            if worktree_diff.is_some() || !session_changes.is_empty() {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(
                            RichText::new("Changes")
                                .size(11.0)
                                .strong()
                                .color(theme.fg_muted),
                        );
                        if let Some(diff) = worktree_diff {
                            ui.label(
                                RichText::new(format!("+{}", diff.insertions))
                                    .monospace()
                                    .small()
                                    .color(theme.pos),
                            );
                            ui.label(
                                RichText::new(format!("-{}", diff.deletions))
                                    .monospace()
                                    .small()
                                    .color(theme.danger),
                            );
                        } else {
                            let add: u32 = session_changes.iter().map(|c| c.added).sum();
                            let del: u32 = session_changes.iter().map(|c| c.removed).sum();
                            ui.label(
                                RichText::new(format!("+{add}"))
                                    .monospace()
                                    .small()
                                    .color(theme.pos),
                            );
                            ui.label(
                                RichText::new(format!("-{del}"))
                                    .monospace()
                                    .small()
                                    .color(theme.danger),
                            );
                        }
                    });
                    if let Some(diff) = worktree_diff {
                        for path in diff.paths.iter().take(8) {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(path.display().to_string())
                                        .monospace()
                                        .small()
                                        .color(theme.fg_sec),
                                )
                                .truncate(),
                            );
                        }
                    } else {
                        for change in session_changes.iter().take(8) {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&change.path)
                                        .monospace()
                                        .small()
                                        .color(theme.fg_sec),
                                )
                                .truncate(),
                            );
                        }
                    }
                });
            }

            // 6. Direct subagent children (click to jump inspector focus right inside Option B).
            let direct_children: Vec<&SessionListItem> = app
                .sessions
                .iter()
                .filter(|s| {
                    s.lineage
                        .as_ref()
                        .is_some_and(|l| l.parent_session_id == item.session_id)
                })
                .collect();
            if !direct_children.is_empty() {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.label(
                        RichText::new(format!("Subagents ({})", direct_children.len()))
                            .size(11.0)
                            .strong()
                            .color(theme.fg_muted),
                    );
                    for child in direct_children {
                        let child_name = session_row_title(child);
                        let child_loaded = app.session(child.session_id);
                        let child_attn = child_loaded
                            .and_then(|s| s.pending_approval())
                            .is_some();
                        let child_active = child.running
                            || child_loaded.is_some_and(|s| s.status != SessionUiStatus::Idle);
                        let child_meta = subagent_timeline_meta(app, child);
                        let (badge_label, badge_fg, badge_bg) =
                            status_badge_spec(child_active, child_attn, child_meta.as_ref(), theme);
                        let child_dot = if child_attn {
                            theme.warn
                        } else if child_active {
                            theme.accent
                        } else {
                            theme.pos
                        };
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let (rect, _) =
                                ui.allocate_exact_size(egui::vec2(6.0, 6.0), Sense::hover());
                            ui.painter()
                                .rect_filled(rect, CornerRadius::same(1), child_dot);
                            if ui
                                .add(
                                    theme
                                        .quiet_button(&child_name, false)
                                        .with_accessible_label(format!("Inspect {child_name}"))
                                        .min_size(egui::vec2(0.0, 22.0)),
                                )
                                .clicked()
                            {
                                *next_selected = Some(child.session_id);
                            }
                            if badge_label != "Idle" {
                                theme.paint_pill(
                                    ui,
                                    badge_label,
                                    badge_fg,
                                    badge_bg,
                                    if child_attn {
                                        theme.warn_border
                                    } else {
                                        Color32::TRANSPARENT
                                    },
                                );
                            }
                            if let Some(diff) = child_meta
                                .as_ref()
                                .and_then(|m| m.diff_summary)
                                .filter(|d| d.files_changed > 0)
                            {
                                ui.label(
                                    RichText::new(format!("+{}", diff.insertions))
                                        .monospace()
                                        .small()
                                        .color(theme.pos),
                                );
                                ui.label(
                                    RichText::new(format!("-{}", diff.deletions))
                                        .monospace()
                                        .small()
                                        .color(theme.danger),
                                );
                            }
                        });
                    }
                });
            }
        });
}

fn paint_inspector_heading(ui: &mut Ui, title: &str, max_width: f32, color: Color32) {
    let font = egui::FontId::proportional(15.0);
    let galley = ui
        .painter()
        .layout(title.to_owned(), font, color, max_width.max(60.0));
    let size = egui::vec2(galley.size().x.min(max_width.max(60.0)), galley.size().y);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("Inspecting {title}")));
    ui.painter().galley(rect.min, galley, color);
}

fn render_meta_kv(
    ui: &mut Ui,
    row_width: f32,
    key: &str,
    value: &str,
    hover_full: Option<&str>,
    mono: bool,
    theme: &HarutalTheme,
) {
    let key_w = 96.0_f32.min(row_width * 0.42);
    let gap = 10.0;
    let val_w = (row_width - key_w - gap).max(48.0);
    let row_h = (theme.meta_px() + 6.0).max(18.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        fixed_table_cell(
            ui,
            key_w,
            row_h,
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.add(
                    egui::Label::new(RichText::new(key).size(11.0).color(theme.fg_muted))
                        .truncate(),
                );
            },
        );
        fixed_table_cell(
            ui,
            val_w,
            row_h,
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                let mut rt = RichText::new(value).small().color(theme.fg);
                if mono {
                    rt = rt.monospace();
                }
                let resp = ui.add(egui::Label::new(rt).truncate());
                if let Some(full) = hover_full {
                    resp.on_hover_text(full);
                }
            },
        );
    });
}

/// Allocates a fixed-width table column cell so right-side columns stay vertically aligned across
/// the header, root rows, and indented descendant rows without shrinking to content width.
fn fixed_table_cell(
    ui: &mut Ui,
    width: f32,
    height: f32,
    layout: egui::Layout,
    add_contents: impl FnOnce(&mut Ui),
) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width.max(1.0), height), Sense::hover());
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(layout));
    // Clip strictly to the column's horizontal bounds while allowing 1 px vertical stroke leeway
    // so inline buttons never have their top or bottom border shaved off by subpixel rounding.
    child.set_clip_rect(rect.expand2(egui::vec2(0.0, 1.0)).intersect(ui.clip_rect()));
    add_contents(&mut child);
}

/// Renders the bound, focus-trapped full approval review modal when active.
pub fn show_mission_approval_review(
    ctx: &egui::Context,
    app: &AppViewModel,
    theme: &HarutalTheme,
    review: &mut MissionApprovalReviewState,
    actions: &mut Vec<MissionAction>,
) {
    let Some(target) = review.target() else {
        return;
    };
    let data = app
        .session(target.session_id)
        .and_then(|session| {
            session
                .pending_approvals
                .iter()
                .find(|pending| pending.approval_id == Some(target.approval_id))
        })
        .and_then(ApprovalCardData::from_pending);
    let Some(data) = data else {
        // The displayed approval was cancelled, replaced, or its session disappeared.
        review.close(ctx);
        return;
    };

    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
        review.close(ctx);
        return;
    }

    let focused_before = ctx.memory(|memory| memory.focused());
    let review_has_focus = focused_before.is_some_and(|id| {
        review
            .button_ids
            .iter()
            .flatten()
            .any(|button_id| *button_id == id)
    });
    if let Some(index) = review
        .button_ids
        .iter()
        .position(|id| *id == focused_before)
        && let Some(button) = ReviewButton::from_index(index)
    {
        review.focused = button;
    }

    let mut keyboard_outcome: Option<ReviewButton> = None;
    let mut focus_move: Option<ReviewButton> = None;
    if review_has_focus {
        let enter = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
        let shift_tab = ctx.input_mut(|input| input.consume_key(Modifiers::SHIFT, Key::Tab));
        let tab = !shift_tab && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Tab));
        if enter {
            keyboard_outcome = Some(review.focused);
        } else if shift_tab {
            focus_move = Some(review.focused.previous());
        } else if tab {
            focus_move = Some(review.focused.next());
        }
        if enter || shift_tab || tab {
            ctx.memory_mut(|memory| memory.move_focus(FocusDirection::None));
        }
    }
    if let Some(button) = focus_move {
        review.focused = button;
    }

    let viewport = ctx.content_rect();
    let max_w = (viewport.width() - 48.0).clamp(260.0, 720.0);
    let args_max_height = (viewport.height() * 0.30).clamp(96.0, 240.0);
    let caveat = no_sandbox_caveat(&data.prompt.call);
    let mut clicked: Option<ReviewButton> = None;
    let mut button_ids: [Option<Id>; 3] = [None; 3];

    egui::Modal::new(Id::unique("harutal_mission_approval_review")).show(ctx, |ui| {
        ui.set_max_width(max_w);
        ui.set_min_width(max_w.min(ui.available_width()));
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.label(
            RichText::new("Review request before allowing")
                .strong()
                .color(theme.fg),
        );
        show_approval_header_and_arguments(
            ui,
            theme,
            &data,
            args_max_height,
            "harutal_mission_review_args",
        );
        ui.add(egui::Label::new(RichText::new(&caveat).small().color(theme.warn)).wrap());
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Allow once approves only this call in the displayed session. It does not create a session-wide grant.",
                )
                .small()
                .color(theme.fg_muted),
            )
            .wrap(),
        );

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let allow_once = ui.add(theme.primary_button(ReviewButton::AllowOnce.label()));
            if allow_once.clicked() {
                clicked = Some(ReviewButton::AllowOnce);
            }
            let deny = ui.add(theme.danger_outline_button(ReviewButton::Deny.label()));
            if deny.clicked() {
                clicked = Some(ReviewButton::Deny);
            }
            let close = ui.add(theme.secondary_button(ReviewButton::Close.label()));
            if close.clicked() {
                clicked = Some(ReviewButton::Close);
            }
            button_ids = [Some(allow_once.id), Some(deny.id), Some(close.id)];

            if ui.available_width() > 260.0 {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    for (key, action) in [("Tab", "cycle"), ("Esc", "close"), ("Enter", "activate")]
                    {
                        paint_kbd_hint(ui, theme, key, action);
                    }
                });
            }
        });
    });
    review.button_ids = button_ids;

    let outcome = keyboard_outcome.or(clicked);
    if let Some(button) = outcome {
        match button {
            ReviewButton::AllowOnce => actions.push(MissionAction::DecideApproval {
                session_id: target.session_id,
                approval_id: target.approval_id,
                decision: ApprovalDecision::Once,
            }),
            ReviewButton::Deny => actions.push(MissionAction::DecideApproval {
                session_id: target.session_id,
                approval_id: target.approval_id,
                decision: ApprovalDecision::Deny,
            }),
            ReviewButton::Close => {}
        }
        review.close(ctx);
        return;
    }

    let focused_after = ctx.memory(|memory| memory.focused());
    let focused_index = review.button_ids.iter().position(|id| *id == focused_after);
    let needs_initial_focus = review.needs_initial_focus;
    if needs_initial_focus {
        // egui focuses the first widget in a new modal; keep the non-deciding control focused
        // until the user explicitly navigates to Allow once.
        review.focused = ReviewButton::Close;
        review.needs_initial_focus = false;
    } else if focus_move.is_none()
        && let Some(index) = focused_index
        && let Some(button) = ReviewButton::from_index(index)
    {
        review.focused = button;
    }
    let target_index = review.focused.index();
    if let Some(target_id) = review.button_ids.get(target_index).copied().flatten() {
        if needs_initial_focus || focus_move.is_some() || focused_index.is_none() {
            ctx.memory_mut(|memory| memory.request_focus(target_id));
        }
        ctx.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                target_id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use harutal_agent::SecretRedactor;
    use harutal_core::content::UserContentPart;
    use harutal_core::events::{EventEnvelope, SessionEvent};
    use harutal_core::ids::{CallId, Seq, TurnId};
    use harutal_core::policy::SessionGrantKey;
    use harutal_core::tools::{HostToolCall, ShellExecArgs};

    use super::*;
    use crate::view_model::{PreviewRole, SessionViewModel};

    struct MissionState {
        app: AppViewModel,
        theme: HarutalTheme,
        review: MissionApprovalReviewState,
        actions: Vec<MissionAction>,
    }

    fn approval_id(sec: u64) -> ApprovalId {
        ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, sec, 0))
    }

    fn redact_approval_event(event: &mut SessionEvent, redactor: &SecretRedactor) {
        if let SessionEvent::ApprovalRequested {
            call,
            grant_key,
            reason,
            ..
        } = event
        {
            if let HostToolCall::ShellExec(args) = call {
                redactor.redact_in_place(&mut args.command);
                if let Some(cwd) = &mut args.cwd {
                    redactor.redact_in_place(cwd);
                }
            }
            if let SessionGrantKey::ShellExec {
                command,
                resolved_cwd,
            } = grant_key
            {
                redactor.redact_in_place(command);
                let original = resolved_cwd.display().to_string();
                let redacted = redactor.redact(&original);
                if redacted != original {
                    *resolved_cwd = PathBuf::from(redacted);
                }
            }
            if let Some(reason) = reason {
                redactor.redact_in_place(reason);
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "fixture builder mirrors the approval payload fields in one call"
    )]
    fn pending_session(
        title: &str,
        command: &str,
        raw_cwd: &str,
        resolved_cwd: &str,
        reason: &str,
        updated_sec: i64,
        approval_sec: u64,
        redactor: &SecretRedactor,
    ) -> (SessionId, SessionListItem, SessionViewModel, ApprovalId) {
        let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
        let approval_id = approval_id(approval_sec);
        let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, approval_sec, 0));
        let call_id = CallId::try_new(format!("call_{approval_sec}")).unwrap();
        let call = HostToolCall::ShellExec(ShellExecArgs {
            command: command.to_owned(),
            cwd: Some(raw_cwd.to_owned()),
            timeout_ms: Some(5_000),
        });
        let ts = jiff::Timestamp::from_second(updated_sec).unwrap();
        let mut events = vec![
            EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id }),
            EventEnvelope::new(
                Seq(1),
                ts,
                SessionEvent::UserMessage {
                    turn_id,
                    content: vec![UserContentPart::Text {
                        text: title.to_owned(),
                    }],
                },
            ),
            EventEnvelope::new(
                Seq(2),
                ts,
                SessionEvent::ApprovalRequested {
                    approval_id,
                    call_id,
                    call: call.clone(),
                    grant_key: SessionGrantKey::shell_exec(command, resolved_cwd),
                    reason: Some(reason.to_owned()),
                },
            ),
        ];
        for event in &mut events {
            redact_approval_event(&mut event.event, redactor);
        }
        let workspace = PathBuf::from("/tmp/mission-workspace");
        let item = SessionListItem {
            session_id,
            workspace: workspace.clone(),
            created_at: ts,
            updated_at: ts,
            preview: Some(title.to_owned()),
            preview_role: Some(PreviewRole::User),
            title: Some(title.to_owned()),
            running: true,
            lineage: None,
        };
        let view = SessionViewModel::from_events(session_id, workspace, &events);
        (session_id, item, view, approval_id)
    }

    struct TwoSessionFixture {
        app: AppViewModel,
        alpha_id: SessionId,
        alpha_approval: ApprovalId,
        alpha_command: String,
        alpha_cwd: String,
        beta_command: String,
        beta_cwd: String,
    }

    fn two_session_app() -> TwoSessionFixture {
        let redactor = SecretRedactor::new(["top-secret-canary"]).unwrap();
        let raw_alpha_command =
            "printf 'top-secret-canary alpha one\\nalpha two\\nalpha three'\npwd".to_owned();
        let alpha_command = redactor.redact(&raw_alpha_command);
        assert!(alpha_command.contains("[REDACTED]"));
        assert!(!alpha_command.contains("top-secret-canary"));
        let beta_command = "printf 'beta one\\nbeta two\\nbeta three'\npwd".to_owned();
        let (alpha_id, alpha_item, alpha_view, alpha_approval) = pending_session(
            "Alpha session",
            &raw_alpha_command,
            "./alpha-subdir",
            "/tmp/mission-workspace/alpha-subdir",
            "Run the alpha multiline check",
            200,
            20,
            &redactor,
        );
        let (_, beta_item, beta_view, _) = pending_session(
            "Beta session",
            &beta_command,
            "./beta-subdir",
            "/tmp/mission-workspace/beta-subdir",
            "Run the beta multiline check",
            100,
            21,
            &redactor,
        );
        let mut app = AppViewModel::new();
        app.open_workspace(PathBuf::from("/tmp/mission-workspace"));
        app.set_sessions(vec![alpha_item, beta_item]);
        app.upsert_session(alpha_view);
        app.upsert_session(beta_view);
        app.select_session(alpha_id);
        TwoSessionFixture {
            app,
            alpha_id,
            alpha_approval,
            alpha_command,
            alpha_cwd: "/tmp/mission-workspace/alpha-subdir".to_owned(),
            beta_command,
            beta_cwd: "/tmp/mission-workspace/beta-subdir".to_owned(),
        }
    }

    fn mission_harness(
        app: AppViewModel,
        width: f32,
        height: f32,
    ) -> Harness<'static, MissionState> {
        Harness::builder()
            .with_size(egui::Vec2::new(width, height))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, state| {
                    let actions =
                        show_mission_control(ui, &state.app, &state.theme, &mut state.review);
                    state.actions.extend(actions);
                },
                MissionState {
                    app,
                    theme: HarutalTheme::breeze_dark(),
                    review: MissionApprovalReviewState::default(),
                    actions: Vec::new(),
                },
            )
    }

    fn text_shape_positions(
        shapes: &[egui::epaint::ClippedShape],
        needle: &str,
    ) -> Vec<egui::Pos2> {
        fn walk(shape: &egui::epaint::Shape, needle: &str, out: &mut Vec<egui::Pos2>) {
            match shape {
                egui::epaint::Shape::Text(text) => {
                    if text.galley.text().contains(needle) {
                        out.push(text.pos);
                    }
                }
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, needle, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            walk(&clipped.shape, needle, &mut out);
        }
        out
    }

    fn open_first_review(harness: &mut Harness<'_, MissionState>) {
        harness
            .get_all_by_label("Review request…")
            .next()
            .expect("tile review button")
            .click_accesskit();
        harness.step();
        harness.step();
        assert!(harness.state().review.is_open(), "review should open");
    }

    #[test]
    fn tile_shows_compact_fields_without_direct_allow_at_wide_and_portrait_widths() {
        for (width, height) in [(1440.0, 900.0), (480.0, 800.0)] {
            let fixture = two_session_app();
            let mut harness = mission_harness(fixture.app, width, height);
            harness.step();
            harness.step();

            assert_eq!(
                harness.query_all_by_label("Review request…").count(),
                2,
                "each pending tile offers a full review"
            );
            assert!(
                harness.query_by_label("Allow once").is_none(),
                "tiles never expose a direct allow action at {width}px"
            );
            assert!(
                harness
                    .query_all_by_label("Secrets redacted")
                    .next()
                    .is_some(),
                "tiles state redaction at {width}px"
            );
            assert!(
                harness
                    .query_all_by_label_contains("Reason: Run the alpha multiline check")
                    .next()
                    .is_some()
            );
            assert!(
                harness
                    .query_all_by_label_contains("Reason: Run the beta multiline check")
                    .next()
                    .is_some()
            );
            assert!(harness.query_by_label("Alpha session").is_some());
            assert!(harness.query_by_label("Beta session").is_some());
            assert!(
                harness
                    .query_by_label(fixture.alpha_command.as_str())
                    .is_none(),
                "full multiline command is not readable before opening review"
            );
            assert!(
                harness
                    .query_by_label(fixture.beta_command.as_str())
                    .is_none()
            );
            assert!(harness.query_by_label(fixture.alpha_cwd.as_str()).is_none());
            assert!(harness.query_by_label(fixture.beta_cwd.as_str()).is_none());
            let shapes = harness.output().shapes.clone();
            for label in ["Review request…", "Deny"] {
                for node in harness.query_all_by_label(label) {
                    let r = node.rect();
                    assert!(
                        r.right() <= width - 1.0,
                        "{label} button {r:?} horizontally clipped at {width}px"
                    );
                    let mut matched_shape = false;
                    for clipped in &shapes {
                        if let egui::epaint::Shape::Rect(rect_shape) = &clipped.shape
                            && (rect_shape.rect.left() - r.left()).abs() <= 2.0
                            && (rect_shape.rect.top() - r.top()).abs() <= 2.0
                            && (rect_shape.rect.width() - r.width()).abs() <= 2.0
                            && (rect_shape.rect.height() - r.height()).abs() <= 2.0
                        {
                            matched_shape = true;
                            assert!(
                                clipped.clip_rect.top() <= rect_shape.rect.top() - 0.5
                                    && clipped.clip_rect.bottom() >= rect_shape.rect.bottom() + 0.5,
                                "{label} button rect {:?} vertically clipped by {:?}",
                                rect_shape.rect,
                                clipped.clip_rect
                            );
                        }
                    }
                    assert!(
                        matched_shape,
                        "expected painted rect shape for {label} button {r:?} at {width}px"
                    );
                }
            }
        }
    }

    #[test]
    fn review_shows_complete_redacted_details_without_session_grant() {
        let fixture = two_session_app();
        let mut harness = mission_harness(fixture.app, 1440.0, 900.0);
        harness.step();
        open_first_review(&mut harness);

        assert!(
            harness
                .query_all_by_label("Tool: shell.exec")
                .next()
                .is_some()
        );
        assert!(
            harness
                .query_all_by_label_contains("Reason: Run the alpha multiline check")
                .next()
                .is_some()
        );
        assert!(
            harness
                .query_by_label(fixture.alpha_command.as_str())
                .is_some(),
            "review shows the complete multiline command"
        );
        assert!(
            harness.query_by_label(fixture.alpha_cwd.as_str()).is_some(),
            "review shows the resolved working directory from the host grant key"
        );
        assert!(
            harness
                .query_all_by_label("Secrets redacted")
                .next()
                .is_some()
        );
        assert!(
            harness
                .query_all_by_label_contains("No OS sandbox: this command runs as /bin/bash")
                .next()
                .is_some()
        );
        assert!(
            harness
                .query_all_by_label_contains("does not create a session-wide grant")
                .next()
                .is_some()
        );
        assert!(harness.query_all_by_label("Allow once").next().is_some());
        assert!(harness.query_all_by_label("Deny").next().is_some());
        assert!(harness.query_all_by_label("Close review").next().is_some());
        assert!(
            harness.query_by_label("Allow for session").is_none(),
            "Mission Control review must not add a session-wide grant control"
        );
        assert!(
            harness
                .query_all_by_label_contains("top-secret-canary")
                .next()
                .is_none(),
            "rendered output never contains an unredacted secret"
        );
        assert!(
            harness
                .query_all_by_label_contains("[REDACTED]")
                .next()
                .is_some(),
            "the canary passed through the host redactor and renders as [REDACTED]"
        );
    }

    #[test]
    fn review_long_arguments_scroll_inside_a_bounded_modal() {
        let long_command = (0..120)
            .map(|index| {
                format!("echo line-{index:03} with enough words to occupy the argument well")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let (session_id, item, view, _) = pending_session(
            "Long command session",
            &long_command,
            "./long-subdir",
            "/tmp/mission-workspace/long-subdir",
            "Run the long multiline check",
            200,
            42,
            &SecretRedactor::empty(),
        );
        let mut app = AppViewModel::new();
        app.open_workspace(PathBuf::from("/tmp/mission-workspace"));
        app.set_sessions(vec![item]);
        app.upsert_session(view);
        app.select_session(session_id);
        let mut harness = mission_harness(app, 1440.0, 900.0);
        harness.step();
        open_first_review(&mut harness);

        let close = harness.get_by_label("Close review").rect();
        assert!(
            close.top() >= 0.0 && close.bottom() <= 900.0,
            "bounded review modal must stay inside the viewport: {close:?}"
        );
        let tool = harness.get_by_label("Tool: shell.exec").rect();
        let before = text_shape_positions(&harness.output().shapes, "line-000");
        assert!(
            !before.is_empty(),
            "the long argument text is rendered inside the review"
        );
        let pointer = egui::Pos2::new(720.0, tool.bottom() + 40.0);
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(pointer));
        harness.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -240.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        harness.step();
        let after = text_shape_positions(&harness.output().shapes, "line-000");
        assert!(
            !after.is_empty(),
            "the scrolled argument text remains rendered"
        );
        assert!(
            after[0].y < before[0].y,
            "the long argument well must scroll: before={:?}, after={:?}",
            before[0],
            after[0]
        );
        let close_after = harness.get_by_label("Close review").rect();
        assert!(
            close_after.top() >= 0.0 && close_after.bottom() <= 900.0,
            "scrolling stays inside the bounded argument well: {close_after:?}"
        );
    }

    #[test]
    fn review_keyboard_navigation_emits_exactly_one_bound_decision() {
        let fixture = two_session_app();
        let alpha_id = fixture.alpha_id;
        let alpha_approval = fixture.alpha_approval;
        let mut harness = mission_harness(fixture.app, 1440.0, 900.0);
        harness.step();
        open_first_review(&mut harness);

        assert_eq!(
            harness.state().review.focused,
            ReviewButton::Close,
            "review opens with the non-deciding control focused"
        );
        harness.key_press(Key::Tab);
        harness.step();
        assert_eq!(harness.state().review.focused, ReviewButton::AllowOnce);
        harness.key_press(Key::Tab);
        harness.step();
        assert_eq!(harness.state().review.focused, ReviewButton::Deny);
        harness.key_press_modifiers(Modifiers::SHIFT, Key::Tab);
        harness.step();
        assert_eq!(harness.state().review.focused, ReviewButton::AllowOnce);

        harness.key_press(Key::Enter);
        harness.step();
        harness.step();
        assert!(!harness.state().review.is_open());
        let decisions: Vec<_> = harness
            .state()
            .actions
            .iter()
            .filter_map(|action| match action {
                MissionAction::DecideApproval {
                    session_id,
                    approval_id,
                    decision,
                } => Some((*session_id, *approval_id, *decision)),
                _ => None,
            })
            .collect();
        assert_eq!(
            decisions,
            vec![(alpha_id, alpha_approval, ApprovalDecision::Once)],
            "one decision bound to the displayed session and approval id"
        );

        // Escape closes the review without deciding.
        let fixture = two_session_app();
        let mut harness = mission_harness(fixture.app, 1440.0, 900.0);
        harness.step();
        open_first_review(&mut harness);
        harness.key_press(Key::Escape);
        harness.step();
        harness.step();
        assert!(!harness.state().review.is_open());
        assert!(harness.state().actions.is_empty());
    }

    #[test]
    fn review_closes_when_approval_is_cancelled_or_replaced() {
        let fixture = two_session_app();
        let alpha_id = fixture.alpha_id;
        let alpha_approval = fixture.alpha_approval;
        let mut harness = mission_harness(fixture.app, 1440.0, 900.0);
        harness.step();
        open_first_review(&mut harness);
        assert_eq!(
            harness.state().review.target(),
            Some(MissionApprovalTarget {
                session_id: alpha_id,
                approval_id: alpha_approval,
            })
        );

        harness
            .state_mut()
            .app
            .session_mut(alpha_id)
            .unwrap()
            .pending_approvals
            .clear();
        harness.step();
        harness.step();
        assert!(
            !harness.state().review.is_open(),
            "cancelling the displayed request closes the review"
        );
        assert!(harness.state().actions.is_empty());

        // Reopen and replace the request with a different approval id while details are open.
        let (_, _, replacement_view, replacement_id) = pending_session(
            "Alpha session",
            "echo replacement",
            "./alpha-subdir",
            "/tmp/mission-workspace/alpha-subdir",
            "Replacement approval",
            200,
            99,
            &SecretRedactor::empty(),
        );
        let replacement_pending = replacement_view.pending_approval().unwrap().clone();
        harness
            .state_mut()
            .app
            .session_mut(alpha_id)
            .unwrap()
            .pending_approvals = vec![replacement_pending.clone()];
        harness.step();
        harness.step();
        open_first_review(&mut harness);
        assert_eq!(
            harness.state().review.target().unwrap().approval_id,
            replacement_id
        );

        let another_id = approval_id(120);
        let mut another_pending = replacement_pending;
        another_pending.approval_id = Some(another_id);
        another_pending.reason = Some("Another approval".to_owned());
        harness
            .state_mut()
            .app
            .session_mut(alpha_id)
            .unwrap()
            .pending_approvals = vec![another_pending];
        harness.step();
        harness.step();
        assert!(
            !harness.state().review.is_open(),
            "replacing the displayed approval closes the stale review"
        );
        assert!(harness.state().actions.is_empty());

        // Clicking the fresh tile opens the replacement id, never the old one.
        open_first_review(&mut harness);
        assert_eq!(
            harness.state().review.target().unwrap().approval_id,
            another_id
        );
        harness.get_by_label("Allow once").click_accesskit();
        harness.step();
        harness.step();
        let decision = harness
            .state()
            .actions
            .iter()
            .find_map(|action| match action {
                MissionAction::DecideApproval {
                    approval_id,
                    decision,
                    ..
                } => Some((*approval_id, *decision)),
                _ => None,
            })
            .expect("decision action");
        assert_eq!(decision, (another_id, ApprovalDecision::Once));
    }

    #[test]
    fn master_detail_keyboard_navigation_and_open_session_work_without_direct_allow() {
        let fixture = two_session_app();
        let beta_id = fixture
            .app
            .sessions
            .iter()
            .find(|s| s.title.as_deref() == Some("Beta session"))
            .expect("beta session")
            .session_id;
        let mut harness = mission_harness(fixture.app, 1440.0, 900.0);
        harness.step();
        harness.step();

        assert!(
            harness.query_by_label("Inspecting Alpha session").is_some(),
            "Triage Inspector defaults to the active session"
        );
        assert!(
            harness.query_by_label("Open full review…").is_some(),
            "Triage Inspector offers Open full review… without exposing Allow once directly"
        );
        assert!(harness.query_by_label("Allow once").is_none());

        // ArrowDown moves the Triage Inspector selection to Beta without opening the session yet.
        harness.key_press(Key::ArrowDown);
        harness.step();
        harness.step();
        assert!(
            harness.query_by_label("Inspecting Beta session").is_some(),
            "ArrowDown updates the Triage Inspector to the next visible row"
        );
        assert!(
            harness.state().actions.is_empty(),
            "moving selection in Master-Detail does not immediately leave the overview"
        );

        // Clicking Open session emits OpenSession for the inspected row.
        harness.get_by_label("Open session").click_accesskit();
        harness.step();
        assert_eq!(
            harness.state().actions,
            vec![MissionAction::OpenSession(beta_id)]
        );
    }

    #[test]
    fn triage_inspector_renders_swarm_board_posts_from_root_log() {
        use harutal_core::ids::SwarmPostId;
        use harutal_core::subagent::{SubagentName, SwarmAuthor, SwarmMention};

        let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
        let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 300, 0));
        let ts = jiff::Timestamp::from_second(300).unwrap();
        let agent = SubagentName::try_new("impl-1").unwrap();
        let events = vec![
            EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id }),
            EventEnvelope::new(
                Seq(1),
                ts,
                SessionEvent::UserMessage {
                    turn_id,
                    content: vec![UserContentPart::Text {
                        text: "Coordinate the swarm".to_owned(),
                    }],
                },
            ),
            EventEnvelope::new(
                Seq(2),
                ts,
                SessionEvent::SwarmPost {
                    post_id: SwarmPostId::from_u128(uuid::Uuid::now_v7().as_u128()),
                    author_session_id: session_id,
                    author: SwarmAuthor::Lead,
                    body: "@impl-1 please report status".to_owned(),
                    mentions: vec![SwarmMention::Agent {
                        name: agent.clone(),
                    }],
                    reply_to: None,
                },
            ),
            EventEnvelope::new(
                Seq(3),
                ts,
                SessionEvent::SwarmPost {
                    post_id: SwarmPostId::from_u128(uuid::Uuid::now_v7().as_u128()),
                    author_session_id: session_id,
                    author: SwarmAuthor::Agent { name: agent },
                    body: "Implementation is green; running review.".to_owned(),
                    mentions: vec![SwarmMention::Lead],
                    reply_to: None,
                },
            ),
        ];
        let workspace = PathBuf::from("/tmp/mission-workspace");
        let item = SessionListItem {
            session_id,
            workspace: workspace.clone(),
            created_at: ts,
            updated_at: ts,
            preview: Some("Coordinate the swarm".to_owned()),
            preview_role: Some(PreviewRole::User),
            title: Some("Coordinate the swarm".to_owned()),
            running: false,
            lineage: None,
        };
        let view = SessionViewModel::from_events(session_id, workspace, &events);
        let mut app = AppViewModel::new();
        app.open_workspace(PathBuf::from("/tmp/mission-workspace"));
        app.set_sessions(vec![item]);
        app.upsert_session(view);
        app.select_session(session_id);

        let mut harness = mission_harness(app, 1440.0, 900.0);
        harness.step();
        harness.step();
        assert!(
            harness.query_by_label("Swarm Board").is_some(),
            "Triage Inspector exposes the Swarm Board section"
        );
        assert!(
            harness.query_by_label("2 posts").is_some(),
            "Swarm Board shows the root log post count"
        );
        assert!(
            harness
                .query_by_label_contains("@impl-1 please report status")
                .is_some(),
            "Swarm Board renders the post body"
        );
        assert!(
            harness
                .query_by_label_contains("Implementation is green; running review.")
                .is_some(),
            "Swarm Board renders posts authored by children"
        );
    }

    #[test]
    fn master_detail_long_title_and_model_never_overlap_table_columns() {
        let mut fixture = two_session_app();
        let long_title =
            "Fix Long-Session Scroll Lag & Narrow History Column (harutal-app) Two concrete causes";
        let sanitized_title = sanitize_untrusted_text(long_title, 72);
        fixture.app.sessions[0].title = Some(long_title.to_owned());
        fixture.app.top_bar.model = Some(
            harutal_core::ids::ModelId::try_new(
                "accounts/fireworks/routers/deepseek-v4p1-flash-1214".to_owned(),
            )
            .unwrap(),
        );

        let viewport_w = 2000.0;
        let mut harness = mission_harness(fixture.app, viewport_w, 1080.0);
        harness.step();
        harness.step();

        let updated_rect = harness.get_by_label("Updated").rect();
        let heading_rect = harness
            .get_by_label(&format!("Inspecting {sanitized_title}"))
            .rect();
        let open_btn_rect = harness.get_by_label("Open session").rect();

        assert!(
            updated_rect.right() + 8.0 < heading_rect.left(),
            "table Updated column ({updated_rect:?}) must never overlap Triage Inspector heading ({heading_rect:?})"
        );
        assert!(
            heading_rect.right() <= viewport_w - 8.0,
            "wrapped Triage Inspector heading ({heading_rect:?}) must stay inside viewport width {viewport_w}"
        );
        assert!(
            open_btn_rect.right() <= viewport_w - 8.0
                && open_btn_rect.left() > updated_rect.right(),
            "Triage Inspector footer button ({open_btn_rect:?}) must sit inside the right inspector pane"
        );
    }

    struct RouteTreeFixture {
        app: AppViewModel,
        root_id: SessionId,
        small_id: SessionId,
        large_id: SessionId,
    }

    fn route_tree_fixture() -> RouteTreeFixture {
        use std::collections::BTreeMap;
        use std::num::{NonZeroU32, NonZeroU64};

        use harutal_config::credentials::CredentialRef;
        use harutal_config::schema::{
            ConfigV1, DEFAULT_MAX_RETRIES, DEFAULT_PROVIDER_TIMEOUT_MS, ModelConfig,
            ProviderConfig, ResponseState,
        };
        use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId, RequestId};
        use harutal_core::policy::PermissionMode;
        use harutal_core::subagent::{
            BoardParticipation, SubagentDepth, SubagentLineage, SubagentName, SubagentRole,
            SubagentWorkspace,
        };

        let provider_id = ProviderId::try_new("mock".to_owned()).unwrap();
        let small_model = ModelId::try_new("small".to_owned()).unwrap();
        let large_model = ModelId::try_new("large".to_owned()).unwrap();
        let main_model = ModelId::try_new("main".to_owned()).unwrap();

        let mut models = BTreeMap::new();
        for (id, window) in [
            (small_model.clone(), 200_000_u64),
            (large_model.clone(), 1_000_000_u64),
            (main_model.clone(), 500_000_u64),
        ] {
            models.insert(
                id,
                ModelConfig {
                    context_window: NonZeroU64::new(window),
                    tool_calling: Some(true),
                    ..ModelConfig::default()
                },
            );
        }
        let mut config = ConfigV1::default();
        config.agent.provider = provider_id.clone();
        config.agent.model = Some(main_model.clone());
        config.providers.insert(
            provider_id.clone(),
            ProviderConfig {
                display_name: "Mock".to_owned(),
                base_url: BaseUrl::parse("http://127.0.0.1:8080/v1").unwrap(),
                api: ApiProtocol::ChatCompletions,
                response_state: ResponseState::Stateless,
                credential: CredentialRef::parse("credential:mock").unwrap(),
                timeout_ms: DEFAULT_PROVIDER_TIMEOUT_MS,
                max_retries: DEFAULT_MAX_RETRIES,
                prompt_cache_key: false,
                models,
            },
        );
        config.validate().unwrap();
        let agent_caps = config.resolve_agent_capabilities(None).unwrap();
        assert_eq!(agent_caps.context_window.value.get(), 500_000);
        for (model, expected_window) in [(&small_model, 200_000_u64), (&large_model, 1_000_000_u64)]
        {
            let resolved = config
                .resolve_model_capabilities(&provider_id, model, None)
                .unwrap();
            assert!(resolved.tool_calling.value);
            assert_eq!(resolved.context_window.value.get(), expected_window);
        }

        let root_ts = jiff::Timestamp::from_second(1_000).unwrap();
        let small_ts = jiff::Timestamp::from_second(1_001).unwrap();
        let large_ts = jiff::Timestamp::from_second(1_002).unwrap();
        let root_id = SessionId::from_u128(0xA001);
        let small_id = SessionId::from_u128(0xA002);
        let large_id = SessionId::from_u128(0xA003);
        let workspace = PathBuf::from("/tmp/mission-route-workspace");

        let usage_session = |session_id: SessionId,
                             model: ModelId,
                             ts: jiff::Timestamp,
                             seq_base: u64,
                             input_tokens: u64,
                             output_tokens: u64| {
            SessionViewModel::from_events(
                session_id,
                workspace.clone(),
                &[
                    EventEnvelope::new(
                        Seq(0),
                        ts,
                        SessionEvent::SessionRoute {
                            provider: provider_id.clone(),
                            model,
                            reasoning: None,
                            permission_mode: PermissionMode::WorkspaceWrite,
                        },
                    ),
                    EventEnvelope::new(
                        Seq(seq_base),
                        ts,
                        SessionEvent::Usage {
                            request_id: RequestId::new_v7(uuid::Timestamp::from_unix(
                                uuid::NoContext,
                                ts.as_second() as u64,
                                0,
                            )),
                            attempt: std::num::NonZeroU32::MIN,
                            input_tokens,
                            output_tokens,
                            reasoning_tokens: None,
                            cached_input_tokens: None,
                        },
                    ),
                ],
            )
        };

        let root_view = usage_session(root_id, main_model.clone(), root_ts, 10, 20_000, 1_000);
        let small_view = usage_session(small_id, small_model, small_ts, 20, 100_000, 1_000);
        let large_view = usage_session(large_id, large_model, large_ts, 30, 100_000, 2_000);

        assert_eq!(root_view.projection.context.last_input_tokens, Some(20_000));
        assert_eq!(
            small_view.projection.context.last_input_tokens,
            Some(100_000)
        );
        assert_eq!(
            large_view.projection.context.last_input_tokens,
            Some(100_000)
        );

        let lineage = |name: &str, role: Option<&str>| SubagentLineage {
            root_session_id: root_id,
            parent_session_id: root_id,
            depth: SubagentDepth::new(NonZeroU32::MIN),
            name: SubagentName::try_new(name).unwrap(),
            role: role.map(|value| SubagentRole::try_new(value).unwrap()),
            workspace: SubagentWorkspace::Inherit,
            board: BoardParticipation::Joined,
        };
        let item = |session_id: SessionId,
                    ts: jiff::Timestamp,
                    title: &str,
                    lineage: Option<SubagentLineage>| SessionListItem {
            session_id,
            workspace: workspace.clone(),
            created_at: ts,
            updated_at: ts,
            preview: Some(title.to_owned()),
            preview_role: None,
            title: Some(title.to_owned()),
            running: false,
            lineage,
        };

        let root_item = item(root_id, root_ts, "Root session", None);
        let small_item = item(
            small_id,
            small_ts,
            "Small child",
            Some(lineage("small-worker", Some("compact model worker"))),
        );
        let large_item = item(
            large_id,
            large_ts,
            "Large child",
            Some(lineage("large-worker", None)),
        );

        let mut app = AppViewModel::new();
        app.open_workspace(workspace);
        app.apply_config(&config, &agent_caps).unwrap();
        app.set_sessions(vec![root_item, small_item, large_item]);
        app.upsert_session(root_view);
        app.upsert_session(small_view);
        app.upsert_session(large_view);
        app.select_session(root_id);
        assert_eq!(app.top_bar.context_window.get(), 500_000);

        RouteTreeFixture {
            app,
            root_id,
            small_id,
            large_id,
        }
    }

    #[test]
    fn mission_control_uses_per_child_session_route_context_window_for_context_percent() {
        let fixture = route_tree_fixture();
        let mut harness = mission_harness(fixture.app.clone(), 1440.0, 900.0);
        for _ in 0..3 {
            harness.step();
        }
        let shapes = &harness.output().shapes;
        let small_positions = text_shape_positions(shapes, "50%");
        let large_positions = text_shape_positions(shapes, "10%");
        assert!(
            !small_positions.is_empty(),
            "small-window child must show 50% (100k / 200k), not top-bar 20%"
        );
        assert!(
            !large_positions.is_empty(),
            "large-window child must show 10% (100k / 1M), not top-bar 20%"
        );
        let small_pos = small_positions[0];
        let large_pos = large_positions[0];
        assert!(
            (small_pos.x - large_pos.x).abs() < 1.0,
            "both percentages must sit in the aligned Context column: {small_pos:?} vs {large_pos:?}"
        );
        assert!(
            small_pos.y < large_pos.y,
            "small child row must precede large child row in tree order: {small_pos:?} vs {large_pos:?}"
        );
        assert!(text_shape_positions(shapes, "20%").is_empty());
        assert!(text_shape_positions(shapes, "50.0%").is_empty());

        let mut child_app = fixture.app.clone();
        child_app.select_session(fixture.small_id);
        let mut child_harness = mission_harness(child_app, 1440.0, 900.0);
        for _ in 0..3 {
            child_harness.step();
        }
        assert!(
            !text_shape_positions(&child_harness.output().shapes, "100k / 200k (50%)").is_empty(),
            "Inspector Context usage for small child must use its 200k route window"
        );

        let mut root_app = fixture.app.clone();
        root_app.select_session(fixture.root_id);
        let mut root_harness = mission_harness(root_app, 1440.0, 900.0);
        for _ in 0..3 {
            root_harness.step();
        }
        assert!(
            !text_shape_positions(&root_harness.output().shapes, "20k / 500k (4%)").is_empty(),
            "Inspector Context usage for root uses main route window"
        );
    }

    #[test]
    fn mission_control_inspector_renders_token_and_tree_usage_totals() {
        let fixture = route_tree_fixture();
        let mut root_harness = mission_harness(fixture.app.clone(), 1440.0, 900.0);
        for _ in 0..3 {
            root_harness.step();
        }
        let root_shapes = &root_harness.output().shapes;
        assert!(root_harness.query_by_label("Token usage").is_some());
        assert!(root_harness.query_by_label("Tree usage").is_some());
        assert!(
            !text_shape_positions(root_shapes, "Token usage").is_empty(),
            "Token usage label is painted"
        );
        assert!(
            !text_shape_positions(root_shapes, "Tree usage").is_empty(),
            "Tree usage label is painted"
        );
        assert!(
            !text_shape_positions(root_shapes, "21k tok").is_empty(),
            "root Token usage sums input + output (20k + 1k = 21k)"
        );
        assert!(
            !text_shape_positions(root_shapes, "224k tok").is_empty(),
            "Tree usage sums root + both children (21k + 101k + 102k = 224k)"
        );

        let mut child_app = fixture.app.clone();
        child_app.select_session(fixture.large_id);
        let mut child_harness = mission_harness(child_app, 1440.0, 900.0);
        for _ in 0..3 {
            child_harness.step();
        }
        let child_shapes = &child_harness.output().shapes;
        assert!(child_harness.query_by_label("Token usage").is_some());
        assert!(child_harness.query_by_label("Tree usage").is_some());
        assert!(
            !text_shape_positions(child_shapes, "102k tok").is_empty(),
            "selected child Token usage sums 100k input + 2k output"
        );
        assert!(
            !text_shape_positions(child_shapes, "224k tok").is_empty(),
            "selected child's Tree usage aggregates the whole root tree"
        );
        assert!(
            !text_shape_positions(child_shapes, "100k / 1.0M (10%)").is_empty(),
            "selected large child's Inspector Context usage uses 1M window"
        );
    }

    #[test]
    fn mission_control_usage_falls_back_to_parent_subagent_settled_events() {
        let mut fixture = route_tree_fixture();
        // Replace one child's loaded log with an empty event list while its parent timeline
        // retains a settled card carrying exact usage; Tree usage must not drop to zero for it.
        let settled_usage = UsageStats {
            input_tokens: 7_000,
            output_tokens: 2_500,
            reasoning_tokens: None,
            cached_input_tokens: None,
        };
        let ts = jiff::Timestamp::from_second(900).unwrap();
        let parent_events = fixture
            .app
            .session(fixture.root_id)
            .map(|s| s.raw_events().to_vec());
        if let Some(mut parent_events) = parent_events {
            let next_seq = parent_events
                .last()
                .map_or(100, |env| env.seq.0.saturating_add(1));
            parent_events.push(EventEnvelope::new(
                Seq(next_seq),
                ts,
                SessionEvent::SubagentSpawned {
                    child_session_id: fixture.small_id,
                    lineage: fixture
                        .app
                        .sessions
                        .iter()
                        .find(|i| i.session_id == fixture.small_id)
                        .and_then(|i| i.lineage.clone())
                        .unwrap(),
                    provider: harutal_core::ids::ProviderId::try_new("mock").unwrap(),
                    model: harutal_core::ids::ModelId::try_new("small").unwrap(),
                    reasoning: None,
                    seed: harutal_core::subagent::SubagentSeed::Fresh,
                    context_ref: None,
                    permission_mode: None,
                },
            ));
            parent_events.push(EventEnvelope::new(
                Seq(next_seq.saturating_add(1)),
                ts,
                SessionEvent::SubagentSettled {
                    child_session_id: fixture.small_id,
                    name: fixture
                        .app
                        .sessions
                        .iter()
                        .find(|i| i.session_id == fixture.small_id)
                        .and_then(|i| i.lineage.as_ref().map(|l| l.name.clone()))
                        .unwrap(),
                    status: SubagentStatus::Completed,
                    usage: settled_usage,
                    duration: Duration::from_secs(2),
                    diff_summary: None,
                    data_ref: None,
                },
            ));
            if let Some(root_item) = fixture
                .app
                .sessions
                .iter()
                .find(|i| i.session_id == fixture.root_id)
            {
                let workspace = root_item.workspace.clone();
                fixture.app.upsert_session(SessionViewModel::from_events(
                    fixture.root_id,
                    workspace,
                    &parent_events,
                ));
            }
        }
        if let Some(small_item) = fixture
            .app
            .sessions
            .iter()
            .find(|i| i.session_id == fixture.small_id)
            .cloned()
        {
            fixture.app.upsert_session(SessionViewModel::from_events(
                fixture.small_id,
                small_item.workspace,
                &[],
            ));
        }
        let tree = root_tree_total_usage(&fixture.app, fixture.root_id);
        // Root 21k + large 102k + small fallback (7k + 2.5k = 9.5k) = 132.5k.
        assert_eq!(tree.input_tokens, 20_000 + 100_000 + 7_000);
        assert_eq!(tree.output_tokens, 1_000 + 2_000 + 2_500);
    }

    #[test]
    fn session_total_usage_includes_sealed_usage_after_rollover() {
        let fixture = route_tree_fixture();
        let sealed = UsageStats {
            input_tokens: 4_000,
            output_tokens: 500,
            reasoning_tokens: None,
            cached_input_tokens: None,
        };
        let active_event = EventEnvelope::new(
            Seq(10),
            jiff::Timestamp::from_second(1000).unwrap(),
            SessionEvent::Usage {
                request_id: harutal_core::ids::RequestId::from_u128(10),
                attempt: std::num::NonZeroU32::MIN,
                input_tokens: 1_000,
                output_tokens: 200,
                reasoning_tokens: None,
                cached_input_tokens: None,
            },
        );
        let view = SessionViewModel::from_events(
            fixture.root_id,
            PathBuf::from("/workspace"),
            &[active_event],
        )
        .with_sealed_usage(sealed);
        let total = session_total_usage(&view);
        assert_eq!(total.input_tokens, 5_000);
        assert_eq!(total.output_tokens, 700);
    }

    #[test]
    fn inspector_renders_token_usage_for_unloaded_child_with_settled_fallback() {
        let mut fixture = route_tree_fixture();
        let settled_usage = UsageStats {
            input_tokens: 7_000,
            output_tokens: 2_500,
            reasoning_tokens: None,
            cached_input_tokens: None,
        };
        let ts = jiff::Timestamp::from_second(900).unwrap();
        let small_item = fixture
            .app
            .sessions
            .iter()
            .find(|i| i.session_id == fixture.small_id)
            .cloned()
            .unwrap();
        let mut parent_events = fixture
            .app
            .session(fixture.root_id)
            .unwrap()
            .raw_events()
            .to_vec();
        let next_seq = parent_events.last().map_or(100, |e| e.seq.0 + 1);
        parent_events.push(EventEnvelope::new(
            Seq(next_seq),
            ts,
            SessionEvent::SubagentSpawned {
                child_session_id: fixture.small_id,
                lineage: small_item.lineage.clone().unwrap(),
                provider: harutal_core::ids::ProviderId::try_new("mock").unwrap(),
                model: harutal_core::ids::ModelId::try_new("small").unwrap(),
                reasoning: None,
                seed: harutal_core::subagent::SubagentSeed::Fresh,
                context_ref: None,
                permission_mode: None,
            },
        ));
        parent_events.push(EventEnvelope::new(
            Seq(next_seq + 1),
            ts,
            SessionEvent::SubagentSettled {
                child_session_id: fixture.small_id,
                name: small_item.lineage.clone().unwrap().name,
                status: SubagentStatus::Completed,
                usage: settled_usage,
                duration: Duration::from_secs(2),
                diff_summary: None,
                data_ref: None,
            },
        ));
        fixture.app.upsert_session(SessionViewModel::from_events(
            fixture.root_id,
            PathBuf::from("/workspace"),
            &parent_events,
        ));
        fixture.app.evict_session_view_for_test(fixture.small_id);
        assert!(fixture.app.session(fixture.small_id).is_none());
        fixture.app.select_session(fixture.small_id);

        let mut harness = mission_harness(fixture.app, 1440.0, 900.0);
        for _ in 0..3 {
            harness.step();
        }
        let shapes = &harness.output().shapes;
        assert!(
            harness.query_by_label("Token usage").is_some(),
            "expected unloaded child inspector to render Token usage"
        );
        assert!(
            !text_shape_positions(shapes, "9.5k tok").is_empty(),
            "expected settled fallback token count (9.5k tok) in inspector"
        );
    }
}
