//! Composer bottom-bar Skill Suggestion popover and shared suggestion editor (ADR 0013/0023).
//!
//! Used both in the non-modal anchored popover opened from the composer footer pill and in the
//! Skills Browser's **Pending** tab so validation, ADR 0023 normalized collision checks, cited
//! block previews, and handoff launch controls stay identical in both places.

use std::collections::BTreeMap;

use egui::{CornerRadius, Margin, Order, Rect, RichText, ScrollArea, Sense, Stroke, Ui};
use egui_phosphor::regular as icon;
use harutal_core::ids::{BlockId, SkillSuggestionId};
use harutal_core::skills::{
    PendingSkillSuggestion, RecalledBlockExcerpt, SKILL_DESCRIPTION_MAX_CHARS, SkillName,
    SkillScope, SkillSummary, SkillsCatalogView, normalize_skill_collision_key,
};

use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, phosphor_family};

/// Maximum individual block chips rendered before folding the tail into a summary chip.
const MAX_BLOCK_CHIPS: usize = 24;

/// Shared editable state for reviewing one pending skill suggestion.
#[derive(Debug, Default, Clone)]
pub struct SuggestionEditorState {
    /// Currently selected pending suggestion ID.
    pub selected_id: Option<SkillSuggestionId>,
    /// Editable draft skill name.
    pub draft_name: String,
    /// Editable draft routing description.
    pub draft_description: String,
    /// Whether `draft_name` or `draft_description` differs from the persisted record.
    pub dirty: bool,
    /// Currently previewed cited block ID.
    pub selected_block: Option<BlockId>,
    /// Host-fetched redacted block excerpts keyed by `(suggestion_id, block_id)`.
    pub preview_cache: BTreeMap<(SkillSuggestionId, BlockId), RecalledBlockExcerpt>,
    /// Block preview currently in flight on the host runtime.
    pub preview_loading: Option<(SkillSuggestionId, BlockId)>,
    /// Last block preview error, if any.
    pub preview_error: Option<String>,
    /// Non-empty when a reject/update/launch RPC is currently in flight.
    pub busy_action: Option<String>,
    /// Last validation or host error shown inline.
    pub error: Option<String>,
}

impl SuggestionEditorState {
    /// Loads `suggestion` into the editor draft fields when switching selections or initializing.
    pub fn sync_selection(&mut self, suggestions: &[PendingSkillSuggestion]) {
        let valid_current = self
            .selected_id
            .and_then(|id| suggestions.iter().find(|s| s.id == id));
        if let Some(current) = valid_current {
            if !self.dirty && self.draft_name.is_empty() && self.draft_description.is_empty() {
                self.draft_name = current.name.to_string();
                self.draft_description = current.description.to_string();
            }
            return;
        }
        if let Some(first) = suggestions.first() {
            self.select(first);
        } else {
            self.selected_id = None;
            self.draft_name.clear();
            self.draft_description.clear();
            self.dirty = false;
            self.selected_block = None;
            self.preview_error = None;
            self.error = None;
        }
    }

    /// Selects a specific pending suggestion and resets the draft fields to its persisted values.
    pub fn select(&mut self, suggestion: &PendingSkillSuggestion) {
        self.selected_id = Some(suggestion.id);
        self.draft_name = suggestion.name.to_string();
        self.draft_description = suggestion.description.to_string();
        self.dirty = false;
        self.selected_block = None;
        self.preview_error = None;
        self.error = None;
    }

    /// Updates cached state when a persisted suggestion is returned by `skills.suggestion_update`.
    pub fn apply_updated(&mut self, suggestion: &PendingSkillSuggestion) {
        if self.selected_id == Some(suggestion.id) {
            self.draft_name = suggestion.name.to_string();
            self.draft_description = suggestion.description.to_string();
            self.dirty = false;
            self.error = None;
        }
    }
}

/// UI state for the composer bottom-bar Skill Suggestion anchored popover.
#[derive(Debug, Default, Clone)]
pub struct SuggestionPopoverState {
    /// Whether the anchored popover is currently open.
    pub open: bool,
    /// Last rendered screen rect of the composer footer suggestion pill.
    pub anchor_rect: Option<Rect>,
    /// Shared suggestion editor state.
    pub editor: SuggestionEditorState,
}

