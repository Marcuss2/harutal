//! Collapsible right Inspector drawer (`Changes` | `Context` | `Log`) (`UI-03`, `UI-04`).
//!
//! Displays session-scoped file diffs, exact provider context usage (including loaded `AGENTS.md`
//! instructions and the block summary table), and filterable read-only raw `events.jsonl` records.

use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::sync::Arc;

use egui::epaint::CornerRadius;
use egui::{Color32, Margin, Pos2, Rect, RichText, ScrollArea, Sense, Stroke, Ui};
use egui_extras::{Column, TableBuilder};
use egui_phosphor::regular as icon;
use harutal_core::events::{EventEnvelope, SessionEvent, ToolOutcome, ToolResultPayload};
use harutal_core::ids::{BlockId, TurnId};
use harutal_core::tools::{HostToolCall, HostToolOutput};
use harutal_store::projection::UiTimelineItem;

use crate::context_meter::{
    ContextMeterModel, FullCompactionState, cache_usage_text, format_count, percent_text,
};
use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, TOP_BAR_HEIGHT, highlight_code_job};
use crate::paradox_tooltip::{ParadoxTooltipState, TipId};
use crate::view_model::SessionViewModel;

/// Active tab inside the right Inspector drawer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectorTab {
    /// Aggregated files created or edited during the active session with unified diffs.
    #[default]
    Changes,
    /// Exact provider usage, `AGENTS.md` instructions, Full compaction button, and block table.
    Context,
    /// Filterable verbatim read-only `events.jsonl` viewer.
    Log,
}

/// Filter category for the Inspector `Log` tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RawEventFilter {
    /// Every recorded event.
    #[default]
    All,
    /// `tool/*` and `program/*` events.
    Tools,
    /// `compaction/*` events.
    Compaction,
    /// Errors, retries, diagnostics, and chain resets.
    Diagnostics,
}

impl RawEventFilter {
    const ALL: [Self; 4] = [Self::All, Self::Tools, Self::Compaction, Self::Diagnostics];

    const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Tools => "Tools",
            Self::Compaction => "Compaction",
            Self::Diagnostics => "Diagnostics",
        }
    }

    fn matches(self, event_type: &str) -> bool {
        match self {
            Self::All => true,
            Self::Tools => event_type.starts_with("tool/") || event_type.starts_with("program/"),
            Self::Compaction => event_type.starts_with("compaction/"),
            Self::Diagnostics => {
                event_type.starts_with("diagnostic")
                    || event_type.contains("failed")
                    || event_type.contains("retry")
                    || event_type.contains("reset")
                    || event_type.contains("error")
            }
        }
    }
}

/// Action emitted by the Inspector drawer back to the app shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorAction {
    /// Close the Inspector drawer.
    Close,
    /// Trigger idle host complete compaction.
    RequestFullCompaction,
    /// Cancel an active compaction.
    StopCompaction,
}

/// Scope of the `Changes` inspector tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChangeScope {
    /// Changes made during the latest/active turn.
    #[default]
    Turn,
    /// Every change made during the session.
    Session,
}

/// Persistent UI state for the right Inspector drawer.
#[derive(Debug, Default)]
pub struct InspectorState {
    /// Selected Inspector tab.
    pub tab: InspectorTab,
    /// Currently selected file path in the `Changes` tab.
    pub selected_file: Option<String>,
    /// Scope used by the `Changes` tab.
    pub change_scope: ChangeScope,
    /// Active event filter in the `Log` tab.
    pub raw_filter: RawEventFilter,
}

/// One block's recorded edit diff for a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChangeBlock {
    /// Block identifier of the edit, when known.
    pub block_id: Option<BlockId>,
    /// Turn containing the edit, when known.
    pub turn_id: Option<TurnId>,
    /// Added lines in this block's edit(s).
    pub added: u32,
    /// Removed lines in this block's edit(s).
    pub removed: u32,
    /// Unified diff recorded for this block's edit(s).
    pub diff: String,
}

/// Aggregated diff summary for one file modified during the active session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFileChange {
    /// Path relative to workspace (or verbatim tool argument).
    pub path: String,
    /// Short display basename.
    pub basename: String,
    /// Total added lines across edits in this session.
    pub added: u32,
    /// Total removed lines across edits in this session.
    pub removed: u32,
    /// Latest recorded unified diff for this file.
    pub diff: String,
    /// Block identifier of the most recent edit, when known.
    pub block_id: Option<BlockId>,
    /// Recorded edits grouped by block, in timeline order.
    pub blocks: Vec<FileChangeBlock>,
}

fn push_block_change(blocks: &mut Vec<FileChangeBlock>, block: FileChangeBlock) {
    if let Some(last) = blocks.last_mut()
        && last.block_id == block.block_id
        && last.turn_id == block.turn_id
    {
        last.added = last.added.saturating_add(block.added);
        last.removed = last.removed.saturating_add(block.removed);
        if !block.diff.is_empty() {
            if !last.diff.is_empty() && !last.diff.ends_with('\n') {
                last.diff.push('\n');
            }
            last.diff.push_str(&block.diff);
        }
    } else {
        blocks.push(block);
    }
}

fn edit_turn_map(session: &SessionViewModel) -> BTreeMap<harutal_core::ids::Seq, TurnId> {
    let mut map = BTreeMap::new();
    let mut current_turn = None;
    for envelope in session.raw_events() {
        match &envelope.event {
            SessionEvent::TurnStart { turn_id } | SessionEvent::UserMessage { turn_id, .. } => {
                current_turn = Some(*turn_id);
            }
            SessionEvent::TurnEnd { .. } => current_turn = None,
            _ => {}
        }
        if let Some(turn_id) = current_turn {
            map.insert(envelope.seq, turn_id);
        }
    }
    map
}

