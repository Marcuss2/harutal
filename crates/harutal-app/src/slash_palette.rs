//! Universal composer slash palette for skills and built-in commands.
//!
//! Decoupled from `composer.rs` so new slash item providers can plug in through
//! [`SlashItemCategory`] and [`SlashItem`]. Supports searching both names and descriptions
//! with deterministic match ranking, accent-colored match highlights, centered description
//! snippets, keyboard navigation, and click-to-insert/run semantics.

use std::collections::BTreeSet;

use egui::text::{LayoutJob, TextFormat};
use egui::{CornerRadius, Margin, Order, Rect, RichText, ScrollArea, Sense, Stroke};
use egui_phosphor::regular as icon;
use harutal_core::skills::{SkillStatus, SkillsCatalogView};

use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, phosphor_family};

/// Category grouping items inside the universal slash palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SlashItemCategory {
    /// User-invocable skills from the active catalog.
    Skills,
    /// Immediate built-in workspace commands (draft-start only).
    Commands,
}

impl SlashItemCategory {
    /// Returns the section header shown when browsing an empty `/` query.
    #[must_use]
    pub const fn heading(self) -> &'static str {
        match self {
            Self::Skills => "Skills",
            Self::Commands => "Commands",
        }
    }
}

/// Immediate built-in command triggered from a leading `/` token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlashBuiltinCommand {
    /// Run complete compaction on the active session.
    Compact,
    /// Create and select a new session in the active workspace.
    NewSession,
    /// Open the Skills browser screen.
    OpenSkills,
    /// Open the Settings screen.
    OpenSettings,
    /// Open the Warnings drawer.
    OpenWarnings,
}

/// Action taken when the user accepts a slash palette row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashItemAction {
    /// Replace `/query` with `/{token} ` and keep focus in the composer.
    InsertToken {
        /// Skill or token name inserted after `/`.
        token: String,
    },
    /// Clear the `/query` token and run a built-in workspace command.
    RunCommand(SlashBuiltinCommand),
}

/// One searchable entry offered by the composer slash palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashItem {
    /// Stable identifier unique across categories.
    pub id: String,
    /// Logical group owning this entry.
    pub category: SlashItemCategory,
    /// Primary token name (without the leading `/`).
    pub name: String,
    /// Short single-line description used for display and search.
    pub description: String,
    /// Marks skills that the user can invoke manually even when model invocation is disabled.
    pub user_only: bool,
    /// Phosphor icon glyph representing the entry category/action.
    pub icon: &'static str,
    /// Action executed when accepted via Enter, Tab, or click.
    pub action: SlashItemAction,
}

/// Active `/query` token detected directly before the composer text cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashTrigger {
    /// Unicode character index of the triggering `/`.
    pub slash_char: usize,
    /// Unicode character index of the cursor at detection time.
    pub cursor_char: usize,
    /// Byte offset of the triggering `/` inside the draft string.
    pub slash_byte: usize,
    /// Byte offset of the cursor inside the draft string.
    pub cursor_byte: usize,
    /// Substring between `/` and the cursor.
    pub query: String,
    /// `true` when only whitespace precedes the triggering `/`.
    pub at_draft_start: bool,
}

/// Ranked search result with character-index highlights for rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashMatch {
    /// Matched palette entry.
    pub item: SlashItem,
    /// Match priority tier (0 = exact name, 1 = prefix, 2 = substring, 3 = subsequence, 4 = description).
    pub tier: u8,
    /// Sorted Unicode character indices in `item.name` that matched the query.
    pub name_highlights: Vec<usize>,
    /// Optional matched `(start_char, end_char)` range inside `item.description`.
    pub desc_highlight: Option<(usize, usize)>,
}

/// Per-composer ephemeral UI state for the floating slash palette.
#[derive(Debug, Clone, Default)]
pub struct SlashPaletteState {
    /// Highlighted row index in the current filtered result list.
    pub selected_index: usize,
    /// Trigger `/` char index dismissed with `Escape` (cleared once cursor leaves that token).
    pub dismissed_slash_char: Option<usize>,
    /// Previous `(slash_char, query)` key used to reset selection on query changes.
    last_trigger_key: Option<(usize, String)>,
    /// Screen rect painted on the previous frame (keeps clicks alive across focus handoff).
    pub last_rect: Option<Rect>,
    /// Screen rect of the palette area rendered on the previous frame for click retention.
    pub pointer_interacting: bool,
}

