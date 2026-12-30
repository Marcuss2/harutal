//! Providers tab, DeepSeek-inspired Models accordion editor, and searchable model picker.

use egui_phosphor::regular as icon;

use super::ui::*;
use super::*;
use crate::os_theme::phosphor_family;

impl SettingsState {
    /// Renders the `Providers` tab: endpoint, protocol, response state, credentials, and retry/timeout.
    pub(super) fn render_providers_tab(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        actions: &mut Vec<UiAction>,
    ) {
        let providers = self.providers();
        let selected_provider = self.selected_provider.clone();
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(RichText::new("Provider").strong().color(theme.fg));
            render_provider_combo(
                ui,
                &providers,
                selected_provider.as_ref(),
                "settings_provider_select",
                actions,
            );
            if ui
                .add(theme.secondary_button("Add provider").with_icon(icon::PLUS))
                .clicked()
            {
                actions.push(UiAction::ToggleAddProvider);
            }
            if let Some(provider) = &selected_provider
                && ui
                    .add(theme.danger_outline_button("Delete provider"))
                    .clicked()
            {
                actions.push(UiAction::DeleteProvider {
                    provider: provider.to_string(),
                });
            }
        });
        if matches!(self.dialog, Some(SettingsDialog::AddProvider(_))) {
            ui.add_space(6.0);
            self.render_add_provider_form(ui, theme, actions);
        }
        let Some(provider) = selected_provider else {
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "No provider configured yet. Add one to configure endpoints and models.",
                )
                .color(theme.fg_muted),
            );
            return;
        };
        let rows = self.provider_rows(provider.as_ref());
        for row in &rows {
            self.render_row(ui, theme, row, actions);
        }
        let provider_name = providers
            .iter()
            .find(|summary| summary.id == provider)
            .map_or_else(
                || provider.to_string(),
                |summary| summary.display_name.clone(),
            );
        let model_count = self.models_for_provider(provider.as_ref()).len();
        ui.add_space(10.0);
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.label(
                    RichText::new(format!(
                        "{model_count} configured model(s) for {provider_name}"
                    ))
                    .small()
                    .color(theme.fg_muted),
                );
            },
            |ui| {
                if ui
                    .add(
                        theme
                            .secondary_button("Configure models")
                            .with_trailing_icon(icon::ARROW_UP_RIGHT),
                    )
                    .clicked()
                {
                    actions.push(UiAction::SelectTab(SettingsTab::Models));
                }
            },
        );
    }

    /// Renders the `Models` tab: clean header bar, stacked accordion model cards, and inline add.
    pub(super) fn render_models_tab(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        actions: &mut Vec<UiAction>,
    ) {
        let providers = self.providers();
        let selected_provider = self.selected_provider.clone();
        ui.add_space(6.0);
        let Some(provider) = selected_provider else {
            ui.label(
                RichText::new(
                    "No provider configured yet. Add a provider first to configure models.",
                )
                .color(theme.fg_muted),
            );
            ui.add_space(6.0);
            if ui
                .add(
                    theme
                        .primary_button("Open Providers")
                        .with_trailing_icon(icon::ARROW_UP_RIGHT),
                )
                .clicked()
            {
                actions.push(UiAction::SelectTab(SettingsTab::Providers));
            }
            return;
        };

        let running = matches!(self.refresh, RefreshState::Running { .. });
        let refresh_status = self.refresh_status_text();
        let models = self.models_for_provider(provider.as_ref());
        let selected_model = self.selected_model.clone();

        let mut next_provider: Option<String> = None;
        let mut cancel_refresh = false;
        let mut start_refresh = false;
        egui::Sides::new().shrink_left().truncate().show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(RichText::new("Models").strong().size(14.5).color(theme.fg));
                let mut left_actions = Vec::new();
                render_provider_combo(
                    ui,
                    &providers,
                    Some(&provider),
                    "settings_models_provider_select",
                    &mut left_actions,
                );
                if let Some(UiAction::SelectProvider(id)) = left_actions.pop() {
                    next_provider = Some(id);
                }
                if !refresh_status.is_empty() {
                    ui.label(RichText::new(&refresh_status).small().color(theme.fg_muted));
                }
            },
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if running && ui.add(theme.danger_button("Cancel refresh")).clicked() {
                    cancel_refresh = true;
                }
                if ui
                    .add_enabled(
                        !running,
                        theme
                            .secondary_button("Refresh models")
                            .with_icon(icon::ARROWS_CLOCKWISE),
                    )
                    .clicked()
                {
                    start_refresh = true;
                }
            },
        );
        if let Some(id) = next_provider {
            actions.push(UiAction::SelectProvider(id));
        }
        if cancel_refresh {
            actions.push(UiAction::CancelRefresh);
        }
        if start_refresh {
            actions.push(UiAction::RefreshModels {
                provider: provider.to_string(),
            });
        }

        ui.add_space(10.0);

        if models.is_empty() {
            egui::Frame::new()
                .fill(theme.view_alt)
                .stroke(egui::Stroke::new(1.0, theme.border))
                .corner_radius(egui::CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(egui::Margin::symmetric(14, 14))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        RichText::new(
                            "No models added for this provider yet. Use Refresh models to browse discovered models, or add a model ID manually below.",
                        )
                        .small()
                        .color(theme.fg_muted),
                    );
                });
        } else {
            for summary in &models {
                let is_expanded = selected_model.as_ref() == Some(&summary.id);
                self.render_model_card(ui, theme, provider.as_ref(), summary, is_expanded, actions);
                ui.add_space(6.0);
            }
        }

        ui.add_space(4.0);
        let editable = self.writes_blocked_reason().is_none();
        if let Some(SettingsDialog::AddModel { draft }) = self.dialog.as_mut() {
            egui::Frame::new()
                .fill(theme.view_alt)
                .stroke(egui::Stroke::new(1.0, theme.border_strong))
                .corner_radius(egui::CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let input_w = (ui.available_width() - 148.0).clamp(160.0, 560.0);
                        let resp = ui.add_enabled(
                            editable,
                            egui::TextEdit::singleline(draft)
                                .font(egui::TextStyle::Monospace)
                                .hint_text(
                                    "Enter wire model id (e.g. accounts/fireworks/models/...)",
                                )
                                .desired_width(input_w),
                        );
                        let enter_pressed =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let can_add = editable && !draft.trim().is_empty();
                        if ui
                            .add_enabled(can_add, theme.primary_button("Add"))
                            .clicked()
                            || (enter_pressed && can_add)
                        {
                            actions.push(UiAction::AddModel {
                                provider: provider.to_string(),
                            });
                        }
                        if ui.add(theme.quiet_button("Cancel", false)).clicked() {
                            actions.push(UiAction::ToggleAddModel);
                        }
                    });
                });
        } else if ui
            .add_enabled(
                editable,
                theme.secondary_button("Add model").with_icon(icon::PLUS),
            )
            .clicked()
        {
            actions.push(UiAction::ToggleAddModel);
        }
    }

    fn render_model_card(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        provider: &str,
        summary: &ModelSummary,
        is_expanded: bool,
        actions: &mut Vec<UiAction>,
    ) {
        let model = summary.id.as_ref();
        let rows = self.model_rows(provider, model);
        let find = |key: &str| -> Option<&SettingRow> {
            let suffix = format!(".{key}");
            rows.iter().find(|row| row.schema_path.ends_with(&suffix))
        };

        let ctx_val = find("context_window").and_then(|r| match r.control {
            RowControl::Integer { value, .. } => Some(value),
            _ => None,
        });
        let out_val = find("max_output_tokens").and_then(|r| match r.control {
            RowControl::Integer { value, .. } => Some(value),
            _ => None,
        });
        let img_enabled = find("image_input")
            .is_some_and(|r| matches!(r.control, RowControl::Bool { value: true }));
        let reasoning_enabled = find("reasoning.supported")
            .is_some_and(|r| matches!(r.control, RowControl::Bool { value: true }));

        let border_color = if is_expanded {
            theme.border_strong
        } else {
            theme.border
        };

        egui::Frame::new()
            .fill(theme.view_alt)
            .stroke(egui::Stroke::new(1.0, border_color))
            .corner_radius(egui::CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 8.0;

                // Card header row: full-width clickable toggle + right-side compact summary + trash.
                let mut toggle_clicked = false;
                egui::Sides::new().shrink_left().show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        let chevron = if is_expanded {
                            icon::CARET_DOWN
                        } else {
                            icon::CARET_RIGHT
                        };
                        let chevron_resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(chevron)
                                        .family(phosphor_family())
                                        .color(theme.fg_muted),
                                )
                                .sense(egui::Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        let aliased = summary.display_name != model;
                        let mut name_label = egui::Label::new(
                            RichText::new(summary.display_name.as_str())
                                .monospace()
                                .color(if is_expanded { theme.fg } else { theme.fg_sec }),
                        )
                        .truncate()
                        .sense(egui::Sense::click());
                        if aliased {
                            name_label = name_label.show_tooltip_when_elided(false);
                        }
                        let id_resp = ui
                            .add(name_label)
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        let id_resp = if aliased {
                            id_resp.on_hover_text(format!("Wire model id: {model}"))
                        } else {
                            id_resp
                        };
                        if summary.is_agent_model {
                            theme.paint_pill(
                                ui,
                                "Active",
                                theme.accent,
                                theme.accent_soft,
                                theme.border,
                            );
                        }
                        if chevron_resp.clicked() || id_resp.clicked() {
                            toggle_clicked = true;
                        }
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if summary.has_override {
                            let remove_btn = theme
                                .quiet_button("Remove model", false)
                                .icon_only(icon::TRASH)
                                .with_accessible_label("Remove model");
                            if ui
                                .add(remove_btn)
                                .on_hover_text("Remove model override from config.toml")
                                .clicked()
                            {
                                actions.push(UiAction::RemoveModel {
                                    provider: provider.to_owned(),
                                    model: model.to_owned(),
                                });
                            }
                        }
                        if !is_expanded {
                            if reasoning_enabled {
                                render_model_spec_chip(ui, theme, "Reasoning");
                            }
                            if img_enabled {
                                render_model_spec_chip(ui, theme, "Image");
                            }
                            if let Some(out) = out_val {
                                render_model_spec_chip(
                                    ui,
                                    theme,
                                    &format!("{} out", format_compact_tokens(out)),
                                );
                            }
                            if let Some(ctx) = ctx_val {
                                render_model_spec_chip(ui, theme, &format_compact_tokens(ctx));
                            }
                        }
                    },
                );

                if toggle_clicked {
                    if is_expanded {
                        actions.push(UiAction::CollapseModel);
                    } else {
                        actions.push(UiAction::SelectModel(model.to_owned()));
                    }
                }

                if !is_expanded {
                    return;
                }

                paint_settings_hairline(ui, theme.hairline);

                // Local display alias (ADR 0004): never sent to the provider.
                let alias_row = find("display_name").cloned();
                if let Some(row) = &alias_row {
                    self.render_model_alias_field(ui, theme, row, model, actions);
                }

                // Row 1: 2-column Context window & Max output tokens.
                let ctx_row = find("context_window").cloned();
                let out_row = find("max_output_tokens").cloned();
                if ui.available_width() >= 480.0 {
                    let col_w = ((ui.available_width() - 16.0) * 0.5).max(160.0);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 16.0;
                        ui.allocate_ui_with_layout(
                            egui::vec2(col_w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_min_width(col_w);
                                if let Some(row) = &ctx_row {
                                    self.render_compact_numeric_field(
                                        ui,
                                        theme,
                                        "Context window",
                                        row,
                                        actions,
                                    );
                                }
                            },
                        );
                        ui.allocate_ui_with_layout(
                            egui::vec2(col_w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_min_width(col_w);
                                if let Some(row) = &out_row {
                                    self.render_compact_numeric_field(
                                        ui,
                                        theme,
                                        "Max output tokens",
                                        row,
                                        actions,
                                    );
                                }
                            },
                        );
                    });
                } else {
                    if let Some(row) = &ctx_row {
                        self.render_compact_numeric_field(
                            ui,
                            theme,
                            "Context window",
                            row,
                            actions,
                        );
                    }
                    if let Some(row) = &out_row {
                        self.render_compact_numeric_field(
                            ui,
                            theme,
                            "Max output tokens",
                            row,
                            actions,
                        );
                    }
                }

                // Row 2: Compact Input types & Capabilities (descriptions live in hover tooltips).
                let image_row = find("image_input").cloned();
                let tool_row = find("tool_calling").cloned();
                let rlm_row = find("rlm_enabled").cloned();
                let replay_row = find("reasoning_replay").cloned();

                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 24.0;
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.label(RichText::new("Input types").small().color(theme.fg_muted));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().interact_size.y = 20.0;
                            ui.spacing_mut().item_spacing.x = 10.0;
                            let mut text = true;
                            ui.add_enabled(false, egui::Checkbox::new(&mut text, "Text"));
                            if let Some(row) = &image_row {
                                render_compact_bool_toggle(ui, theme, "Image", row, actions);
                            }
                        });
                    });

                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.label(RichText::new("Capabilities").small().color(theme.fg_muted));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().interact_size.y = 20.0;
                            ui.spacing_mut().item_spacing.x = 12.0;
                            if let Some(row) = &tool_row {
                                render_compact_bool_toggle(ui, theme, "Tool calling", row, actions);
                            }
                            if let Some(row) = &rlm_row {
                                render_compact_bool_toggle(ui, theme, "RLM subagent", row, actions);
                            }
                            if let Some(row) = &replay_row {
                                render_compact_enum_selector(
                                    ui,
                                    theme,
                                    "Reasoning replay",
                                    row,
                                    actions,
                                );
                            }
                        });
                    });
                });

                for row in [&image_row, &tool_row, &rlm_row, &replay_row]
                    .into_iter()
                    .flatten()
                {
                    render_row_alerts(ui, theme, row);
                }

                // Row 3: DeepSeek-style Reasoning levels section with sleek toggle switch.
                paint_settings_hairline(ui, theme.hairline);
                let supported_row = find("reasoning.supported").cloned();
                let levels_row = find("reasoning.levels").cloned();
                let default_row = find("reasoning.default").cloned();
                if let Some(supported) = &supported_row {
                    self.render_reasoning_section(
                        ui,
                        theme,
                        supported,
                        levels_row.as_ref(),
                        default_row.as_ref(),
                        actions,
                    );
                }
            });
    }

    /// Renders the per-model display alias editor plus the exact wire id when they differ.
    fn render_model_alias_field(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        wire_id: &str,
        actions: &mut Vec<UiAction>,
    ) {
        let initial = match &row.control {
            RowControl::Text { value, .. } => value.clone(),
            _ => row.effective.clone(),
        };
        let path = row.path.clone();
        if !self.dirty_drafts.contains(&path) {
            self.drafts.insert(path.clone(), initial.clone());
        }
        let dirty = self.dirty_drafts.contains(&path);
        let hint = wire_id
            .rsplit('/')
            .next()
            .filter(|segment| !segment.is_empty())
            .unwrap_or(wire_id)
            .to_owned();

        ui.spacing_mut().item_spacing.y = 4.0;
        egui::Sides::new().shrink_left().truncate().show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    RichText::new("Display name")
                        .small()
                        .strong()
                        .color(theme.fg_sec),
                );
                render_provenance_pill(ui, theme, row.provenance);
                render_help_hint(
                    ui,
                    theme,
                    &format!("{}\nDefault: {}", row.help, row.default_text),
                );
            },
            |ui| {
                if row.can_reset
                    && row_differs_from_default(row)
                    && ui
                        .add(
                            theme
                                .quiet_button("Reset", false)
                                .with_accessible_label("Reset display name to default"),
                        )
                        .on_hover_text(format!("Reset to default ({})", row.default_text))
                        .clicked()
                {
                    actions.push(UiAction::ResetField {
                        segments: row.segments.clone(),
                    });
                }
            },
        );

        let mut commit = false;
        let apply_reserve = if dirty { 58.0 } else { 0.0 };
        let input_w = (ui.available_width() - apply_reserve).max(96.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let draft = self
                .drafts
                .entry(path.clone())
                .or_insert_with(|| initial.clone());
            let resp = ui.add_enabled(
                row.editable,
                egui::TextEdit::singleline(draft)
                    .hint_text(hint)
                    .desired_width(input_w),
            );
            if resp.changed() {
                self.dirty_drafts.insert(path.clone());
            }
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (enter || resp.lost_focus()) && self.dirty_drafts.contains(&path) {
                commit = true;
            }
            if dirty
                && ui
                    .add_enabled(row.editable, theme.secondary_button("Apply"))
                    .clicked()
            {
                commit = true;
            }
        });
        if commit {
            let raw = self.drafts.get(&path).cloned().unwrap_or_default();
            if raw.trim() != initial.trim() {
                actions.push(UiAction::SetFieldText {
                    segments: row.segments.clone(),
                    raw,
                });
            } else {
                self.dirty_drafts.remove(&path);
            }
        }
        if row.effective != wire_id {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new("Wire model id").small().color(theme.fg_muted));
                ui.add(
                    egui::Label::new(
                        RichText::new(wire_id)
                            .monospace()
                            .small()
                            .color(theme.fg_sec),
                    )
                    .selectable(true)
                    .wrap(),
                );
            });
        }
        render_row_alerts(ui, theme, row);
    }

    fn render_compact_numeric_field(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        label: &str,
        row: &SettingRow,
        actions: &mut Vec<UiAction>,
    ) {
        let initial = match row.control {
            RowControl::Integer { value, .. } => value.to_string(),
            _ => row.effective.clone(),
        };
        let path = row.path.clone();
        if !self.dirty_drafts.contains(&path) {
            self.drafts.insert(path.clone(), initial.clone());
        }
        let dirty = self.dirty_drafts.contains(&path);

        ui.spacing_mut().item_spacing.y = 4.0;
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new(label).small().strong().color(theme.fg_sec));
                render_provenance_pill(ui, theme, row.provenance);
                render_help_hint(
                    ui,
                    theme,
                    &format!("{}\nDefault: {}", row.help, row.default_text),
                );
            },
            |ui| {
                if row.can_reset
                    && row_differs_from_default(row)
                    && ui
                        .add(
                            theme
                                .quiet_button("Reset", false)
                                .with_accessible_label(format!("Reset {label} to default")),
                        )
                        .on_hover_text(format!("Reset to default ({})", row.default_text))
                        .clicked()
                {
                    actions.push(UiAction::ResetField {
                        segments: row.segments.clone(),
                    });
                }
            },
        );

        let mut commit = false;
        let apply_reserve = if dirty { 58.0 } else { 0.0 };
        let input_w = (ui.available_width() - apply_reserve).max(96.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let draft = self
                .drafts
                .entry(path.clone())
                .or_insert_with(|| initial.clone());
            let resp = ui.add_enabled(
                row.editable,
                egui::TextEdit::singleline(draft)
                    .font(egui::TextStyle::Monospace)
                    .desired_width(input_w),
            );
            if resp.changed() {
                self.dirty_drafts.insert(path.clone());
            }
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (enter || resp.lost_focus()) && self.dirty_drafts.contains(&path) {
                commit = true;
            }
            if dirty
                && ui
                    .add_enabled(row.editable, theme.secondary_button("Apply"))
                    .clicked()
            {
                commit = true;
            }
        });

        if commit {
            let raw = self.drafts.get(&path).cloned().unwrap_or_default();
            if raw.trim() != initial {
                actions.push(UiAction::SetFieldText {
                    segments: row.segments.clone(),
                    raw,
                });
            } else {
                self.dirty_drafts.remove(&path);
            }
        }
        render_row_alerts(ui, theme, row);
    }

    fn render_reasoning_section(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        supported_row: &SettingRow,
        levels_row: Option<&SettingRow>,
        default_row: Option<&SettingRow>,
        actions: &mut Vec<UiAction>,
    ) {
        let enabled = matches!(supported_row.control, RowControl::Bool { value: true });
        let levels: Vec<String> = levels_row
            .and_then(|row| match &row.control {
                RowControl::StringList { values } => Some(values.clone()),
                _ => None,
            })
            .unwrap_or_default();

        let mut toggled_to: Option<bool> = None;
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new("Reasoning levels").strong().color(theme.fg));
                render_provenance_pill(ui, theme, supported_row.provenance);
                render_help_hint(
                    ui,
                    theme,
                    "Enable reasoning effort levels for this model. Toggle off to disable reasoning controls.",
                );
                if supported_row.can_reset
                    && row_differs_from_default(supported_row)
                    && ui
                        .add(
                            theme
                                .quiet_button("Reset", false)
                                .with_accessible_label("Reset reasoning to default"),
                        )
                        .on_hover_text(format!("Reset to default ({})", supported_row.default_text))
                        .clicked()
                {
                    actions.push(UiAction::ResetField {
                        segments: supported_row.segments.clone(),
                    });
                }
            },
            |ui| {
                let mut next = enabled;
                if render_toggle_switch(
                    ui,
                    theme,
                    &mut next,
                    supported_row.editable,
                    "Reasoning supported",
                )
                .changed()
                {
                    toggled_to = Some(next);
                }
            },
        );

        if let Some(next_enabled) = toggled_to {
            if next_enabled {
                if levels.is_empty()
                    && let Some(levels_row) = levels_row
                {
                    // Turning Reasoning ON seeds clean starter levels in one click rather than
                    // rejecting with an empty-levels validation error.
                    actions.push(UiAction::SetFieldList {
                        segments: levels_row.segments.clone(),
                        values: vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()],
                    });
                } else {
                    actions.push(UiAction::SetFieldBool {
                        segments: supported_row.segments.clone(),
                        value: true,
                    });
                }
            } else {
                actions.push(UiAction::SetFieldBool {
                    segments: supported_row.segments.clone(),
                    value: false,
                });
            }
        }

        render_row_alerts(ui, theme, supported_row);

        if !enabled {
            return;
        }

        let Some(levels_row) = levels_row else {
            return;
        };

        // Compact header: `Level` on left, inline `Default level` selector on right.
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new("Levels").small().color(theme.fg_muted));
                render_provenance_pill(ui, theme, levels_row.provenance);
            },
            |ui| {
                if let Some(default_row) = default_row {
                    let selected = match &default_row.control {
                        RowControl::Text { value, .. } => value.clone(),
                        _ => String::new(),
                    };
                    let mut current = selected.clone();
                    ui.spacing_mut().item_spacing.x = 6.0;
                    // `egui::Sides` right slot lays out right-to-left, so emit the ComboBox first
                    // to render `Default level  [combo ▾]` visually left-to-right.
                    ui.add_enabled_ui(default_row.editable, |ui| {
                        egui::ComboBox::from_id_salt(default_row.path.as_str())
                            .width(128.0)
                            .selected_text(if current.is_empty() {
                                "(model default)".to_owned()
                            } else {
                                current.clone()
                            })
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(current.is_empty(), "(model default)")
                                    .clicked()
                                {
                                    current.clear();
                                }
                                for option in &levels {
                                    if ui.selectable_label(&current == option, option).clicked() {
                                        current = option.clone();
                                    }
                                }
                            });
                    });
                    ui.label(RichText::new("Default level").small().color(theme.fg_muted));
                    if current != selected {
                        actions.push(UiAction::SetFieldText {
                            segments: default_row.segments.clone(),
                            raw: current,
                        });
                    }
                }
            },
        );

        let path = levels_row.path.clone();
        for (index, level) in levels.iter().enumerate() {
            let draft_key = format!("{path}#level-{index}");
            let mut commit = false;
            let mut removed = false;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if !self.dirty_drafts.contains(&draft_key) {
                    self.drafts.insert(draft_key.clone(), level.clone());
                }
                let draft = self
                    .drafts
                    .entry(draft_key.clone())
                    .or_insert_with(|| level.clone());
                let field_w = (ui.available_width() - 34.0).clamp(120.0, 260.0);
                let response = ui.add_enabled(
                    levels_row.editable,
                    egui::TextEdit::singleline(draft)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(field_w),
                );
                if response.changed() {
                    self.dirty_drafts.insert(draft_key.clone());
                }
                if response.lost_focus() && self.dirty_drafts.contains(&draft_key) {
                    commit = true;
                }
                let remove_btn = theme
                    .quiet_button("Remove", false)
                    .icon_only(icon::TRASH)
                    .with_accessible_label("Remove");
                if ui
                    .add_enabled(levels_row.editable, remove_btn)
                    .on_hover_text("Remove level")
                    .clicked()
                {
                    removed = true;
                    let mut values = levels.clone();
                    values.remove(index);
                    if values.is_empty() {
                        actions.push(UiAction::SetFieldBool {
                            segments: supported_row.segments.clone(),
                            value: false,
                        });
                    } else {
                        actions.push(UiAction::SetFieldList {
                            segments: levels_row.segments.clone(),
                            values,
                        });
                    }
                }
            });
            if commit && !removed {
                let edited = self.drafts.get(&draft_key).cloned().unwrap_or_default();
                let mut values = levels.clone();
                if let Some(slot) = values.get_mut(index) {
                    *slot = edited.trim().to_owned();
                }
                values.retain(|value| !value.is_empty());
                if values != levels && !values.is_empty() {
                    actions.push(UiAction::SetFieldList {
                        segments: levels_row.segments.clone(),
                        values,
                    });
                } else {
                    self.dirty_drafts.remove(&draft_key);
                }
            }
        }

        let new_key = format!("{path}#new");
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let draft = self.drafts.entry(new_key.clone()).or_default();
            let field_w = (ui.available_width() - 140.0).clamp(200.0, 280.0);
            let resp = ui.add_enabled(
                levels_row.editable,
                egui::TextEdit::singleline(draft)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("New level (e.g. max)")
                    .desired_width(field_w),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let value = draft.trim().to_owned();
            let clicked = ui
                .add_enabled(
                    levels_row.editable,
                    theme.secondary_button("Add level").with_icon(icon::PLUS),
                )
                .clicked();
            if (clicked || enter) && !value.is_empty() {
                let mut values = levels.clone();
                values.push(value);
                actions.push(UiAction::SetFieldList {
                    segments: levels_row.segments.clone(),
                    values,
                });
            }
        });

        render_row_alerts(ui, theme, levels_row);
        if let Some(default_row) = default_row {
            render_row_alerts(ui, theme, default_row);
        }
    }

    pub(super) fn render_model_picker(
        &mut self,
        ctx: &egui::Context,
        theme: &HarutalTheme,
        actions: &mut Vec<UiAction>,
    ) {
        let Some(picker) = self.model_picker() else {
            return;
        };
        let provider = picker.provider.clone();
        let provider_name = self
            .config()
            .providers
            .get(&provider)
            .map(|config| config.effective_display_name(&provider).to_owned())
            .unwrap_or_else(|| provider.to_string());
        let status_text = self.refresh_status_text();
        let error_text = self
            .field_errors
            .get(&format!("providers.{provider}"))
            .cloned();
        let entries = self.model_picker_entries();
        let selection_count = self.model_picker_selection_count();
        let running = matches!(self.refresh, RefreshState::Running { .. });
        let editable = self.writes_blocked_reason().is_none();
        let mut next_query = self.model_picker_query().to_owned();
        let mut query_changed = false;
        let screen_width = ctx.content_rect().width();
        egui::Modal::new(egui::Id::unique("harutal-model-picker")).show(ctx, |ui| {
            ui.set_min_width((screen_width - 64.0).clamp(300.0, 680.0));
            ui.set_max_width((screen_width - 32.0).clamp(320.0, 720.0));
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label(
                RichText::new("Add models")
                    .strong()
                    .size(15.0)
                    .color(theme.fg),
            );
            ui.label(
                RichText::new(format!("Provider: {provider_name}"))
                    .small()
                    .color(theme.fg_muted),
            );
            ui.horizontal(|ui| {
                ui.label(RichText::new("Search").color(theme.fg_sec));
                let search_width = (ui.available_width() - 24.0).clamp(120.0, 340.0);
                let response = ui.add(
                    egui::TextEdit::singleline(&mut next_query)
                        .hint_text("Search models")
                        .desired_width(search_width),
                );
                if response.changed() {
                    query_changed = true;
                }
            });
            if !status_text.is_empty() {
                ui.label(RichText::new(&status_text).small().color(theme.fg_muted));
            }
            if let Some(error) = &error_text {
                ui.add(
                    egui::Label::new(RichText::new(error).small().color(theme.danger)).wrap(),
                );
            }
            if running && ui.add(theme.danger_button("Cancel refresh")).clicked() {
                actions.push(UiAction::CancelRefresh);
            }
            if entries.is_empty() {
                ui.label(
                    RichText::new(
                        "No discovered models match the search. Use Refresh models to fetch the provider's list.",
                    )
                    .small()
                    .color(theme.fg_muted),
                );
            } else {
                let row_height = ui.spacing().interact_size.y + 6.0;
                egui::ScrollArea::vertical()
                    .id_salt("harutal_model_picker_list")
                    .max_height(300.0)
                    .auto_shrink([false, true])
                    .show_rows(ui, row_height, entries.len(), |ui, range| {
                        for index in range {
                            let entry = &entries[index];
                            ui.allocate_ui_with_layout(
                                egui::vec2(ui.available_width(), row_height),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    egui::Sides::new()
                                        .height(row_height)
                                        .shrink_left()
                                        .truncate()
                                        .show(
                                            ui,
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                if entry.added {
                                                    ui.label(
                                                        RichText::new("Added")
                                                            .small()
                                                            .color(theme.fg_muted),
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(entry.id.as_ref())
                                                                .monospace()
                                                                .color(theme.fg_sec),
                                                        )
                                                        .truncate(),
                                                    );
                                                } else {
                                                    let mut checked = entry.selected;
                                                    if ui
                                                        .add_enabled(
                                                            editable,
                                                            egui::Checkbox::new(
                                                                &mut checked,
                                                                entry.id.as_ref(),
                                                            ),
                                                        )
                                                        .on_hover_text(entry.id.as_ref())
                                                        .changed()
                                                    {
                                                        actions.push(UiAction::TogglePickerModel {
                                                            model: entry.id.to_string(),
                                                        });
                                                    }
                                                }
                                            },
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                // `Sides` lays out the right slot right-to-left.
                                                if entry.reasoning {
                                                    render_model_spec_chip(ui, theme, "Reasoning");
                                                }
                                                if entry.image_input == Some(true) {
                                                    render_model_spec_chip(ui, theme, "Image");
                                                }
                                                if let Some(output) = entry.max_output_tokens {
                                                    render_model_spec_chip(
                                                        ui,
                                                        theme,
                                                        &format!(
                                                            "{} out",
                                                            format_compact_tokens(output)
                                                        ),
                                                    );
                                                }
                                                if let Some(context) = entry.context_window {
                                                    render_model_spec_chip(
                                                        ui,
                                                        theme,
                                                        &format_compact_tokens(context),
                                                    );
                                                }
                                            },
                                        );
                                },
                            );
                        }
                    });
            }
            ui.horizontal(|ui| {
                let label = if selection_count == 0 {
                    "Add selected".to_owned()
                } else {
                    format!("Add selected ({selection_count})")
                };
                let can_add = selection_count > 0 && editable;
                let add_button = if can_add {
                    theme.primary_button(&label)
                } else {
                    theme.disabled_primary_button(&label)
                };
                if ui.add_enabled(can_add, add_button).clicked() {
                    actions.push(UiAction::ConfirmModelPicker);
                }
                if ui.add(theme.secondary_button("Cancel")).clicked() {
                    actions.push(UiAction::CloseModelPicker);
                }
            });
        });
        if query_changed {
            self.set_model_picker_query(&next_query);
        }
    }
}