fn latest_turn_id(session: &SessionViewModel) -> Option<TurnId> {
    session
        .raw_events()
        .iter()
        .rev()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::TurnStart { turn_id } | SessionEvent::UserMessage { turn_id, .. } => {
                Some(*turn_id)
            }
            _ => None,
        })
}

/// Collects every file created or edited in `session`'s committed timeline projection.
#[must_use]
pub fn collect_session_file_changes(session: &SessionViewModel) -> Vec<SessionFileChange> {
    collect_session_file_changes_for_workspace(session, None)
}

/// Collects every file created or edited in `session`, normalizing workspace-relative paths
/// and disambiguating duplicate basenames cleanly.
#[must_use]
pub fn collect_session_file_changes_for_workspace(
    session: &SessionViewModel,
    workspace: Option<&std::path::Path>,
) -> Vec<SessionFileChange> {
    let turn_map = edit_turn_map(session);
    let mut by_path: BTreeMap<String, SessionFileChange> = BTreeMap::new();
    for item in session.timeline() {
        let UiTimelineItem::HostTool {
            seq,
            block_id,
            call,
            result,
            ..
        } = item
        else {
            continue;
        };
        let (raw_path, diff) = match call {
            HostToolCall::FsEdit(args) => {
                let diff = result.as_ref().and_then(|res| match &res.outcome {
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(out))) => {
                        Some(out.diff.clone())
                    }
                    _ => None,
                });
                (args.path.clone(), diff)
            }
            HostToolCall::FsWrite(args) => {
                let diff = result.as_ref().and_then(|res| match &res.outcome {
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsWrite(out))) => {
                        out.diff.clone()
                    }
                    _ => None,
                });
                (args.path.clone(), diff)
            }
            _ => continue,
        };
        let path = normalize_change_path(&raw_path, workspace);
        let diff_text = diff.unwrap_or_default();
        let (added, removed) = count_diff_lines(&diff_text);
        let basename = std::path::Path::new(&path)
            .file_name()
            .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned());
        let turn_id = turn_map.get(seq).copied();
        let block_change = FileChangeBlock {
            block_id: *block_id,
            turn_id,
            added,
            removed,
            diff: diff_text.clone(),
        };
        by_path
            .entry(path.clone())
            .and_modify(|existing| {
                existing.added = existing.added.saturating_add(added);
                existing.removed = existing.removed.saturating_add(removed);
                if !diff_text.is_empty() {
                    existing.diff = diff_text.clone();
                }
                if block_id.is_some() {
                    existing.block_id = *block_id;
                }
                push_block_change(&mut existing.blocks, block_change.clone());
            })
            .or_insert_with(|| SessionFileChange {
                path,
                basename,
                added,
                removed,
                diff: diff_text,
                block_id: *block_id,
                blocks: vec![block_change],
            });
    }
    let mut changes: Vec<SessionFileChange> = by_path.into_values().collect();
    // Disambiguate duplicate basenames (`actor.rs` in two crates -> `src/actor.rs` or `crate/.../actor.rs`).
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for change in &changes {
        *counts.entry(change.basename.clone()).or_default() += 1;
    }
    for change in &mut changes {
        if counts.get(&change.basename).copied().unwrap_or(0) > 1 {
            let parts: Vec<&str> = change.path.split('/').collect();
            if parts.len() >= 2 {
                let parent = parts[parts.len() - 2];
                let grand = parts.get(parts.len().wrapping_sub(3)).copied();
                change.basename = match grand {
                    Some(g) if parent == "src" || parent == "tests" => {
                        format!("{g}/{parent}/{}", change.basename)
                    }
                    _ => format!("{parent}/{}", change.basename),
                };
            }
        }
    }
    changes
}

fn normalize_change_path(raw: &str, workspace: Option<&std::path::Path>) -> String {
    let raw_trimmed = raw.trim();
    let trimmed = raw_trimmed.strip_prefix("./").unwrap_or(raw_trimmed);
    if let Some(ws) = workspace
        && let Ok(rel) = std::path::Path::new(trimmed).strip_prefix(ws)
    {
        return rel.to_string_lossy().into_owned();
    }
    trimmed.to_owned()
}

/// Renders the complete right Inspector drawer (`Changes` | `Context` | `Log`).
pub fn show_inspector(
    ui: &mut Ui,
    state: &mut InspectorState,
    theme: &HarutalTheme,
    session: &SessionViewModel,
    meter: Option<&ContextMeterModel>,
    changes: &[SessionFileChange],
    tooltips: &mut ParadoxTooltipState,
) -> Option<InspectorAction> {
    let mut action = None;

    // Top 44 px full-height underline tab bar (hairline sits flush at y = 44 px, matching Sidebar & Top bar;
    // painted first so active tab's 2.5 px accent underline sits cleanly on top of the seam).
    let header_top = ui.cursor().top();
    let header_x = ui.max_rect().x_range();
    ui.painter().hline(
        header_x,
        header_top + TOP_BAR_HEIGHT - 0.5,
        Stroke::new(1.0, theme.hairline),
    );
    egui::Frame::new()
        .fill(theme.win_alt)
        .inner_margin(Margin::symmetric(8, 0))
        .show(ui, |ui| {
            // Repaint hairline inside frame rect after frame fill, before tabs paint their underlines.
            let bar_rect = Rect::from_min_size(
                egui::pos2(header_x.min, header_top),
                egui::vec2(header_x.span(), TOP_BAR_HEIGHT),
            );
            ui.painter().hline(
                bar_rect.x_range(),
                bar_rect.bottom() - 0.5,
                Stroke::new(1.0, theme.hairline),
            );
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), TOP_BAR_HEIGHT),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    for (tab, label) in [
                        (InspectorTab::Changes, "Changes"),
                        (InspectorTab::Context, "Context"),
                        (InspectorTab::Log, "Log"),
                    ] {
                        if theme.tab_button(ui, label, state.tab == tab).clicked() {
                            state.tab = tab;
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
                        if ui
                            .add(
                                theme
                                    .quiet_button("×", false)
                                    .icon_only(icon::X)
                                    .min_size(egui::vec2(26.0, 26.0)),
                            )
                            .on_hover_text("Close inspector")
                            .clicked()
                        {
                            action = Some(InspectorAction::Close);
                        }
                    });
                },
            );
        });

    ScrollArea::vertical()
        .id_salt(("harutal_inspector_body", session.session_id))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::new()
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 10.0;
                    match state.tab {
                        InspectorTab::Changes => {
                            render_changes_tab(ui, state, theme, session, changes);
                        }
                        InspectorTab::Context => {
                            if let Some(act) =
                                render_context_tab(ui, theme, session, meter, tooltips)
                            {
                                action = Some(act);
                            }
                        }
                        InspectorTab::Log => {
                            render_log_tab(ui, state, theme, session);
                        }
                    }
                });
        });

    action
}