impl PartialEq for SlashPaletteState {
    fn eq(&self, other: &Self) -> bool {
        self.selected_index == other.selected_index
            && self.dismissed_slash_char == other.dismissed_slash_char
            && self.last_trigger_key == other.last_trigger_key
    }
}

impl Eq for SlashPaletteState {}

impl SlashPaletteState {
    /// Updates selection state for the current trigger and clamps `selected_index`.
    pub fn sync_trigger(&mut self, trigger: &SlashTrigger, match_count: usize) {
        let key = (trigger.slash_char, trigger.query.clone());
        if self.last_trigger_key.as_ref() != Some(&key) {
            self.selected_index = 0;
            self.last_trigger_key = Some(key);
        }
        if self
            .dismissed_slash_char
            .is_some_and(|dismissed| dismissed != trigger.slash_char)
        {
            self.dismissed_slash_char = None;
        }
        if match_count == 0 {
            self.selected_index = 0;
        } else if self.selected_index >= match_count {
            self.selected_index = match_count - 1;
        }
    }

    /// Clears transient tracking when the cursor is no longer inside a slash token.
    pub fn clear_active(&mut self) {
        self.dismissed_slash_char = None;
        self.last_trigger_key = None;
        self.last_rect = None;
        self.pointer_interacting = false;
    }

    /// Returns whether this trigger was dismissed with `Escape`.
    #[must_use]
    pub fn is_dismissed(&self, trigger: &SlashTrigger) -> bool {
        self.dismissed_slash_char == Some(trigger.slash_char)
    }

    /// Moves the highlighted row down with wrap-around.
    pub fn move_down(&mut self, count: usize) {
        if count > 0 {
            self.selected_index = (self.selected_index + 1) % count;
        }
    }

    /// Moves the highlighted row up with wrap-around.
    pub fn move_up(&mut self, count: usize) {
        if count > 0 {
            self.selected_index = (self.selected_index + count - 1) % count;
        }
    }
}

/// Converts a Unicode character index to a valid byte offset in `text` (clamped to end).
fn char_to_byte(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map_or(text.len(), |(byte_idx, _)| byte_idx)
}

/// Detects an active `/query` trigger ending at `cursor_char`.
///
/// The first `/` scanning backward from the cursor without crossing whitespace must sit at
/// byte 0 or be immediately preceded by whitespace. That cleanly rejects filesystem paths
/// (`/home/user/foo`, `src/main.rs`) and URLs (`https://example.com/mi`).
#[must_use]
pub fn detect_slash_trigger(draft: &str, cursor_char: usize) -> Option<SlashTrigger> {
    let total_chars = draft.chars().count();
    let clamped_cursor = cursor_char.min(total_chars);
    let cursor_byte = char_to_byte(draft, clamped_cursor);
    let before = &draft[..cursor_byte];
    let chars: Vec<(usize, char)> = before.char_indices().collect();
    for idx in (0..chars.len()).rev() {
        let (byte_idx, ch) = chars[idx];
        if ch.is_whitespace() {
            return None;
        }
        if ch == '/' {
            let preceded_by_boundary = idx == 0 || chars[idx - 1].1.is_whitespace();
            if !preceded_by_boundary {
                return None;
            }
            let at_draft_start = before[..byte_idx].trim().is_empty();
            return Some(SlashTrigger {
                slash_char: idx,
                cursor_char: clamped_cursor,
                slash_byte: byte_idx,
                cursor_byte,
                query: before[byte_idx + 1..].to_owned(),
                at_draft_start,
            });
        }
    }
    None
}