/// Actions emitted by the suggestion popover or Skills Browser Pending tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuggestionAction {
    /// Close the anchored popover.
    Close,
    /// Switch to another pending suggestion.
    SelectSuggestion(SkillSuggestionId),
    /// Fetch and display a redacted excerpt of a cited block.
    PreviewBlock {
        /// Suggestion owning the cited block.
        id: SkillSuggestionId,
        /// Cited block identifier.
        block_id: BlockId,
    },
    /// Reject and remove a pending suggestion (recorded in the approval ledger).
    Reject(SkillSuggestionId),
    /// Persist edits (if dirty) and launch a visible handoff session targeting `scope`.
    LaunchHandoff {
        /// Suggestion identifier.
        id: SkillSuggestionId,
        /// Validated approved skill name.
        name: SkillName,
        /// Validated approved description.
        description: String,
        /// Whether edits must be persisted via `skills_suggestion_update` before launching.
        dirty: bool,
        /// Target native skill store.
        scope: SkillScope,
    },
}

/// Returns every loaded skill whose normalized name collides with `draft_name` (ADR 0023).
#[must_use]
pub fn find_normalized_collisions<'a>(
    draft_name: &str,
    catalog: Option<&'a SkillsCatalogView>,
) -> Vec<&'a SkillSummary> {
    let key = normalize_skill_collision_key(draft_name);
    if key.is_empty() {
        return Vec::new();
    }
    let Some(catalog) = catalog else {
        return Vec::new();
    };
    catalog
        .skills
        .iter()
        .filter(|skill| normalize_skill_collision_key(skill.name.as_ref()) == key)
        .collect()
}

/// Expands a suggestion's inclusive block ranges into a capped ordered list of block IDs.
fn expand_block_chips(suggestion: &PendingSkillSuggestion) -> (Vec<BlockId>, usize) {
    let mut ids = Vec::new();
    let mut overflow = 0usize;
    for range in &suggestion.blocks {
        let mut current = range.from.as_u64();
        let end = range.to.as_u64();
        while current <= end {
            if ids.len() < MAX_BLOCK_CHIPS {
                ids.push(BlockId::new(current));
            } else {
                overflow = overflow.saturating_add(1);
            }
            if current == u64::MAX {
                break;
            }
            current += 1;
        }
    }
    (ids, overflow)
}