struct ScopedFileChange<'a> {
    change: &'a SessionFileChange,
    blocks: Vec<&'a FileChangeBlock>,
    added: u32,
    removed: u32,
}

fn scoped_file_changes(
    changes: &[SessionFileChange],
    scope: ChangeScope,
    turn_id: Option<TurnId>,
) -> Vec<ScopedFileChange<'_>> {
    changes
        .iter()
        .filter_map(|change| {
            let blocks: Vec<&FileChangeBlock> = change
                .blocks
                .iter()
                .filter(|block| match scope {
                    ChangeScope::Session => true,
                    ChangeScope::Turn => {
                        turn_id.is_some_and(|turn_id| block.turn_id == Some(turn_id))
                    }
                })
                .collect();
            if blocks.is_empty() {
                return None;
            }
            let added = blocks.iter().map(|block| block.added).sum();
            let removed = blocks.iter().map(|block| block.removed).sum();
            Some(ScopedFileChange {
                change,
                blocks,
                added,
                removed,
            })
        })
        .collect()
}

fn render_changes_tab(
    ui: &mut Ui,
    state: &mut InspectorState,
    theme: &HarutalTheme,
    session: &SessionViewModel,
    changes: &[SessionFileChange],
) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Diff scope").small().color(theme.fg_muted));
        if ui
            .add(theme.quiet_button("This turn", state.change_scope == ChangeScope::Turn))
            .on_hover_text("Changes made during the latest or active turn")
            .clicked()
        {
            state.change_scope = ChangeScope::Turn;
        }
        if ui
            .add(theme.quiet_button("Whole session", state.change_scope == ChangeScope::Session))
            .on_hover_text("Every recorded edit in this session")
            .clicked()
        {
            state.change_scope = ChangeScope::Session;
        }
    });

    if changes.is_empty() {
        ui.label(
            RichText::new("No modified files in this session yet.")
                .small()
                .color(theme.fg_muted),
        );
        return;
    }

    let turn_id = latest_turn_id(session);
    let scoped = scoped_file_changes(changes, state.change_scope, turn_id);
    if scoped.is_empty() {
        let message = match state.change_scope {
            ChangeScope::Turn => "No modified files in this turn yet.",
            ChangeScope::Session => "No modified files in this session yet.",
        };
        ui.label(RichText::new(message).small().color(theme.fg_muted));
        return;
    }

    let total_add: u32 = scoped.iter().map(|c| c.added).sum();
    let total_del: u32 = scoped.iter().map(|c| c.removed).sum();
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("Modified files ({})", scoped.len()))
                .small()
                .color(theme.fg_muted),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(format!("-{total_del}"))
                    .monospace()
                    .small()
                    .color(theme.danger),
            );
            ui.label(
                RichText::new(format!("+{total_add}"))
                    .monospace()
                    .small()
                    .color(theme.pos),
            );
        });
    });

    if state
        .selected_file
        .as_deref()
        .is_none_or(|sel| !scoped.iter().any(|c| c.change.path == sel))
    {
        state.selected_file = scoped.first().map(|c| c.change.path.clone());
    }

    // Virtualized modified-files table (`egui_extras::TableBuilder`), capped at 216 px so the
    // unified diff stays immediately visible and scrolling remains O(visible) on 100+ files.
    let file_row_h = (theme.body_px() + 10.0).max(24.0);
    let mut next_selected: Option<String> = None;
    TableBuilder::new(ui)
        .id_salt("harutal_inspector_changes_list")
        .striped(false)
        .sense(Sense::click())
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .min_scrolled_height(0.0)
        .max_scroll_height(216.0)
        .auto_shrink([false, true])
        .column(Column::remainder().clip(true))
        .column(Column::exact(46.0))
        .column(Column::exact(46.0))
        .body(|body| {
            body.rows(file_row_h, scoped.len(), |mut row| {
                let file = &scoped[row.index()];
                let selected = state.selected_file.as_deref() == Some(file.change.path.as_str());
                row.set_selected(selected);
                let mut cell_clicked = false;
                row.col(|ui| {
                    let resp = ui
                        .add(
                            egui::Label::new(
                                RichText::new(&file.change.basename)
                                    .monospace()
                                    .color(if selected { theme.fg } else { theme.fg_sec }),
                            )
                            .sense(Sense::click())
                            .truncate(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if resp.clicked() {
                        cell_clicked = true;
                    }
                });
                row.col(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("+{}", file.added))
                                .monospace()
                                .small()
                                .color(theme.pos),
                        );
                    });
                });
                row.col(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("-{}", file.removed))
                                .monospace()
                                .small()
                                .color(theme.danger),
                        );
                    });
                });
                if row
                    .response()
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                    || cell_clicked
                {
                    next_selected = Some(file.change.path.clone());
                }
            });
        });
    if let Some(path) = next_selected {
        state.selected_file = Some(path);
    }

    if let Some(current) = state
        .selected_file
        .as_deref()
        .and_then(|sel| scoped.iter().find(|c| c.change.path == sel))
    {
        ui.add_space(4.0);
        paint_divider(ui, theme.hairline);
        ui.horizontal(|ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(&current.change.path)
                        .monospace()
                        .small()
                        .color(theme.fg_sec),
                )
                .truncate(),
            );
        });
        for (index, block) in current.blocks.iter().enumerate() {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if let Some(block_id) = block.block_id {
                    let response = ui
                        .add(
                            egui::Label::new(
                                RichText::new(block_id.to_string())
                                    .monospace()
                                    .small()
                                    .color(theme.fg_muted),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Copy block id");
                    if response.clicked() {
                        ui.ctx().copy_text(block_id.to_string());
                    }
                } else {
                    ui.label(
                        RichText::new("current block")
                            .monospace()
                            .small()
                            .color(theme.fg_muted),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("-{}", block.removed))
                            .monospace()
                            .small()
                            .color(theme.danger),
                    );
                    ui.label(
                        RichText::new(format!("+{}", block.added))
                            .monospace()
                            .small()
                            .color(theme.pos),
                    );
                });
            });
            render_non_wrapping_diff(
                ui,
                ("insp-diff", current.change.path.as_str(), index),
                &block.diff,
                theme,
                360.0,
            );
        }
    }
}