/// Builds the full list of slash items available for the current cursor context.
///
/// User-invocable skills appear anywhere in the draft; built-in commands appear only when
/// the triggering `/` is at the start of the draft.
#[must_use]
pub fn build_slash_items(
    catalog: Option<&SkillsCatalogView>,
    can_compact: bool,
    at_draft_start: bool,
) -> Vec<SlashItem> {
    let mut items = Vec::new();
    let mut seen_skills = BTreeSet::new();
    if let Some(catalog) = catalog {
        for skill in &catalog.skills {
            if !skill.user_invocable
                || matches!(skill.status, SkillStatus::Disabled | SkillStatus::Archived)
            {
                continue;
            }
            let name = skill.name.to_string();
            if !seen_skills.insert(name.clone()) {
                continue;
            }
            items.push(SlashItem {
                id: format!("skill:{name}"),
                category: SlashItemCategory::Skills,
                description: skill.description.to_string(),
                user_only: !skill.model_invocable,
                icon: icon::SPARKLE,
                action: SlashItemAction::InsertToken {
                    token: name.clone(),
                },
                name,
            });
        }
    }
    if at_draft_start {
        if can_compact {
            items.push(SlashItem {
                id: "cmd:compact".to_owned(),
                category: SlashItemCategory::Commands,
                name: "compact".to_owned(),
                description: "Compact this session's context into a clean summary".to_owned(),
                user_only: false,
                icon: icon::ARROWS_IN_SIMPLE,
                action: SlashItemAction::RunCommand(SlashBuiltinCommand::Compact),
            });
        }
        items.push(SlashItem {
            id: "cmd:new".to_owned(),
            category: SlashItemCategory::Commands,
            name: "new".to_owned(),
            description: "Start a new session in this workspace".to_owned(),
            user_only: false,
            icon: icon::PLUS,
            action: SlashItemAction::RunCommand(SlashBuiltinCommand::NewSession),
        });
        items.push(SlashItem {
            id: "cmd:skills".to_owned(),
            category: SlashItemCategory::Commands,
            name: "skills".to_owned(),
            description: "Browse and manage installed skills".to_owned(),
            user_only: false,
            icon: icon::SPARKLE,
            action: SlashItemAction::RunCommand(SlashBuiltinCommand::OpenSkills),
        });
        items.push(SlashItem {
            id: "cmd:settings".to_owned(),
            category: SlashItemCategory::Commands,
            name: "settings".to_owned(),
            description: "Open Harutal settings".to_owned(),
            user_only: false,
            icon: icon::GEAR,
            action: SlashItemAction::RunCommand(SlashBuiltinCommand::OpenSettings),
        });
        items.push(SlashItem {
            id: "cmd:warnings".to_owned(),
            category: SlashItemCategory::Commands,
            name: "warnings".to_owned(),
            description: "Open the warnings drawer".to_owned(),
            user_only: false,
            icon: icon::WARNING,
            action: SlashItemAction::RunCommand(SlashBuiltinCommand::OpenWarnings),
        });
    }
    items
}

/// Scores, highlights, and orders slash items for `query`.
#[must_use]
pub fn filter_slash_items(items: Vec<SlashItem>, query: &str) -> Vec<SlashMatch> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        let mut results: Vec<SlashMatch> = items
            .into_iter()
            .map(|item| SlashMatch {
                item,
                tier: 0,
                name_highlights: Vec::new(),
                desc_highlight: None,
            })
            .collect();
        results.sort_by(|a, b| {
            a.item
                .category
                .cmp(&b.item.category)
                .then_with(|| a.item.name.cmp(&b.item.name))
        });
        return results;
    }

    let q_chars: Vec<char> = q.chars().collect();
    let mut results = Vec::new();
    for item in items {
        let name_lower_chars: Vec<char> = item.name.to_lowercase().chars().collect();
        let name_len = name_lower_chars.len();
        let matched = if name_lower_chars == q_chars {
            Some((0_u8, (0..name_len).collect(), None))
        } else if name_lower_chars.starts_with(&q_chars) {
            Some((1_u8, (0..q_chars.len()).collect(), None))
        } else if let Some(start) = find_char_subslice(&name_lower_chars, &q_chars) {
            Some((2_u8, (start..start + q_chars.len()).collect(), None))
        } else if let Some(indices) = find_subsequence_indices(&name_lower_chars, &q_chars) {
            Some((3_u8, indices, None))
        } else {
            let desc_lower_chars: Vec<char> = item.description.to_lowercase().chars().collect();
            find_char_subslice(&desc_lower_chars, &q_chars)
                .map(|start| (4_u8, Vec::new(), Some((start, start + q_chars.len()))))
        };
        if let Some((tier, name_highlights, desc_highlight)) = matched {
            results.push(SlashMatch {
                item,
                tier,
                name_highlights,
                desc_highlight,
            });
        }
    }
    results.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            .then_with(|| a.item.category.cmp(&b.item.category))
            .then_with(|| a.item.name.cmp(&b.item.name))
    });
    results
}