/// Renders the non-modal anchored popover above the composer footer pill.
pub fn show_suggestion_popover(
    ctx: &egui::Context,
    theme: &HarutalTheme,
    viewport_rect: Rect,
    state: &mut SuggestionPopoverState,
    suggestions: &[PendingSkillSuggestion],
    catalog: Option<&SkillsCatalogView>,
    has_workspace: bool,
) -> Vec<SuggestionAction> {
    let mut actions = Vec::new();
    if suggestions.is_empty() {
        state.open = false;
        return actions;
    }
    state.editor.sync_selection(suggestions);

    let width = 520.0_f32.min((viewport_rect.width() - 24.0).max(280.0));
    let max_h = (viewport_rect.height() - 120.0).clamp(260.0, 560.0);
    let (pivot, pos) = if let Some(anchor) = state.anchor_rect {
        let x = anchor.left().clamp(
            viewport_rect.left() + 12.0,
            (viewport_rect.right() - width - 12.0).max(viewport_rect.left() + 12.0),
        );
        // Float strictly above the anchor (which is pinned to the top edge of the composer panel).
        let y = (anchor.top() - 6.0).max(viewport_rect.top() + 80.0);
        (egui::Align2::LEFT_BOTTOM, egui::pos2(x, y))
    } else {
        (
            egui::Align2::CENTER_BOTTOM,
            egui::pos2(
                viewport_rect.center().x,
                (viewport_rect.bottom() - 96.0).max(viewport_rect.top() + 80.0),
            ),
        )
    };

    egui::Area::new(egui::Id::unique("harutal_skill_suggestion_popover"))
        .order(Order::Foreground)
        .fade_in(false)
        .pivot(pivot)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme.view_bg)
                .stroke(Stroke::new(1.0, theme.border_strong))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX + 2))
                .inner_margin(Margin::ZERO)
                .show(ui, |ui| {
                    ui.set_width(width);
                    ui.set_max_height(max_h);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        // Header.
                        egui::Frame::new()
                            .fill(theme.view_alt)
                            .inner_margin(Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.label(
                                        RichText::new(icon::SPARKLE)
                                            .family(phosphor_family())
                                            .size(13.0)
                                            .color(theme.accent),
                                    );
                                    ui.label(
                                        RichText::new("Skill suggestion").strong().color(theme.fg),
                                    );
                                    if suggestions.len() > 1 {
                                        theme.paint_pill(
                                            ui,
                                            &format!("{} pending", suggestions.len()),
                                            theme.accent,
                                            theme.accent_soft,
                                            theme.accent,
                                        );
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    theme
                                                        .quiet_button(
                                                            "Close skill suggestion",
                                                            false,
                                                        )
                                                        .icon_only(icon::X)
                                                        .with_accessible_label(
                                                            "Close skill suggestion",
                                                        )
                                                        .min_size(egui::vec2(22.0, 22.0)),
                                                )
                                                .clicked()
                                            {
                                                actions.push(SuggestionAction::Close);
                                            }
                                        },
                                    );
                                });
                            });
                        paint_hline(ui, theme.hairline);

                        // Multi-suggestion tab strip.
                        if suggestions.len() > 1 {
                            ScrollArea::horizontal()
                                .id_salt("harutal_suggestion_tabs")
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    egui::Frame::new()
                                        .fill(theme.win_alt)
                                        .inner_margin(Margin::symmetric(8, 4))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                for item in suggestions {
                                                    let active =
                                                        state.editor.selected_id == Some(item.id);
                                                    if ui
                                                        .add(
                                                            theme
                                                                .quiet_button(
                                                                    item.name.to_string(),
                                                                    active,
                                                                )
                                                                .min_size(egui::vec2(0.0, 22.0)),
                                                        )
                                                        .clicked()
                                                    {
                                                        state.editor.select(item);
                                                        actions.push(
                                                            SuggestionAction::SelectSuggestion(
                                                                item.id,
                                                            ),
                                                        );
                                                    }
                                                }
                                            });
                                        });
                                });
                            paint_hline(ui, theme.hairline);
                        }

                        ScrollArea::vertical()
                            .id_salt("harutal_suggestion_popover_body")
                            .max_height((max_h - 60.0).max(160.0))
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                egui::Frame::new()
                                    .inner_margin(Margin::symmetric(12, 10))
                                    .show(ui, |ui| {
                                        if let Some(active) = state
                                            .editor
                                            .selected_id
                                            .and_then(|id| suggestions.iter().find(|s| s.id == id))
                                            .or_else(|| suggestions.first())
                                        {
                                            show_suggestion_editor_body(
                                                ui,
                                                theme,
                                                &mut state.editor,
                                                active,
                                                catalog,
                                                has_workspace,
                                                &mut actions,
                                            );
                                        }
                                    });
                            });
                    });
                });
        });

    actions
}