pub(crate) fn render_context_tab(
    ui: &mut Ui,
    theme: &HarutalTheme,
    session: &SessionViewModel,
    meter: Option<&ContextMeterModel>,
    tooltips: &mut ParadoxTooltipState,
) -> Option<InspectorAction> {
    let mut action = None;

    if let Some(model) = meter {
        let pct_label = percent_text(&model.stats);
        let w = model.stats.context_window.get();
        let e = model.stats.effective_input_tokens;
        let bar_data = ContextBarData {
            context_window: w,
            effective_input_tokens: e,
            last_input_tokens: model.stats.last_input_tokens,
            last_cached_input_tokens: model.stats.last_cached_input_tokens,
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new("Context usage").small().color(theme.fg_muted));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(&pct_label)
                        .monospace()
                        .strong()
                        .color(theme.accent),
                );
            });
        });

        paint_context_bar(
            ui,
            ui.available_width(),
            6.0,
            bar_data,
            &model.policy,
            theme,
        );

        kv_row(
            ui,
            theme,
            "Input / Window W",
            &format!(
                "{} / {}",
                model
                    .stats
                    .last_input_tokens
                    .map_or_else(|| "—".to_owned(), format_count),
                format_count(w)
            ),
            theme.fg,
        );

        let live_avail = match model.stats.last_input_tokens {
            Some(inp) => format!(
                "{} / {}",
                format_count(e.saturating_sub(inp)),
                format_count(e)
            ),
            None => format_count(e),
        };
        kv_row(
            ui,
            theme,
            "Live context available",
            &live_avail,
            theme.fg_sec,
        );

        let cached_val = match (
            model.stats.last_input_tokens,
            model.stats.last_cached_input_tokens,
        ) {
            (Some(inp), Some(cached)) if inp > 0 => format!(
                "{} ({})",
                format_count(cached.min(inp)),
                crate::context_meter::cache_hit_percent_text(
                    &harutal_core::compaction::CacheUsage {
                        input_tokens: inp,
                        cached_input_tokens: cached.min(inp),
                        requests: 1,
                    }
                )
                .unwrap_or_else(|| "—".to_owned())
            ),
            (_, Some(cached)) => format_count(cached),
            _ => "—".to_owned(),
        };
        kv_row(ui, theme, "Cached prefix", &cached_val, theme.pos);
        kv_row(
            ui,
            theme,
            "Session cache rate",
            &cache_usage_text(&model.stats.session_cache),
            theme.pos,
        );
        kv_row(
            ui,
            theme,
            "Since compaction",
            &cache_usage_text(&model.stats.since_compaction_cache),
            theme.pos,
        );
        kv_row(
            ui,
            theme,
            "Summaries",
            &format!(
                "{} ({} chars)",
                model.stats.summaries.count,
                format_count(model.stats.summaries.chars)
            ),
            theme.fg,
        );

        // Workspace AGENTS.md instructions (moved here from top bar per finalized design).
        let inst_text = match session.instructions() {
            Some(inst) if !inst.files.is_empty() => {
                let names = inst
                    .files
                    .iter()
                    .map(|p| {
                        p.file_name().map_or_else(
                            || p.display().to_string(),
                            |n| n.to_string_lossy().into_owned(),
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "{names} ({} chars)",
                    format_count(inst.text.chars().count() as u64)
                )
            }
            _ => "none loaded".to_owned(),
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new("Instructions").small().color(theme.fg_muted));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let resp = ui.add(
                    egui::Label::new(
                        RichText::new(&inst_text)
                            .monospace()
                            .small()
                            .color(theme.fg),
                    )
                    .sense(Sense::hover())
                    .truncate(),
                );
                tooltips.register_trigger(&resp, TipId::AgentsMd);
            });
        });

        for warning in model.warning_texts() {
            ui.add(egui::Label::new(RichText::new(warning).small().color(theme.warn)).wrap());
        }

        ui.add_space(4.0);
        ui.with_layout(
            egui::Layout::top_down_justified(egui::Align::Center),
            |ui| match &model.full_compaction {
                FullCompactionState::InProgress => {
                    if ui
                        .add(
                            theme
                                .danger_button("Stop compaction")
                                .min_size(egui::vec2(ui.available_width(), 28.0)),
                        )
                        .clicked()
                    {
                        action = Some(InspectorAction::StopCompaction);
                    }
                }
                FullCompactionState::Idle | FullCompactionState::Finished(_) => {
                    let label = if model.idle {
                        "Run full compaction"
                    } else {
                        "Run full compaction (idle only)"
                    };
                    if ui
                        .add_enabled(
                            model.idle,
                            theme
                                .secondary_button(label)
                                .min_size(egui::vec2(ui.available_width(), 28.0)),
                        )
                        .clicked()
                    {
                        action = Some(InspectorAction::RequestFullCompaction);
                    }
                    if let FullCompactionState::Finished(outcome) = &model.full_compaction {
                        ui.add(
                            egui::Label::new(
                                RichText::new(outcome.message())
                                    .small()
                                    .color(theme.fg_muted),
                            )
                            .wrap(),
                        );
                    }
                }
            },
        );
        paint_divider(ui, theme.hairline);
    }

    // Virtualized sticky-header block summary table (`egui_extras::TableBuilder`, O(visible)).
    if session.block_summaries.is_empty() {
        ui.label(
            RichText::new("No completed blocks yet.")
                .small()
                .color(theme.fg_muted),
        );
    } else {
        let row_h = (theme.meta_px() + 9.0).max(20.0);
        let entries: Vec<_> = session.block_summaries.iter().collect();
        TableBuilder::new(ui)
            .id_salt(("harutal_inspector_block_table", session.session_id))
            .striped(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .min_scrolled_height(0.0)
            .max_scroll_height(360.0)
            .auto_shrink([false, true])
            .column(Column::exact(62.0))
            .column(Column::exact(52.0))
            .column(Column::remainder().clip(true))
            .header(row_h, |mut header| {
                header.col(|ui| {
                    ui.label(RichText::new("Block").small().color(theme.fg_muted));
                });
                header.col(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("Chars").small().color(theme.fg_muted));
                    });
                });
                header.col(|ui| {
                    ui.label(RichText::new("Summary").small().color(theme.fg_muted));
                });
            })
            .body(|body| {
                body.rows(row_h, entries.len(), |mut row| {
                    let (block_id, summary) = entries[row.index()];
                    row.col(|ui| {
                        let label = block_id.to_string();
                        let block_btn = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(&label).monospace().small().color(theme.fg),
                                )
                                .sense(Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if block_btn.hovered() {
                            ui.painter().rect_filled(
                                block_btn.rect.expand2(egui::vec2(3.0, 1.0)),
                                f32::from(CORNER_RADIUS_PX),
                                theme.hover_surface,
                            );
                            let font = egui::FontId::monospace(theme.meta_px());
                            let galley =
                                ui.painter()
                                    .layout_no_wrap(label.clone(), font, theme.accent);
                            ui.painter()
                                .galley(block_btn.rect.min, galley, theme.accent);
                        }
                        if block_btn.clicked() {
                            ui.ctx().copy_text(label.clone());
                        }
                        block_btn.on_hover_text(format!("Click to copy {label}"));
                    });
                    row.col(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(format_compact_chars(summary.chars))
                                    .monospace()
                                    .small()
                                    .color(theme.fg_sec),
                            );
                        });
                    });
                    row.col(|ui| {
                        let preview = if summary.preview.is_empty() {
                            format!("{} tools", summary.tools.values().sum::<u32>())
                        } else {
                            summary.preview.clone()
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(preview)
                                    .monospace()
                                    .small()
                                    .color(theme.fg_muted),
                            )
                            .truncate(),
                        );
                    });
                });
            });
    }

    action
}

