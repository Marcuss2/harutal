//! Full-width Diff Review view (`Pillar A`, `Ctrl+D`).
//!
//! Replaces the permanent right Diffs column with a focused file list + full-width non-wrapping
//! unified diff card, block provenance jump (`block N ↗`), and click-any-line inline review
//! comments that stage onto the composer dock.

use egui::{Color32, CornerRadius, Margin, RichText, ScrollArea, Sense, Stroke, Ui};
use egui_phosphor::regular as icon;
use harutal_core::ids::BlockId;

use crate::inspector::{ChangeScope, SessionFileChange};
use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, mix_color};

/// Persistent UI state for the full-width Diff Review view.
#[derive(Debug, Default)]
pub struct ReviewState {
    /// Currently selected file path.
    pub selected_file: Option<String>,
    /// Scope filter (`This turn` or `Whole session`).
    pub scope: ChangeScope,
    /// Line currently open for an inline review comment `(file_path, line_index)`.
    commenting: Option<(String, usize)>,
    /// Draft text for the active inline review comment.
    comment_draft: String,
    focus_comment: bool,
}

impl ReviewState {
    /// Closes any open inline comment editor, returning `true` if one was active.
    pub fn cancel_comment(&mut self) -> bool {
        let was_open = self.commenting.take().is_some();
        self.comment_draft.clear();
        self.focus_comment = false;
        was_open
    }
}

/// Actions emitted by the Review view back to the app shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewAction {
    /// Flip back to `Session` and scroll to the block that produced this diff.
    JumpToBlock(BlockId),
    /// Stage an inline review comment onto the composer dock.
    StageComment {
        /// Short display label for the staged chip.
        label: String,
        /// Full feedback text sent with the next prompt.
        prompt_text: String,
    },
}

/// Renders the full-width Diff Review view.
pub fn show_review(
    ui: &mut Ui,
    state: &mut ReviewState,
    theme: &HarutalTheme,
    changes: &[SessionFileChange],
) -> Vec<ReviewAction> {
    let mut actions = Vec::new();
    let narrow = ui.available_width() < 720.0;

    if changes.is_empty() {
        ui.vertical_centered(|ui| {
            ui.add_space(48.0);
            ui.label(
                RichText::new("No file edits recorded in this session yet.").color(theme.fg_muted),
            );
        });
        return actions;
    }

    if state
        .selected_file
        .as_deref()
        .is_none_or(|sel| !changes.iter().any(|c| c.path == sel))
    {
        state.selected_file = Some(changes[0].path.clone());
    }

    if narrow {
        render_file_strip_horizontal(ui, state, theme, changes);
    } else {
        egui::Panel::left("harutal_review_files")
            .resizable(false)
            .exact_size(224.0)
            .show_separator_line(true)
            .frame(
                egui::Frame::new()
                    .fill(theme.win_alt)
                    .inner_margin(Margin::symmetric(8, 12)),
            )
            .show(ui, |ui| {
                render_file_list_vertical(ui, state, theme, changes);
            });
    }
    render_review_diff_main(ui, state, theme, changes, &mut actions);

    actions
}

fn render_file_list_vertical(
    ui: &mut Ui,
    state: &mut ReviewState,
    theme: &HarutalTheme,
    changes: &[SessionFileChange],
) {
    ui.spacing_mut().item_spacing.y = 4.0;
    ui.label(
        RichText::new(format!("Changed files ({})", changes.len()))
            .small()
            .strong()
            .color(theme.fg_muted),
    );
    ui.add_space(2.0);
    let row_h = (theme.body_px() + theme.meta_px() + 16.0).max(40.0);
    ScrollArea::vertical()
        .id_salt("harutal_review_files_scroll")
        .auto_shrink([false, false])
        .show_rows(ui, row_h, changes.len(), |ui, row_range| {
            ui.spacing_mut().item_spacing.y = 3.0;
            for file in &changes[row_range] {
                let selected = state.selected_file.as_deref() == Some(file.path.as_str());
                let fill = if selected {
                    theme.view_bg
                } else {
                    Color32::TRANSPARENT
                };
                let stroke = if selected {
                    Stroke::new(1.0, theme.border)
                } else {
                    Stroke::NONE
                };
                let btn_id = ui.scope_id().with(("harutal_rfile", file.path.as_str()));
                let frame = egui::Frame::new()
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                    .inner_margin(Margin::symmetric(9, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.add(
                            egui::Label::new(
                                RichText::new(&file.basename)
                                    .monospace()
                                    .small()
                                    .color(if selected { theme.fg } else { theme.fg_sec }),
                            )
                            .truncate(),
                        );
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                RichText::new(format!("+{}", file.added))
                                    .monospace()
                                    .small()
                                    .color(theme.pos),
                            );
                            ui.label(
                                RichText::new(format!("-{}", file.removed))
                                    .monospace()
                                    .small()
                                    .color(theme.danger),
                            );
                            if let Some(bid) = file.block_id {
                                ui.label(
                                    RichText::new(format!("block {}", bid.as_u64()))
                                        .monospace()
                                        .small()
                                        .color(theme.fg_muted),
                                );
                            }
                        });
                    });
                let resp = ui
                    .interact(frame.response.rect, btn_id, Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if resp.clicked() {
                    state.selected_file = Some(file.path.clone());
                    state.cancel_comment();
                }
            }
        });
}