/// Renders the shared suggestion editor body (used by both the composer popover and Pending tab).
pub fn show_suggestion_editor_body(
    ui: &mut Ui,
    theme: &HarutalTheme,
    editor: &mut SuggestionEditorState,
    suggestion: &PendingSkillSuggestion,
    catalog: Option<&SkillsCatalogView>,
    has_workspace: bool,
    actions: &mut Vec<SuggestionAction>,
) {
    ui.spacing_mut().item_spacing.y = 8.0;

    // Name input + live validation.
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.label(RichText::new("Name").small().strong().color(theme.fg_sec));
        let name_resp = ui.add(
            egui::TextEdit::singleline(&mut editor.draft_name)
                .id_salt(("suggestion_name", suggestion.id))
                .desired_width(ui.available_width())
                .hint_text("kebab-case-skill-name")
                .margin(Margin::symmetric(8, 5)),
        );
        if name_resp.changed() {
            editor.dirty = true;
            editor.error = None;
        }
    });
    let parsed_name = SkillName::try_new(editor.draft_name.trim().to_owned());
    let name_valid = parsed_name.is_ok();
    if !name_valid {
        ui.label(
            RichText::new(
                "Use 1–64 lowercase letters, numbers, and single hyphens (for example, release-check).",
            )
            .small()
            .color(theme.danger),
        );
    }

    // Normalized collision warning (non-blocking yellow banner).
    let collisions = find_normalized_collisions(&editor.draft_name, catalog);
    if !collisions.is_empty() || suggestion.collision_note.is_some() {
        egui::Frame::new()
            .fill(theme.warn_soft)
            .stroke(Stroke::new(1.0, theme.warn_border))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(icon::WARNING)
                            .family(phosphor_family())
                            .small()
                            .color(theme.warn),
                    );
                    ui.label(
                        RichText::new("Similar skill name already exists")
                            .small()
                            .strong()
                            .color(theme.warn),
                    );
                });
                let detail = if !collisions.is_empty() {
                    let names: Vec<String> = collisions
                        .iter()
                        .map(|skill| {
                            format!(
                                "{} ({})",
                                skill.name,
                                crate::skills_browser::friendly_origin_label(skill.origin)
                            )
                        })
                        .collect();
                    if names.len() == 1 {
                        format!(
                            "This name matches an existing skill: {}. If you replace it, Harutal will save the previous version in Trash.",
                            names.join(", ")
                        )
                    } else {
                        format!(
                            "This name matches existing skills: {}. If you replace one, Harutal will save the previous version in Trash.",
                            names.join(", ")
                        )
                    }
                } else {
                    suggestion
                        .collision_note
                        .clone()
                        .unwrap_or_default()
                };
                ui.add(
                    egui::Label::new(RichText::new(detail).small().color(theme.fg_sec)).wrap(),
                );
            });
    }

    // Description input + N / 1024 counter.
    let desc_chars = editor.draft_description.trim().chars().count();
    let desc_valid = desc_chars >= 1 && desc_chars <= SKILL_DESCRIPTION_MAX_CHARS;
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Description")
                    .small()
                    .strong()
                    .color(theme.fg_sec),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("{desc_chars} / {SKILL_DESCRIPTION_MAX_CHARS}"))
                        .monospace()
                        .small()
                        .color(if desc_valid {
                            theme.fg_muted
                        } else {
                            theme.danger
                        }),
                );
            });
        });
        let desc_resp = ui.add(
            egui::TextEdit::multiline(&mut editor.draft_description)
                .id_salt(("suggestion_desc", suggestion.id))
                .desired_width(ui.available_width())
                .desired_rows(3)
                .hint_text("Describe when Harutal should use this skill")
                .margin(Margin::symmetric(8, 5)),
        );
        if desc_resp.changed() {
            editor.dirty = true;
            editor.error = None;
        }
        if !desc_valid {
            ui.label(
                RichText::new(format!(
                    "Please enter a description between 1 and {SKILL_DESCRIPTION_MAX_CHARS} characters."
                ))
                .small()
                .color(theme.danger),
            );
        }
    });

    // Cited blocks chips + recalled preview well.
    let (block_chips, overflow) = expand_block_chips(suggestion);
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.label(
            RichText::new("Referenced parts of this session (click to preview)")
                .small()
                .strong()
                .color(theme.fg_sec),
        );
        if block_chips.is_empty() {
            ui.label(
                RichText::new("No session excerpts referenced.")
                    .small()
                    .color(theme.fg_muted),
            );
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                for block_id in block_chips {
                    let active = editor.selected_block == Some(block_id);
                    if ui
                        .add(
                            theme
                                .quiet_button(block_id.to_string(), active)
                                .min_size(egui::vec2(0.0, 22.0)),
                        )
                        .clicked()
                    {
                        editor.selected_block = Some(block_id);
                        editor.preview_error = None;
                        actions.push(SuggestionAction::PreviewBlock {
                            id: suggestion.id,
                            block_id,
                        });
                    }
                }
                if overflow > 0 {
                    theme.paint_pill(
                        ui,
                        &format!("+{overflow} more"),
                        theme.fg_muted,
                        theme.code_bg,
                        theme.hairline,
                    );
                }
            });
        }
        if let Some(block_id) = editor.selected_block {
            let key = (suggestion.id, block_id);
            egui::Frame::new()
                .fill(theme.code_bg)
                .stroke(Stroke::new(1.0, theme.hairline))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    if let Some(excerpt) = editor.preview_cache.get(&key) {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                RichText::new(block_id.to_string())
                                    .monospace()
                                    .small()
                                    .strong()
                                    .color(theme.fg),
                            );
                            theme.paint_pill(
                                ui,
                                &format!("{} chars", excerpt.total_chars),
                                theme.fg_muted,
                                theme.win_alt,
                                theme.hairline,
                            );
                            if excerpt.truncated {
                                theme.paint_pill(
                                    ui,
                                    "truncated",
                                    theme.warn,
                                    theme.warn_soft,
                                    theme.warn_border,
                                );
                            }
                            if excerpt.redacted {
                                theme.paint_pill(
                                    ui,
                                    "redacted",
                                    theme.pos,
                                    theme.pos_soft,
                                    theme.pos,
                                );
                            }
                        });
                        ui.add_space(3.0);
                        ScrollArea::vertical()
                            .id_salt(("suggestion_preview", suggestion.id, block_id))
                            .max_height(150.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&excerpt.text)
                                            .monospace()
                                            .small()
                                            .color(theme.fg_sec),
                                    )
                                    .selectable(true)
                                    .wrap(),
                                );
                            });
                    } else if editor.preview_loading == Some(key) {
                        ui.label(
                            RichText::new(format!("Loading preview for {block_id}…"))
                                .small()
                                .color(theme.fg_muted),
                        );
                    } else if let Some(err) = &editor.preview_error {
                        ui.label(RichText::new(err).small().color(theme.danger));
                    }
                });
        }
    });

    if let Some(error) = &editor.error {
        ui.add(egui::Label::new(RichText::new(error).small().color(theme.danger)).wrap());
    }
    if let Some(busy) = &editor.busy_action {
        ui.label(RichText::new(busy).small().color(theme.fg_muted));
    }

    // Footer action row: Reject | Launch as Project Skill | Launch as Global Skill.
    let workspace_trusted = catalog.is_some_and(|c| c.workspace_trusted);
    let can_launch_base = name_valid && desc_valid && editor.busy_action.is_none();
    let can_launch_project = can_launch_base && has_workspace && workspace_trusted;
    let project_disabled_reason = if !has_workspace {
        "Open a workspace first to create a project skill."
    } else if !workspace_trusted {
        "Trust this workspace in Skills → Project skills before creating a project skill."
    } else {
        "Start a new session to draft this skill in .agents/skills."
    };

    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
        if ui
            .add_enabled(
                editor.busy_action.is_none(),
                theme.danger_outline_button("Reject"),
            )
            .clicked()
        {
            actions.push(SuggestionAction::Reject(suggestion.id));
        }
        let project_btn = ui.add_enabled(
            can_launch_project,
            theme.secondary_button("Launch as Project Skill"),
        );
        if project_btn.clicked()
            && let Ok(valid_name) = &parsed_name
        {
            actions.push(SuggestionAction::LaunchHandoff {
                id: suggestion.id,
                name: valid_name.clone(),
                description: editor.draft_description.trim().to_owned(),
                dirty: editor.dirty,
                scope: SkillScope::Project,
            });
        }
        if !can_launch_project {
            let _tip = project_btn.on_disabled_hover_text(project_disabled_reason);
        } else {
            let _tip = project_btn.on_hover_text(project_disabled_reason);
        }
        let global_btn = ui.add_enabled(
            can_launch_base,
            theme.primary_button("Launch as Global Skill"),
        );
        if global_btn.clicked()
            && let Ok(valid_name) = &parsed_name
        {
            actions.push(SuggestionAction::LaunchHandoff {
                id: suggestion.id,
                name: valid_name.clone(),
                description: editor.draft_description.trim().to_owned(),
                dirty: editor.dirty,
                scope: SkillScope::Global,
            });
        }
        let _tip = global_btn
            .on_hover_text("Start a new session to draft this skill in your global skills folder.");
    });
}