pub(crate) fn render_log_tab(
    ui: &mut Ui,
    state: &mut InspectorState,
    theme: &HarutalTheme,
    session: &SessionViewModel,
) {
    let events = session.raw_events();
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("events.jsonl")
                .monospace()
                .small()
                .color(theme.fg_sec),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{} lines", format_count(events.len() as u64)))
                    .small()
                    .color(theme.fg_muted),
            );
        });
    });

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for filter in RawEventFilter::ALL {
            if ui
                .add(theme.quiet_button(filter.label(), state.raw_filter == filter))
                .clicked()
            {
                state.raw_filter = filter;
            }
        }
    });

    if events.is_empty() {
        ui.label(
            RichText::new("No recorded events yet.")
                .small()
                .color(theme.fg_muted),
        );
        return;
    }

    // Show newest 120 matching events first for crisp responsiveness on long logs.
    let mut shown = 0usize;
    for envelope in events.iter().rev() {
        let kind = envelope.event.event_type();
        if !state.raw_filter.matches(kind) {
            continue;
        }
        render_raw_event_card(ui, envelope, theme);
        shown += 1;
        if shown >= 120 {
            ui.label(
                RichText::new("Showing newest 120 matching events.")
                    .small()
                    .color(theme.fg_muted),
            );
            break;
        }
    }
    if shown == 0 {
        ui.label(
            RichText::new("No events match this filter.")
                .small()
                .color(theme.fg_muted),
        );
    }
}

fn render_raw_event_card(ui: &mut Ui, envelope: &EventEnvelope, theme: &HarutalTheme) {
    let header = format!("{}  {}", envelope.seq.0, envelope.event.event_type());
    egui::CollapsingHeader::new(RichText::new(header).monospace().small().color(theme.fg))
        .id_salt(("insp-raw-ev", envelope.seq.0))
        .default_open(false)
        .show(ui, |ui| {
            let pretty = serde_json::to_string_pretty(envelope)
                .unwrap_or_else(|err| format!("<unavailable: {err}>"));
            egui::Frame::new()
                .fill(theme.code_bg)
                .stroke(Stroke::new(1.0, theme.hairline))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    ScrollArea::both()
                        .id_salt(("insp-raw-json", envelope.seq.0))
                        .max_height(180.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            let job = highlight_code_job(ui, theme, &pretty, "json");
                            ui.add(egui::Label::new(job).selectable(true).extend());
                        });
                });
            if ui
                .add(theme.quiet_button("Copy JSON", false).with_icon(icon::COPY))
                .clicked()
            {
                ui.ctx().copy_text(pretty);
            }
        });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffLineKind {
    Meta,
    Added,
    Removed,
    Context,
}

struct CachedDiffLine {
    text: String,
    kind: DiffLineKind,
}