fn render_file_strip_horizontal(
    ui: &mut Ui,
    state: &mut ReviewState,
    theme: &HarutalTheme,
    changes: &[SessionFileChange],
) {
    egui::Frame::new()
        .fill(theme.win_alt)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ScrollArea::horizontal()
                .id_salt("harutal_review_files_hscroll")
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        for file in changes {
                            let selected =
                                state.selected_file.as_deref() == Some(file.path.as_str());
                            if ui
                                .add(theme.quiet_button(&file.basename, selected))
                                .clicked()
                            {
                                state.selected_file = Some(file.path.clone());
                                state.cancel_comment();
                            }
                        }
                    });
                });
        });
}

fn render_review_diff_main(
    ui: &mut Ui,
    state: &mut ReviewState,
    theme: &HarutalTheme,
    changes: &[SessionFileChange],
    actions: &mut Vec<ReviewAction>,
) {
    let Some(file) = state
        .selected_file
        .as_deref()
        .and_then(|sel| changes.iter().find(|c| c.path == sel))
        .or_else(|| changes.first())
    else {
        return;
    };

    let add_bg = theme.diff_add_bg();
    let del_bg = theme.diff_del_bg();
    let hunk_bg = theme.view_alt;
    let lines: Vec<&str> = file.diff.lines().collect();

    ScrollArea::vertical()
        .id_salt(("harutal_review_main", file.path.as_str()))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            crate::os_theme::centered_column(ui, 980.0, 20.0, |ui| {
                ui.add_space(14.0);

                egui::Frame::new()
                    .fill(theme.view_bg)
                    .stroke(Stroke::new(1.0, theme.border))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::ZERO)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 0.0;

                        // Card header: file path, +A -D, provenance jump.
                        egui::Frame::new()
                            .fill(theme.view_alt)
                            .inner_margin(Margin::symmetric(14, 9))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&file.path)
                                                .monospace()
                                                .strong()
                                                .color(theme.fg),
                                        )
                                        .truncate(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 8.0;
                                            if let Some(bid) = file.block_id
                                                && ui
                                                    .add(
                                                        theme
                                                            .quiet_button(
                                                                format!("block {}", bid.as_u64()),
                                                                false,
                                                            )
                                                            .with_icon(icon::ARROW_UP_RIGHT)
                                                            .min_size(egui::vec2(0.0, 24.0)),
                                                    )
                                                    .on_hover_text(
                                                        "Jump to the block that produced this edit",
                                                    )
                                                    .clicked()
                                            {
                                                actions.push(ReviewAction::JumpToBlock(bid));
                                            }
                                            ui.label(
                                                RichText::new(format!("-{}", file.removed))
                                                    .monospace()
                                                    .small()
                                                    .color(theme.danger),
                                            );
                                            ui.label(
                                                RichText::new(format!("+{}", file.added))
                                                    .monospace()
                                                    .small()
                                                    .color(theme.pos),
                                            );
                                        },
                                    );
                                });
                            });
                        let head_bottom = ui.cursor().top();
                        ui.painter().hline(
                            ui.max_rect().x_range(),
                            head_bottom - 0.5,
                            Stroke::new(1.0, theme.hairline),
                        );

                        // Diff lines in horizontal scroll area with click-to-comment.
                        ScrollArea::horizontal()
                            .id_salt(("harutal_review_diff_hscroll", file.path.as_str()))
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                egui::Frame::new()
                                    .fill(theme.code_bg)
                                    .inner_margin(Margin::symmetric(0, 4))
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 0.0;
                                        let font = egui::FontId::monospace(theme.mono_px());
                                        let mut new_ln = 0_usize;
                                        let row_h = (theme.mono_px() + 6.0).max(19.0);
                                        let inner_w = ui.available_width().max(640.0);

                                        for (line_idx, raw_line) in lines.iter().enumerate() {
                                            let is_hunk = raw_line.starts_with("@@");
                                            let is_header = raw_line.starts_with("---")
                                                || raw_line.starts_with("+++");
                                            let is_add = !is_header && raw_line.starts_with('+');
                                            let is_del = !is_header && raw_line.starts_with('-');
                                            if is_hunk {
                                                if let Some(plus_part) = raw_line
                                                    .split('+')
                                                    .nth(1)
                                                    .and_then(|s| s.split([',', ' ']).next())
                                                    .and_then(|n| n.parse::<usize>().ok())
                                                {
                                                    new_ln = plus_part.saturating_sub(1);
                                                }
                                            } else if !is_header && !is_del {
                                                new_ln = new_ln.saturating_add(1);
                                            }

                                            let (row_rect, row_resp) = ui.allocate_exact_size(
                                                egui::vec2(inner_w, row_h),
                                                if is_hunk || is_header {
                                                    Sense::hover()
                                                } else {
                                                    Sense::click()
                                                },
                                            );
                                            row_resp.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::Role::Label,
                                                    true,
                                                    *raw_line,
                                                )
                                            });
                                            let row_bg = if is_hunk {
                                                hunk_bg
                                            } else if is_add {
                                                add_bg
                                            } else if is_del {
                                                del_bg
                                            } else {
                                                Color32::TRANSPARENT
                                            };
                                            let bg = if row_resp.hovered() && !is_hunk && !is_header
                                            {
                                                mix_color(
                                                    if row_bg == Color32::TRANSPARENT {
                                                        theme.code_bg
                                                    } else {
                                                        row_bg
                                                    },
                                                    theme.fg,
                                                    0.07,
                                                )
                                            } else {
                                                row_bg
                                            };
                                            ui.painter().rect_filled(row_rect, 0.0, bg);

                                            // Gutter line number.
                                            let ln_text = if is_hunk || is_header || is_del {
                                                String::new()
                                            } else {
                                                new_ln.to_string()
                                            };
                                            let ln_galley = ui.painter().layout_no_wrap(
                                                ln_text,
                                                font.clone(),
                                                theme.fg_muted,
                                            );
                                            ui.painter().galley(
                                                egui::pos2(
                                                    row_rect.left() + 42.0 - ln_galley.size().x,
                                                    row_rect.center().y - ln_galley.size().y * 0.5,
                                                ),
                                                ln_galley,
                                                theme.fg_muted,
                                            );
                                            ui.painter().vline(
                                                row_rect.left() + 50.0,
                                                row_rect.y_range(),
                                                Stroke::new(1.0, theme.hairline),
                                            );

                                            // Hover '+' comment indicator.
                                            if row_resp.hovered() && !is_hunk && !is_header {
                                                let plus_g = ui.painter().layout_no_wrap(
                                                    "+".to_owned(),
                                                    font.clone(),
                                                    theme.accent,
                                                );
                                                ui.painter().galley(
                                                    egui::pos2(
                                                        row_rect.left() + 58.0,
                                                        row_rect.center().y - plus_g.size().y * 0.5,
                                                    ),
                                                    plus_g,
                                                    theme.accent,
                                                );
                                            }

                                            // Code text (non-wrapping).
                                            let fg = if is_add {
                                                theme.pos
                                            } else if is_del {
                                                theme.danger
                                            } else if is_hunk || is_header {
                                                theme.fg_muted
                                            } else {
                                                theme.fg_sec
                                            };
                                            let code_g = ui.painter().layout_no_wrap(
                                                (*raw_line).to_owned(),
                                                font.clone(),
                                                fg,
                                            );
                                            ui.painter().galley(
                                                egui::pos2(
                                                    row_rect.left() + 72.0,
                                                    row_rect.center().y - code_g.size().y * 0.5,
                                                ),
                                                code_g,
                                                fg,
                                            );

                                            if !is_hunk && !is_header && row_resp.clicked() {
                                                state.commenting =
                                                    Some((file.path.clone(), line_idx));
                                                state.comment_draft.clear();
                                                state.focus_comment = true;
                                            }

                                            // Inline comment editor attached directly beneath the clicked line.
                                            let is_commenting =
                                                state.commenting.as_ref().is_some_and(|(p, i)| {
                                                    p == &file.path && *i == line_idx
                                                });
                                            if is_commenting {
                                                render_inline_comment_editor(
                                                    ui,
                                                    state,
                                                    theme,
                                                    file,
                                                    new_ln.max(1),
                                                    actions,
                                                );
                                            }
                                        }
                                    });
                            });
                    });

                ui.add_space(20.0);
            });
        });
}