fn render_provider_combo(
    ui: &mut egui::Ui,
    providers: &[ProviderSummary],
    selected_provider: Option<&ProviderId>,
    id_salt: &str,
    actions: &mut Vec<UiAction>,
) {
    let selected_label = selected_provider
        .and_then(|id| {
            providers
                .iter()
                .find(|summary| &summary.id == id)
                .map(|summary| summary.display_name.clone())
        })
        .unwrap_or_else(|| "No provider configured".to_owned());
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(selected_label)
        .show_ui(ui, |ui| {
            for summary in providers {
                let selected = selected_provider == Some(&summary.id);
                if ui
                    .selectable_label(selected, &summary.display_name)
                    .clicked()
                {
                    actions.push(UiAction::SelectProvider(summary.id.to_string()));
                }
            }
        });
}

fn render_compact_bool_toggle(
    ui: &mut egui::Ui,
    theme: &HarutalTheme,
    label: &str,
    row: &SettingRow,
    actions: &mut Vec<UiAction>,
) {
    let RowControl::Bool { value } = row.control else {
        return;
    };
    let mut checked = value;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        let resp = ui
            .add_enabled(row.editable, egui::Checkbox::new(&mut checked, label))
            .on_hover_text(format!("{}\nDefault: {}", row.help, row.default_text));
        if resp.changed() {
            actions.push(UiAction::SetFieldBool {
                segments: row.segments.clone(),
                value: checked,
            });
        }
        if row.provenance != Provenance::Default {
            render_provenance_pill(ui, theme, row.provenance);
        }
        if row.can_reset
            && row_differs_from_default(row)
            && ui
                .add(
                    theme
                        .quiet_button("Reset", false)
                        .with_accessible_label(format!("Reset {label} to default")),
                )
                .on_hover_text(format!("Reset to default ({})", row.default_text))
                .clicked()
        {
            actions.push(UiAction::ResetField {
                segments: row.segments.clone(),
            });
        }
    });
}