fn find_char_subslice(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn find_subsequence_indices(haystack: &[char], needle: &[char]) -> Option<Vec<usize>> {
    if needle.is_empty() {
        return None;
    }
    let mut indices = Vec::with_capacity(needle.len());
    let mut needle_idx = 0usize;
    for (hay_idx, ch) in haystack.iter().enumerate() {
        if *ch == needle[needle_idx] {
            indices.push(hay_idx);
            needle_idx += 1;
            if needle_idx == needle.len() {
                return Some(indices);
            }
        }
    }
    None
}

/// Applies the selected slash palette action to `draft`.
///
/// Returns `(new_cursor_char, optional_builtin_command)`.
pub fn apply_slash_selection(
    draft: &mut String,
    trigger: &SlashTrigger,
    action: &SlashItemAction,
) -> (usize, Option<SlashBuiltinCommand>) {
    let start = trigger.slash_byte.min(draft.len());
    let end = trigger.cursor_byte.min(draft.len()).max(start);
    match action {
        SlashItemAction::InsertToken { token } => {
            let tail_starts_with_space = draft[end..].starts_with(' ');
            let replacement = if tail_starts_with_space {
                format!("/{token}")
            } else {
                format!("/{token} ")
            };
            draft.replace_range(start..end, &replacement);
            let advance = replacement.chars().count() + usize::from(tail_starts_with_space);
            let new_cursor = (trigger.slash_char + advance).min(draft.chars().count());
            (new_cursor, None)
        }
        SlashItemAction::RunCommand(cmd) => {
            draft.replace_range(start..end, "");
            if draft.trim().is_empty() {
                draft.clear();
                (0, Some(*cmd))
            } else {
                let new_cursor = trigger.slash_char.min(draft.chars().count());
                (new_cursor, Some(*cmd))
            }
        }
    }
}

/// Builds a highlighted `LayoutJob` for an item name using matched character indices.
fn build_name_job(name: &str, highlights: &[usize], theme: &HarutalTheme) -> LayoutJob {
    let mut job = LayoutJob::default();
    let normal = TextFormat {
        font_id: egui::FontId::monospace(12.5),
        color: theme.fg,
        ..Default::default()
    };
    let hit = TextFormat {
        font_id: egui::FontId::monospace(12.5),
        color: theme.accent,
        ..Default::default()
    };
    let mut hi_iter = highlights.iter().copied().peekable();
    for (idx, ch) in name.chars().enumerate() {
        let is_hit = hi_iter.peek().copied() == Some(idx);
        if is_hit {
            hi_iter.next();
        }
        let mut buf = [0_u8; 4];
        job.append(
            ch.encode_utf8(&mut buf),
            0.0,
            if is_hit { hit.clone() } else { normal.clone() },
        );
    }
    job
}

/// Builds a single-line description `LayoutJob`, centering around `desc_highlight` when far right.
fn build_description_job(
    description: &str,
    user_only: bool,
    desc_highlight: Option<(usize, usize)>,
    theme: &HarutalTheme,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = false;
    job.wrap.overflow_character = Some('…');
    let normal = TextFormat {
        font_id: egui::FontId::proportional(12.0),
        color: theme.fg_muted,
        ..Default::default()
    };
    let user_only_fmt = TextFormat {
        font_id: egui::FontId::proportional(11.5),
        color: theme.fg_sec,
        ..Default::default()
    };
    let hit = TextFormat {
        font_id: egui::FontId::proportional(12.0),
        color: theme.accent,
        ..Default::default()
    };
    if user_only {
        job.append("user-only · ", 0.0, user_only_fmt);
    }
    let chars: Vec<char> = description.chars().collect();
    let (slice_start, prefix) = match desc_highlight {
        Some((start, _)) if start > 24 => (start.saturating_sub(18), "…"),
        _ => (0, ""),
    };
    if !prefix.is_empty() {
        job.append(prefix, 0.0, normal.clone());
    }
    let mut idx = slice_start;
    if let Some((start, end)) = desc_highlight
        && start < chars.len()
        && start >= slice_start
    {
        if start > idx {
            let before: String = chars[idx..start].iter().collect();
            job.append(&before, 0.0, normal.clone());
        }
        let clamped_end = end.min(chars.len());
        let matched: String = chars[start..clamped_end].iter().collect();
        job.append(&matched, 0.0, hit);
        idx = clamped_end;
    }
    if idx < chars.len() {
        let rest: String = chars[idx..].iter().collect();
        job.append(&rest, 0.0, normal);
    }
    job
}

/// Renders the floating slash palette anchored directly above `anchor_rect`.
///
/// Returns `Some(action)` when the user clicks a row.
#[expect(
    clippy::too_many_arguments,
    reason = "Anchored palette renderer takes layout bounds, state, query, matches, and scroll cue."
)]
pub fn show_slash_palette(
    ctx: &egui::Context,
    theme: &HarutalTheme,
    viewport_rect: Rect,
    anchor_rect: Rect,
    state: &mut SlashPaletteState,
    query: &str,
    matches: &[SlashMatch],
    keyboard_navigated: bool,
) -> Option<SlashItemAction> {
    if matches.is_empty() {
        state.last_rect = None;
        return None;
    }
    let width = anchor_rect
        .width()
        .min((viewport_rect.width() - 16.0).max(260.0))
        .max(260.0);
    let max_h = 320.0_f32.min((viewport_rect.height() - 180.0).max(140.0));
    let x = anchor_rect.left().clamp(
        viewport_rect.left() + 8.0,
        (viewport_rect.right() - width - 8.0).max(viewport_rect.left() + 8.0),
    );
    let y = (anchor_rect.top() - 6.0).max(viewport_rect.top() + 80.0);
    let show_headers = query.trim().is_empty();
    let header_count = if show_headers {
        let mut cats = BTreeSet::new();
        for m in matches {
            cats.insert(m.item.category);
        }
        cats.len()
    } else {
        0
    };
    let estimated_h = (matches.len() as f32) * 28.0
        + (header_count as f32) * 22.0
        + (header_count.saturating_sub(1) as f32) * 4.0
        + 4.0;
    let scroll_h = estimated_h.min(max_h);
    let mut chosen = None;
    let area_resp = egui::Area::new(egui::Id::unique("harutal_composer_slash_palette"))
        .order(Order::Foreground)
        .fade_in(false)
        .pivot(egui::Align2::LEFT_BOTTOM)
        .fixed_pos(egui::pos2(x, y))
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme.view_bg)
                .stroke(Stroke::new(1.0, theme.border_strong))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX + 2))
                .inner_margin(Margin::same(6))
                .show(ui, |ui| {
                    ui.set_width(width - 12.0);
                    ui.set_height(scroll_h);
                    ScrollArea::vertical()
                        .id_salt("harutal_slash_palette_scroll")
                        .max_height(max_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            let mut last_category: Option<SlashItemCategory> = None;
                            for (idx, matched) in matches.iter().enumerate() {
                                if show_headers && last_category != Some(matched.item.category) {
                                    if last_category.is_some() {
                                        ui.add_space(4.0);
                                    }
                                    ui.add_space(2.0);
                                    ui.label(
                                        RichText::new(matched.item.category.heading())
                                            .size(11.0)
                                            .strong()
                                            .color(theme.fg_muted),
                                    );
                                    ui.add_space(2.0);
                                    last_category = Some(matched.item.category);
                                }
                                let is_selected = idx == state.selected_index;
                                let row_id = ui.scope_id().with(("slash_row", &matched.item.id));
                                let (fill, stroke) = if is_selected {
                                    (theme.accent_soft, Stroke::new(1.0, theme.accent))
                                } else {
                                    (egui::Color32::TRANSPARENT, Stroke::NONE)
                                };
                                let frame_resp = egui::Frame::new()
                                    .fill(fill)
                                    .stroke(stroke)
                                    .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                                    .inner_margin(Margin::symmetric(8, 5))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 8.0;
                                            let icon_color = if is_selected {
                                                theme.accent
                                            } else {
                                                theme.fg_muted
                                            };
                                            ui.label(
                                                RichText::new(matched.item.icon)
                                                    .family(phosphor_family())
                                                    .size(13.0)
                                                    .color(icon_color),
                                            );
                                            ui.label(build_name_job(
                                                &matched.item.name,
                                                &matched.name_highlights,
                                                theme,
                                            ));
                                            let desc_job = build_description_job(
                                                &matched.item.description,
                                                matched.item.user_only,
                                                matched.desc_highlight,
                                                theme,
                                            );
                                            ui.add(egui::Label::new(desc_job).truncate());
                                        });
                                    });
                                let row_resp =
                                    ui.interact(frame_resp.response.rect, row_id, Sense::click());
                                row_resp.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::Role::Button,
                                        true,
                                        format!(
                                            "/{} {}",
                                            matched.item.name, matched.item.description
                                        ),
                                    )
                                });
                                if row_resp.hovered() && !is_selected {
                                    state.selected_index = idx;
                                    ui.painter().rect_stroke(
                                        frame_resp.response.rect,
                                        CornerRadius::same(CORNER_RADIUS_PX),
                                        Stroke::new(1.0, theme.hairline),
                                        egui::StrokeKind::Inside,
                                    );
                                }
                                if is_selected && keyboard_navigated {
                                    row_resp.scroll_to_me(None);
                                }
                                if row_resp.clicked() {
                                    chosen = Some(matched.item.action.clone());
                                }
                            }
                        });
                });
        });
    state.last_rect = Some(area_resp.response.rect);
    state.pointer_interacting = area_resp.response.rect.contains(
        ctx.input(|i| i.pointer.hover_pos())
            .unwrap_or(egui::Pos2::new(-1000.0, -1000.0)),
    );
    chosen
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use harutal_core::skills::{
        SkillDescription, SkillName, SkillOrigin, SkillScope, SkillSummary,
    };

    use super::*;

    fn sample_skill(
        name: &str,
        description: &str,
        origin: SkillOrigin,
        status: SkillStatus,
        model_invocable: bool,
        user_invocable: bool,
    ) -> SkillSummary {
        SkillSummary {
            name: SkillName::try_new(name.to_owned()).unwrap(),
            description: SkillDescription::try_new(description.to_owned()).unwrap(),
            scope: if origin == SkillOrigin::Project {
                SkillScope::Project
            } else {
                SkillScope::Global
            },
            origin,
            status,
            rank: match origin {
                SkillOrigin::Project => 100,
                SkillOrigin::NativeGlobal => 300,
                _ => 600,
            },
            path: PathBuf::from(format!("/skills/{name}")),
            read_only: origin.is_read_only(),
            model_invocable,
            user_invocable,
            lint_findings: Vec::new(),
            scan_findings: Vec::new(),
        }
    }

    fn sample_catalog() -> SkillsCatalogView {
        SkillsCatalogView {
            workspace: Some(PathBuf::from("/ws")),
            workspace_trusted: true,
            skills: vec![
                sample_skill(
                    "writing-for-agents",
                    "Writing documents for agents. Use when creating or editing skills.",
                    SkillOrigin::Bundled,
                    SkillStatus::Enabled,
                    true,
                    true,
                ),
                sample_skill(
                    "migrate-workflows",
                    "Automatically migrate legacy workflows to modern skills.",
                    SkillOrigin::NativeGlobal,
                    SkillStatus::Enabled,
                    true,
                    true,
                ),
                sample_skill(
                    "wayfinder",
                    "Plan a huge chunk of work as a shared map of decision tickets.",
                    SkillOrigin::NativeGlobal,
                    SkillStatus::Enabled,
                    false,
                    true,
                ),
                sample_skill(
                    "disabled-skill",
                    "Should never appear.",
                    SkillOrigin::NativeGlobal,
                    SkillStatus::Disabled,
                    true,
                    true,
                ),
                sample_skill(
                    "hidden-from-user",
                    "Model-only skill should never appear.",
                    SkillOrigin::NativeGlobal,
                    SkillStatus::Enabled,
                    true,
                    false,
                ),
                sample_skill(
                    "writing-for-agents",
                    "Duplicate lower-precedence copy.",
                    SkillOrigin::UserSkills,
                    SkillStatus::Enabled,
                    true,
                    true,
                ),
            ],
            collisions: Vec::new(),
        }
    }

    #[test]
    fn trigger_detection_handles_boundaries_unicode_and_ignores_paths() {
        let start = detect_slash_trigger("/wr", 3).unwrap();
        assert_eq!(start.query, "wr");
        assert!(start.at_draft_start);

        let mid = detect_slash_trigger("please use /wr", 14).unwrap();
        assert_eq!(mid.query, "wr");
        assert!(!mid.at_draft_start);
        assert_eq!(mid.slash_char, 11);

        let multiline = detect_slash_trigger("line 1\n/sk", 10).unwrap();
        assert_eq!(multiline.query, "sk");
        assert!(!multiline.at_draft_start);

        let unicode = detect_slash_trigger("ahoj café /mi", 13).unwrap();
        assert_eq!(unicode.query, "mi");
        assert_eq!(unicode.slash_char, 10);
        assert_eq!(
            &"ahoj café /mi"[unicode.slash_byte..unicode.cursor_byte],
            "/mi"
        );

        assert!(detect_slash_trigger("/home/user/foo", 14).is_none());
        assert!(detect_slash_trigger("src/main.rs", 11).is_none());
        assert!(detect_slash_trigger("https://example.com/mi", 22).is_none());
        assert!(detect_slash_trigger("/wr done", 8).is_none());
    }

    #[test]
    fn catalog_filters_deduplicates_and_ranks_matches() {
        let catalog = sample_catalog();
        let mid_items = build_slash_items(Some(&catalog), true, false);
        assert!(
            mid_items
                .iter()
                .all(|i| i.category == SlashItemCategory::Skills)
        );
        assert_eq!(mid_items.len(), 3);
        assert!(
            mid_items
                .iter()
                .find(|i| i.name == "wayfinder")
                .unwrap()
                .user_only
        );

        let start_items = build_slash_items(Some(&catalog), true, true);
        assert!(
            start_items
                .iter()
                .any(|i| i.category == SlashItemCategory::Commands && i.name == "compact")
        );

        // Prefix beats description match.
        let mi = filter_slash_items(start_items.clone(), "mi");
        assert_eq!(mi[0].item.name, "migrate-workflows");
        assert_eq!(mi[0].tier, 1);
        assert_eq!(mi[0].name_highlights, vec![0, 1]);

        // Subsequence match works.
        let wfa = filter_slash_items(start_items.clone(), "wfa");
        assert_eq!(wfa[0].item.name, "writing-for-agents");
        assert_eq!(wfa[0].tier, 3);

        // Description-only match centers highlight metadata.
        let tickets = filter_slash_items(start_items, "tickets");
        assert_eq!(tickets.len(), 1);
        assert_eq!(tickets[0].item.name, "wayfinder");
        assert_eq!(tickets[0].tier, 4);
        assert!(tickets[0].desc_highlight.is_some());
    }

    #[test]
    fn applying_selection_replaces_only_token_and_avoids_double_spaces() {
        let mut draft = "Review with /wr please".to_owned();
        let trigger = detect_slash_trigger(&draft, 15).unwrap();
        let (cursor, cmd) = apply_slash_selection(
            &mut draft,
            &trigger,
            &SlashItemAction::InsertToken {
                token: "writing-for-agents".to_owned(),
            },
        );
        assert!(cmd.is_none());
        assert_eq!(draft, "Review with /writing-for-agents please");
        assert_eq!(cursor, "Review with /writing-for-agents ".chars().count());

        let mut cmd_draft = "/sk".to_owned();
        let cmd_trigger = detect_slash_trigger(&cmd_draft, 3).unwrap();
        let (cmd_cursor, cmd) = apply_slash_selection(
            &mut cmd_draft,
            &cmd_trigger,
            &SlashItemAction::RunCommand(SlashBuiltinCommand::OpenSkills),
        );
        assert_eq!(cmd, Some(SlashBuiltinCommand::OpenSkills));
        assert!(cmd_draft.is_empty());
        assert_eq!(cmd_cursor, 0);
    }

    #[test]
    fn palette_widget_renders_and_emits_clicked_action() {
        let catalog = sample_catalog();
        let items = build_slash_items(Some(&catalog), true, true);
        let matches = filter_slash_items(items, "");
        let mut harness = Harness::builder()
            .with_size(egui::vec2(820.0, 520.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, st: &mut (SlashPaletteState, Vec<SlashMatch>, Option<SlashItemAction>)| {
                    let theme = HarutalTheme::breeze_dark();
                    theme.apply_to_ctx(ui.ctx());
                    let viewport = ui.ctx().content_rect();
                    let anchor =
                        Rect::from_min_max(egui::pos2(40.0, 400.0), egui::pos2(760.0, 480.0));
                    if let Some(action) = show_slash_palette(
                        ui.ctx(),
                        &theme,
                        viewport,
                        anchor,
                        &mut st.0,
                        "",
                        &st.1,
                        false,
                    ) {
                        st.2 = Some(action);
                    }
                },
                (SlashPaletteState::default(), matches, None),
            );
        harness.step();
        assert!(harness.query_by_label_contains("Skills").is_some());
        assert!(harness.query_by_label_contains("Commands").is_some());
        harness.get_by_label_contains("/writing-for-agents").click();
        harness.step();
        assert_eq!(
            harness.state().2,
            Some(SlashItemAction::InsertToken {
                token: "writing-for-agents".to_owned()
            })
        );
    }
}