fn render_inline_comment_editor(
    ui: &mut Ui,
    state: &mut ReviewState,
    theme: &HarutalTheme,
    file: &SessionFileChange,
    line_no: usize,
    actions: &mut Vec<ReviewAction>,
) {
    egui::Frame::new()
        .fill(theme.view_bg)
        .stroke(Stroke::new(1.0, theme.border))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 28.0).max(240.0));
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.label(
                RichText::new(format!("Comment on {}:{}", file.basename, line_no))
                    .monospace()
                    .small()
                    .color(theme.fg_muted),
            );
            let input_resp = ui.add(
                egui::TextEdit::singleline(&mut state.comment_draft)
                    .hint_text("Attach review feedback to composer…")
                    .desired_width(ui.available_width().min(640.0)),
            );
            if state.focus_comment {
                input_resp.request_focus();
                state.focus_comment = false;
            }
            let enter = input_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui.add(theme.quiet_button("Cancel", false)).clicked() {
                    state.cancel_comment();
                }
                if (ui
                    .add(
                        theme
                            .primary_button("Attach to prompt")
                            .with_icon(icon::PLUS),
                    )
                    .clicked()
                    || enter)
                    && !state.comment_draft.trim().is_empty()
                {
                    let note = state.comment_draft.trim().to_owned();
                    actions.push(ReviewAction::StageComment {
                        label: format!("{}:{} — {note}", file.basename, line_no),
                        prompt_text: format!("Review note on `{}:{}`:\n{note}", file.path, line_no),
                    });
                    state.cancel_comment();
                }
            });
        });
}