struct CachedDiff {
    len: usize,
    hash: u64,
    max_chars: usize,
    lines: Vec<CachedDiffLine>,
}

fn cached_diff_lines(ctx: &egui::Context, cache_key: egui::Id, diff: &str) -> Arc<CachedDiff> {
    let mut hasher = DefaultHasher::new();
    diff.len().hash(&mut hasher);
    // Hash head + tail + full content so collisions never occur and cache lookups stay fast.
    diff.hash(&mut hasher);
    let hash = hasher.finish();
    let store_id = cache_key.with("harutal_cached_diff");
    if let Some(cached) = ctx.data(|data| data.get_temp::<Arc<CachedDiff>>(store_id))
        && cached.len == diff.len()
        && cached.hash == hash
    {
        return cached;
    }
    let mut max_chars = 0usize;
    let lines: Vec<CachedDiffLine> = diff
        .lines()
        .map(|line| {
            let chars = line.chars().count();
            if chars > max_chars {
                max_chars = chars;
            }
            let kind =
                if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
                    DiffLineKind::Meta
                } else if line.starts_with('+') {
                    DiffLineKind::Added
                } else if line.starts_with('-') {
                    DiffLineKind::Removed
                } else {
                    DiffLineKind::Context
                };
            CachedDiffLine {
                text: line.to_owned(),
                kind,
            }
        })
        .collect();
    let built = Arc::new(CachedDiff {
        len: diff.len(),
        hash,
        max_chars,
        lines,
    });
    ctx.data_mut(|data| data.insert_temp(store_id, Arc::clone(&built)));
    built
}

/// Renders a virtualized, horizontal-scroll, non-wrapping unified diff well (`white-space: pre`
/// equivalent) with full-width pre-blended line backgrounds (`O(visible)` text layouts per frame).
pub fn render_non_wrapping_diff(
    ui: &mut Ui,
    id_salt: impl egui::AsIdSalt + Copy,
    diff: &str,
    theme: &HarutalTheme,
    max_height: f32,
) {
    let add_bg = theme.diff_add_bg();
    let del_bg = theme.diff_del_bg();
    egui::Frame::new()
        .fill(theme.code_bg)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(0, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if diff.is_empty() {
                egui::Frame::NONE
                    .inner_margin(Margin::symmetric(10, 2))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("(no diff recorded)")
                                .small()
                                .color(theme.fg_muted),
                        );
                    });
                return;
            }
            let min_stripe_w = ui.available_width().max(1.0);
            let font = egui::FontId::monospace(theme.meta_px().max(11.0));
            let cache_id = ui.make_persistent_id(id_salt);
            let cached = cached_diff_lines(ui.ctx(), cache_id, diff);
            // Measure monospace glyph advance once (1 layout call instead of O(N) line layouts).
            let sample = ui
                .painter()
                .layout_no_wrap("MMMMMMMM".to_owned(), font.clone(), theme.fg);
            let char_w = (sample.size().x / 8.0).max(6.0);
            let line_h = sample.size().y.max(14.0) + 2.0;
            let max_text_w = (cached.max_chars as f32) * char_w;
            let needs_hscroll = max_text_w + 24.0 > min_stripe_w;
            let needs_vscroll = (cached.lines.len() as f32) * line_h > max_height;
            let row_w = if needs_hscroll {
                (max_text_w + 24.0).max(min_stripe_w)
            } else {
                min_stripe_w
            };

            let paint_slice = |ui: &mut Ui, range: std::ops::Range<usize>| {
                ui.set_min_width(row_w);
                ui.spacing_mut().item_spacing.y = 0.0;
                for line in &cached.lines[range] {
                    let (fg, bg) = match line.kind {
                        DiffLineKind::Meta => (theme.fg_muted, None),
                        DiffLineKind::Added => (theme.pos, Some(add_bg)),
                        DiffLineKind::Removed => (theme.danger, Some(del_bg)),
                        DiffLineKind::Context => (theme.fg_sec, None),
                    };
                    let row_top = ui.cursor().min;
                    if let Some(bg_color) = bg {
                        let stripe = Rect::from_min_size(row_top, egui::vec2(row_w, line_h));
                        ui.painter().rect_filled(stripe, 0.0, bg_color);
                    }
                    ui.allocate_ui_with_layout(
                        egui::vec2(row_w, line_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add_space(10.0);
                            let rich = RichText::new(&line.text).font(font.clone()).color(fg);
                            ui.add(egui::Label::new(rich).selectable(true).extend());
                        },
                    );
                }
            };

            if needs_hscroll || needs_vscroll {
                ScrollArea::new([needs_hscroll, needs_vscroll])
                    .id_salt(id_salt)
                    .max_height(max_height)
                    .auto_shrink([false, true])
                    .show_rows(ui, line_h, cached.lines.len(), |ui, row_range| {
                        paint_slice(ui, row_range);
                    });
            } else {
                paint_slice(ui, 0..cached.lines.len());
            }
        });
}

/// Exact token measurements painted onto a native-window (`W`) context bar.
#[derive(Debug, Clone, Copy)]
pub struct ContextBarData {
    /// Total model native context window `W`.
    pub context_window: u64,
    /// Live available input budget `E = max(0, W - O - B)`.
    pub effective_input_tokens: u64,
    /// Exact provider-reported input tokens, if measured.
    pub last_input_tokens: Option<u64>,
    /// Exact provider-reported cached input tokens, if measured.
    pub last_cached_input_tokens: Option<u64>,
}

/// Paints the calibrated native-window (`W`) context bar with exact cached (green), uncached
/// (accent/warn/danger), output+margin reserve `(O + B)` band, and compaction threshold ticks.
pub fn paint_context_bar(
    ui: &mut Ui,
    width: f32,
    height: f32,
    bar: ContextBarData,
    policy: &harutal_core::compaction::CompactionPolicy,
    theme: &HarutalTheme,
) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width.max(32.0), height), Sense::hover());
    paint_context_bar_in_rect(ui.painter(), rect, bar, policy, theme);
    response
}