fn render_compact_enum_selector(
    ui: &mut egui::Ui,
    theme: &HarutalTheme,
    label: &str,
    row: &SettingRow,
    actions: &mut Vec<UiAction>,
) {
    let RowControl::Enum { options, selected } = &row.control else {
        return;
    };
    let mut current = selected.clone();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        ui.label(label);
        ui.add_enabled_ui(row.editable, |ui| {
            egui::ComboBox::from_id_salt(row.path.as_str())
                .selected_text(current.clone())
                .show_ui(ui, |ui| {
                    for option in options {
                        if ui.selectable_label(&current == option, option).clicked() {
                            current = option.clone();
                        }
                    }
                });
        })
        .response
        .on_hover_text(format!("{}\nDefault: {}", row.help, row.default_text));
        if row.provenance != Provenance::Default {
            render_provenance_pill(ui, theme, row.provenance);
        }
        if row.can_reset
            && row_differs_from_default(row)
            && ui
                .add(
                    theme
                        .quiet_button("Reset", false)
                        .with_accessible_label(format!("Reset {label} to default")),
                )
                .on_hover_text(format!("Reset to default ({})", row.default_text))
                .clicked()
        {
            actions.push(UiAction::ResetField {
                segments: row.segments.clone(),
            });
        }
    });
    if current != *selected {
        actions.push(UiAction::SetFieldEnum {
            segments: row.segments.clone(),
            value: current,
        });
    }
}