fn paint_hline(ui: &mut Ui, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, Stroke::new(1.0, color));
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use harutal_core::ids::{BlockRange, MillisTimestamp, Seq, SessionId};
    use harutal_core::skills::{SkillDescription, SkillOrigin, SkillStatus};
    use jiff::Timestamp;

    use super::*;

    fn sample_suggestion(name: &str) -> PendingSkillSuggestion {
        PendingSkillSuggestion {
            id: SkillSuggestionId::from_u128(11),
            source_session_id: SessionId::from_u128(12),
            snapshot_seq: Seq(9),
            name: SkillName::try_new(name.to_owned()).unwrap(),
            description: SkillDescription::try_new("Use when running release checks.".to_owned())
                .unwrap(),
            blocks: vec![BlockRange {
                from: BlockId::new(2),
                to: BlockId::new(3),
            }],
            created_at: MillisTimestamp::new(Timestamp::from_second(1_000).unwrap()),
            updated_at: MillisTimestamp::new(Timestamp::from_second(1_000).unwrap()),
            collision_note: None,
        }
    }

    fn sample_catalog(trusted: bool) -> SkillsCatalogView {
        SkillsCatalogView {
            workspace: Some(PathBuf::from("/ws")),
            workspace_trusted: trusted,
            skills: vec![SkillSummary {
                name: SkillName::try_new("release-check".to_owned()).unwrap(),
                description: SkillDescription::try_new("Existing release checklist.".to_owned())
                    .unwrap(),
                scope: SkillScope::Global,
                origin: SkillOrigin::NativeGlobal,
                status: SkillStatus::Enabled,
                rank: 300,
                path: PathBuf::from("/skills/release-check"),
                read_only: false,
                model_invocable: true,
                user_invocable: true,
                lint_findings: Vec::new(),
                scan_findings: Vec::new(),
            }],
            collisions: Vec::new(),
        }
    }

    #[test]
    fn normalized_collision_detects_underscore_and_case_variants() {
        let catalog = sample_catalog(false);
        assert_eq!(
            find_normalized_collisions("Release_Check", Some(&catalog)).len(),
            1
        );
        assert!(find_normalized_collisions("other-skill", Some(&catalog)).is_empty());
    }

    #[test]
    fn popover_shows_collision_warning_and_gates_untrusted_project_launch() {
        let suggestion = sample_suggestion("release-check");
        let catalog = sample_catalog(false);
        let mut state = SuggestionPopoverState {
            open: true,
            ..SuggestionPopoverState::default()
        };
        state.editor.select(&suggestion);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(960.0, 640.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui,
                 st: &mut (
                    SuggestionPopoverState,
                    Vec<PendingSkillSuggestion>,
                    SkillsCatalogView,
                    Vec<SuggestionAction>,
                )| {
                    let theme = HarutalTheme::breeze_dark();
                    theme.apply_to_ctx(ui.ctx());
                    let rect = ui.ctx().content_rect();
                    st.3 = show_suggestion_popover(
                        ui.ctx(),
                        &theme,
                        rect,
                        &mut st.0,
                        &st.1,
                        Some(&st.2),
                        true,
                    );
                },
                (state, vec![suggestion.clone()], catalog, Vec::new()),
            );
        harness.step();
        assert!(
            harness
                .query_by_label_contains("Similar skill name already exists")
                .is_some()
        );
        assert!(harness.query_by_label_contains("block 2").is_some());

        harness.get_by_label("block 2").click();
        harness.step();
        assert!(harness.state().3.contains(&SuggestionAction::PreviewBlock {
            id: suggestion.id,
            block_id: BlockId::new(2),
        }));
        harness.step();
        harness.step();

        harness.get_by_label("Reject").click();
        harness.step();
        assert!(
            harness
                .state()
                .3
                .contains(&SuggestionAction::Reject(suggestion.id))
        );
    }
}