/// Paints the calibrated native-window (`W`) context bar directly into `rect`.
pub fn paint_context_bar_in_rect(
    painter: &egui::Painter,
    rect: Rect,
    bar: ContextBarData,
    policy: &harutal_core::compaction::CompactionPolicy,
    theme: &HarutalTheme,
) {
    let radius = (rect.height() * 0.35).clamp(1.0, 3.0);
    painter.rect_filled(rect, radius, theme.code_bg);

    let window = bar.context_window.max(1);
    let e = bar.effective_input_tokens.min(window);
    let thresholds = policy.thresholds.tier_thresholds(window, e);

    // Subtle right-end reserve band for output limit O + safety margin B (`E .. W`).
    if e < window {
        let e_frac = (e as f64 / window as f64).clamp(0.0, 1.0) as f32;
        let reserve_left = rect.left() + rect.width() * e_frac;
        let reserve_rect = Rect::from_min_max(Pos2::new(reserve_left, rect.top()), rect.max);
        let reserve_fill =
            Color32::from_rgba_unmultiplied(theme.fg.r(), theme.fg.g(), theme.fg.b(), 28);
        painter.rect_filled(reserve_rect, radius, reserve_fill);
        let reserve_edge =
            Color32::from_rgba_unmultiplied(theme.fg.r(), theme.fg.g(), theme.fg.b(), 72);
        painter.line_segment(
            [
                Pos2::new(reserve_left, rect.top()),
                Pos2::new(reserve_left, rect.bottom()),
            ],
            Stroke::new(1.0, reserve_edge),
        );
    }

    if let Some(tokens) = bar.last_input_tokens
        && tokens > 0
    {
        let total_frac = (tokens as f64 / window as f64).clamp(0.0, 1.0) as f32;
        let total_w = (rect.width() * total_frac).max(0.0);
        let uncached_color = if tokens >= thresholds.complete {
            theme.danger
        } else if tokens >= thresholds.hard_push {
            theme.warn
        } else {
            theme.accent
        };

        let cached = bar.last_cached_input_tokens.unwrap_or(0).min(tokens);
        if cached > 0 {
            let cached_frac = (cached as f64 / window as f64).clamp(0.0, 1.0) as f32;
            let cached_w = (rect.width() * cached_frac).min(total_w);
            if cached_w > 0.5 {
                painter.rect_filled(
                    Rect::from_min_size(rect.min, egui::vec2(cached_w, rect.height())),
                    radius,
                    theme.pos,
                );
            }
            let uncached_w = (total_w - cached_w).max(0.0);
            if uncached_w > 0.5 {
                painter.rect_filled(
                    Rect::from_min_size(
                        Pos2::new(rect.left() + cached_w, rect.top()),
                        egui::vec2(uncached_w, rect.height()),
                    ),
                    radius,
                    uncached_color,
                );
            }
        } else if total_w > 0.5 {
            painter.rect_filled(
                Rect::from_min_size(rect.min, egui::vec2(total_w, rect.height())),
                radius,
                uncached_color,
            );
        }
    }

    let tick_color = Color32::from_rgba_unmultiplied(theme.fg.r(), theme.fg.g(), theme.fg.b(), 95);
    for tier in [
        thresholds.reminder,
        thresholds.hard_push,
        thresholds.enforce,
        thresholds.complete,
    ] {
        let frac = (tier as f64 / window as f64).clamp(0.0, 1.0) as f32;
        let x = rect.left() + rect.width() * frac;
        painter.line_segment(
            [Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())],
            Stroke::new(1.0, tick_color),
        );
    }
}

/// Paints the calibrated compaction threshold bar against a 1M preview window (legacy helper).
pub fn paint_threshold_bar(
    ui: &mut Ui,
    width: f32,
    height: f32,
    fill_fraction: f32,
    policy: &harutal_core::compaction::CompactionPolicy,
    theme: &HarutalTheme,
) -> egui::Response {
    let window = harutal_core::compaction::CONTEXT_WINDOW_BASELINE;
    let tokens = if fill_fraction > 0.0 {
        Some((f64::from(fill_fraction.clamp(0.0, 1.0)) * window as f64).round() as u64)
    } else {
        None
    };
    paint_context_bar(
        ui,
        width,
        height,
        ContextBarData {
            context_window: window,
            effective_input_tokens: window,
            last_input_tokens: tokens,
            last_cached_input_tokens: None,
        },
        policy,
        theme,
    )
}

fn kv_row(ui: &mut Ui, theme: &HarutalTheme, label: &str, value: &str, val_color: Color32) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).small().color(theme.fg_muted));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(value).monospace().small().color(val_color));
        });
    });
}

fn paint_divider(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment(
        [
            Pos2::new(rect.left(), rect.center().y),
            Pos2::new(rect.right(), rect.center().y),
        ],
        Stroke::new(1.0, color),
    );
}

fn count_diff_lines(diff: &str) -> (u32, u32) {
    let mut added = 0_u32;
    let mut removed = 0_u32;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added = added.saturating_add(1);
        } else if line.starts_with('-') {
            removed = removed.saturating_add(1);
        }
    }
    (added, removed)
}