fn render_model_spec_chip(ui: &mut egui::Ui, theme: &HarutalTheme, text: &str) {
    egui::Frame::new()
        .fill(theme.code_bg)
        .stroke(egui::Stroke::new(1.0, theme.hairline))
        .corner_radius(egui::CornerRadius::same(3))
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .small()
                    .monospace()
                    .color(theme.fg_muted),
            );
        });
}

fn render_help_hint(ui: &mut egui::Ui, theme: &HarutalTheme, tooltip: &str) {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(15.0, 15.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let center = rect.center();
        painter.circle_stroke(
            center,
            6.5,
            egui::Stroke::new(
                1.0,
                if resp.hovered() {
                    theme.fg_sec
                } else {
                    theme.border_strong
                },
            ),
        );
        let galley = painter.layout_no_wrap(
            "?".to_owned(),
            egui::FontId::proportional(10.0),
            if resp.hovered() {
                theme.fg
            } else {
                theme.fg_muted
            },
        );
        painter.galley(
            center - galley.size() * 0.5,
            galley,
            if resp.hovered() {
                theme.fg
            } else {
                theme.fg_muted
            },
        );
    }
    resp.on_hover_text(tooltip);
}

fn render_toggle_switch(
    ui: &mut egui::Ui,
    theme: &HarutalTheme,
    on: &mut bool,
    enabled: bool,
    accessible_label: &str,
) -> egui::Response {
    let desired = egui::vec2(34.0, 18.0);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(desired, sense);
    if enabled && resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let checked = *on;
    resp.widget_info(move || {
        egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, checked, accessible_label)
    });
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let radius = rect.height() * 0.5;
        let track_fill = if !enabled {
            theme.btn_bg
        } else if *on {
            theme.accent
        } else {
            theme.code_bg
        };
        let track_stroke = if *on && enabled {
            theme.accent
        } else if resp.hovered() && enabled {
            theme.border_strong
        } else {
            theme.border
        };
        painter.rect_filled(rect, radius, track_fill);
        painter.rect_stroke(
            rect,
            radius,
            egui::Stroke::new(1.0, track_stroke),
            egui::StrokeKind::Inside,
        );
        let thumb_r = radius - 3.0;
        let thumb_x = if *on {
            rect.right() - radius
        } else {
            rect.left() + radius
        };
        let thumb_color = if *on {
            theme.accent_fg
        } else if enabled {
            theme.fg_sec
        } else {
            theme.fg_muted
        };
        painter.circle_filled(egui::pos2(thumb_x, rect.center().y), thumb_r, thumb_color);
    }
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

fn render_row_alerts(ui: &mut egui::Ui, theme: &HarutalTheme, row: &SettingRow) {
    if let Some(error) = &row.validation_error {
        ui.add(egui::Label::new(RichText::new(error).small().color(theme.danger)).wrap());
    }
    if let Some(warning) = &row.warning {
        ui.add(egui::Label::new(RichText::new(warning).small().color(theme.warn)).wrap());
    }
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let m = tokens as f64 / 1_000_000.0;
        if (m - m.round()).abs() < 0.005 {
            format!("{}M", m.round() as u64)
        } else {
            format!("{m:.2}M")
        }
    } else if tokens >= 1_000 {
        let k = tokens as f64 / 1_000.0;
        if (k - k.round()).abs() < 0.05 {
            format!("{}K", k.round() as u64)
        } else {
            format!("{k:.1}K")
        }
    } else {
        tokens.to_string()
    }
}