fn format_compact_chars(chars: u64) -> String {
    if chars >= 1_000_000 {
        format!("{:.1}M", chars as f64 / 1_000_000.0)
    } else if chars >= 1_000 {
        format!("{:.1}k", chars as f64 / 1_000.0)
    } else {
        chars.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use harutal_core::events::{SessionEvent, ToolCallPayload};
    use harutal_core::ids::{CallId, Seq, SessionId, Sha256Digest, StepId, TurnId};
    use harutal_core::tools::{FsEditArgs, FsEditOutput};

    use super::*;

    #[test]
    fn collects_and_aggregates_session_file_changes() {
        let session_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
        let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 0));
        let step_id = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 3, 0));
        let ts = jiff::Timestamp::from_second(1_800_000_000).unwrap();
        let parent = CallId::try_new("call_prog".to_owned()).unwrap();
        let call = CallId::try_new("call_edit".to_owned()).unwrap();
        let events = vec![
            EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id }),
            EventEnvelope::new(
                Seq(1),
                ts,
                SessionEvent::ToolCall {
                    turn_id,
                    step_id,
                    call_id: call.clone(),
                    payload: ToolCallPayload::HostTool {
                        parent_call_id: parent,
                        call: HostToolCall::FsEdit(FsEditArgs {
                            path: "crates/harutal-app/src/app.rs".to_owned(),
                            old_string: Some("old".to_owned()),
                            new_string: Some("new1\nnew2".to_owned()),
                            replace_all: Some(false),
                            edits: None,
                            expected_sha256: None,
                        }),
                    },
                },
            ),
            EventEnvelope::new(
                Seq(2),
                ts,
                SessionEvent::ToolResult {
                    call_id: call,
                    duration: Duration::from_millis(5),
                    outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                        FsEditOutput {
                            replacements: 1,
                            diff: "@@ -1,1 +1,2 @@\n-old\n+new1\n+new2\n".to_owned(),
                            first_changed_line: Some(1),
                            sha256: Sha256Digest::from_bytes(b"new1\nnew2"),
                        },
                    ))),
                },
            ),
        ];
        let view = SessionViewModel::from_events(session_id, PathBuf::from("/work"), &events);
        let changes = collect_session_file_changes(&view);
        assert_eq!(changes.len(), 1, "should aggregate one edited file");
        assert_eq!(changes[0].basename, "app.rs", "basename matches file");
        assert_eq!(changes[0].added, 2, "two added lines counted");
        assert_eq!(changes[0].removed, 1, "one removed line counted");
    }

    #[test]
    fn changes_support_turn_scope_and_per_block_diffs() {
        let session_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
        let turn1 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 0));
        let turn2 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 1));
        let step_id = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 3, 0));
        let ts = jiff::Timestamp::from_second(1_800_000_000).unwrap();
        let parent = CallId::try_new("call_prog".to_owned()).unwrap();
        let call1 = CallId::try_new("call_edit_1".to_owned()).unwrap();
        let call2 = CallId::try_new("call_edit_2".to_owned()).unwrap();
        let edit_call = |call_id: CallId, turn_id: TurnId| SessionEvent::ToolCall {
            turn_id,
            step_id,
            call_id,
            payload: ToolCallPayload::HostTool {
                parent_call_id: parent.clone(),
                call: HostToolCall::FsEdit(FsEditArgs {
                    path: "src/lib.rs".to_owned(),
                    old_string: Some("old".to_owned()),
                    new_string: Some("new".to_owned()),
                    replace_all: Some(false),
                    edits: None,
                    expected_sha256: None,
                }),
            },
        };
        let edit_result = |call_id: CallId, diff: &str| SessionEvent::ToolResult {
            call_id,
            duration: Duration::from_millis(5),
            outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                FsEditOutput {
                    replacements: 1,
                    diff: diff.to_owned(),
                    first_changed_line: Some(1),
                    sha256: Sha256Digest::from_bytes(diff.as_bytes()),
                },
            ))),
        };
        let block_completed =
            |block_id: BlockId, first: u64, last: u64| SessionEvent::BlockCompleted {
                block_id,
                first_seq: Seq(first),
                last_seq: Seq(last),
                chars: 10,
                tool_results: 1,
                tools: std::collections::BTreeMap::new(),
                preview: "edited".to_owned(),
            };
        let events = vec![
            EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id: turn1 }),
            EventEnvelope::new(Seq(1), ts, edit_call(call1.clone(), turn1)),
            EventEnvelope::new(Seq(2), ts, edit_result(call1, "@@ -1 +1 @@\n-old\n+new1\n")),
            EventEnvelope::new(Seq(3), ts, block_completed(BlockId(0), 1, 2)),
            EventEnvelope::new(Seq(4), ts, SessionEvent::TurnStart { turn_id: turn2 }),
            EventEnvelope::new(Seq(5), ts, edit_call(call2.clone(), turn2)),
            EventEnvelope::new(
                Seq(6),
                ts,
                edit_result(call2, "@@ -1 +1 @@\n-new1\n+new2\n+extra\n"),
            ),
            EventEnvelope::new(Seq(7), ts, block_completed(BlockId(1), 5, 6)),
        ];
        let view = SessionViewModel::from_events(session_id, PathBuf::from("/work"), &events);
        let changes = collect_session_file_changes(&view);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].blocks.len(), 2, "one diff entry per block");
        assert_eq!(changes[0].blocks[0].block_id, Some(BlockId(0)));
        assert_eq!(changes[0].blocks[0].turn_id, Some(turn1));
        assert_eq!(changes[0].blocks[1].block_id, Some(BlockId(1)));
        assert_eq!(changes[0].blocks[1].turn_id, Some(turn2));
        assert_eq!(changes[0].added, 3);
        assert_eq!(changes[0].removed, 2);

        let session_scope = scoped_file_changes(&changes, ChangeScope::Session, Some(turn2));
        assert_eq!(session_scope.len(), 1);
        assert_eq!(session_scope[0].blocks.len(), 2);
        assert_eq!(session_scope[0].added, 3);
        assert_eq!(session_scope[0].removed, 2);

        let turn_scope = scoped_file_changes(&changes, ChangeScope::Turn, Some(turn2));
        assert_eq!(turn_scope.len(), 1);
        assert_eq!(turn_scope[0].blocks.len(), 1);
        assert_eq!(turn_scope[0].blocks[0].block_id, Some(BlockId(1)));
        assert_eq!(turn_scope[0].added, 2);
        assert_eq!(turn_scope[0].removed, 1);
    }
}
