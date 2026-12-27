//! Provider, model selector, model parameter editor, and model picker rendering.

use super::ui::*;
use super::*;

impl SettingsState {
    pub(super) fn render_provider_model(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        actions: &mut Vec<UiAction>,
    ) {
        let providers = self.providers();
        let selected_provider = self.selected_provider.clone();
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Provider").strong().color(theme.fg));
            let selected_label = selected_provider
                .as_ref()
                .and_then(|id| {
                    providers
                        .iter()
                        .find(|summary| &summary.id == id)
                        .map(|summary| summary.display_name.clone())
                })
                .unwrap_or_else(|| "No provider configured".to_owned());
            egui::ComboBox::from_id_salt("settings_provider_select")
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    for summary in &providers {
                        let selected = selected_provider.as_ref() == Some(&summary.id);
                        if ui
                            .selectable_label(selected, &summary.display_name)
                            .clicked()
                        {
                            actions.push(UiAction::SelectProvider(summary.id.to_string()));
                        }
                    }
                });
            if ui.add(theme.secondary_button("Add provider")).clicked() {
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
        if self.add_provider_open {
            self.render_add_provider_form(ui, theme, actions);
        }
        let Some(provider) = selected_provider else {
            ui.label(
                RichText::new("No provider configured yet. Add one to select a model.")
                    .color(theme.fg_muted),
            );
            return;
        };
        let rows = self.provider_rows(provider.as_ref());
        for row in &rows {
            self.render_row(ui, theme, row, actions);
        }
        let models = self.models_for_provider(provider.as_ref());
        let selected_model = self.selected_model.clone();
        ui.add_space(6.0);
        paint_settings_hairline(ui, theme.border);
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Model").strong().color(theme.fg));
            let selected_label = selected_model
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "No model".to_owned());
            egui::ComboBox::from_id_salt("settings_model_select")
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    for summary in &models {
                        let selected = selected_model.as_ref() == Some(&summary.id);
                        if ui.selectable_label(selected, summary.id.as_ref()).clicked() {
                            actions.push(UiAction::SelectModel(summary.id.to_string()));
                        }
                    }
                });
            ui.add(egui::TextEdit::singleline(&mut self.new_model).hint_text("model id"));
            if ui.add(theme.secondary_button("Add model")).clicked() {
                actions.push(UiAction::AddModel {
                    provider: provider.to_string(),
                });
            }
            let running = matches!(self.refresh, RefreshState::Running { .. });
            if ui
                .add_enabled(!running, theme.secondary_button("Refresh models"))
                .clicked()
            {
                actions.push(UiAction::RefreshModels {
                    provider: provider.to_string(),
                });
            }
            if running && ui.add(theme.danger_button("Cancel refresh")).clicked() {
                actions.push(UiAction::CancelRefresh);
            }
        });
        ui.label(
            RichText::new(self.refresh_status_text())
                .small()
                .color(theme.fg_muted),
        );
        if let Some(model) = selected_model {
            self.render_model_editor(ui, theme, provider.as_ref(), model.as_ref(), actions);
        } else {
            ui.label(
                RichText::new(
                    "No models added yet. Use Refresh models to pick models from the provider, or enter a model id.",
                )
                .small()
                .color(theme.fg_muted),
            );
        }
    }

    pub(super) fn render_model_editor(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        provider: &str,
        model: &str,
        actions: &mut Vec<UiAction>,
    ) {
        let rows = self.model_rows(provider, model);
        let find = |key: &str| -> Option<&SettingRow> {
            let suffix = format!(".{key}");
            rows.iter().find(|row| row.schema_path.ends_with(&suffix))
        };
        let configured = ProviderId::try_new(provider.to_owned())
            .ok()
            .zip(ModelId::try_new(model.to_owned()).ok())
            .is_some_and(|(provider_id, model_id)| {
                self.config()
                    .providers
                    .get(&provider_id)
                    .is_some_and(|provider_config| provider_config.models.contains_key(&model_id))
            });
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(RichText::new("Model parameters").strong().color(theme.fg));
            ui.label(
                RichText::new(model)
                    .monospace()
                    .small()
                    .color(theme.fg_muted),
            );
            if configured && ui.add(theme.quiet_button("Remove model", false)).clicked() {
                actions.push(UiAction::RemoveModel {
                    provider: provider.to_owned(),
                    model: model.to_owned(),
                });
            }
        });

        render_model_group_header(ui, theme, "Context & output");
        if let Some(row) = find("context_window").cloned() {
            self.render_row(ui, theme, &row, actions);
        }
        if let Some(row) = find("max_output_tokens").cloned() {
            self.render_row(ui, theme, &row, actions);
        }

        render_model_group_header(ui, theme, "Input types");
        if let Some(row) = find("image_input").cloned() {
            Self::render_input_types_row(ui, theme, &row, actions);
        }

        render_model_group_header(ui, theme, "Reasoning levels");
        if let Some(row) = find("reasoning.supported").cloned() {
            self.render_row(ui, theme, &row, actions);
        }
        let levels_row = find("reasoning.levels").cloned();
        let levels: Vec<String> = levels_row
            .as_ref()
            .and_then(|row| match &row.control {
                RowControl::StringList { values } => Some(values.clone()),
                _ => None,
            })
            .unwrap_or_default();
        if let Some(row) = &levels_row {
            self.render_reasoning_levels_editor(ui, theme, row, actions);
        }
        if let Some(row) = find("reasoning.default").cloned() {
            Self::render_reasoning_default_row(ui, theme, &row, &levels, actions);
        }

        render_model_group_header(ui, theme, "Capabilities");
        if let Some(row) = find("tool_calling").cloned() {
            self.render_row(ui, theme, &row, actions);
        }
        if let Some(row) = find("reasoning_replay").cloned() {
            self.render_row(ui, theme, &row, actions);
        }
    }

    pub(super) fn render_input_types_row(
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        actions: &mut Vec<UiAction>,
    ) {
        let RowControl::Bool { value } = row.control else {
            return;
        };
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let mut text = true;
            ui.add_enabled(false, egui::Checkbox::new(&mut text, "Text"));
            let mut image = value;
            if ui
                .add_enabled(row.editable, egui::Checkbox::new(&mut image, "Image"))
                .changed()
            {
                actions.push(UiAction::SetFieldBool {
                    segments: row.segments.clone(),
                    value: image,
                });
            }
            render_provenance_pill(ui, theme, row.provenance);
            if row.can_reset
                && ui
                    .add(theme.quiet_button("Reset to default", false))
                    .clicked()
            {
                actions.push(UiAction::ResetField {
                    segments: row.segments.clone(),
                });
            }
        });
        ui.label(RichText::new(row.help).small().color(theme.fg_muted));
        render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
        if let Some(error) = &row.validation_error {
            ui.colored_label(theme.danger, error);
        }
        if let Some(warning) = &row.warning {
            ui.colored_label(theme.warn, warning);
        }
        paint_settings_hairline(ui, theme.hairline);
    }

    pub(super) fn render_reasoning_levels_editor(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        actions: &mut Vec<UiAction>,
    ) {
        let levels: Vec<String> = match &row.control {
            RowControl::StringList { values } => values.clone(),
            _ => Vec::new(),
        };
        let path = row.path.clone();
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(RichText::new("Levels").strong().color(theme.fg));
            render_provenance_pill(ui, theme, row.provenance);
            if row.can_reset
                && ui
                    .add(theme.quiet_button("Reset to default", false))
                    .clicked()
            {
                actions.push(UiAction::ResetField {
                    segments: row.segments.clone(),
                });
            }
        });
        ui.label(RichText::new(row.help).small().color(theme.fg_muted));
        if levels.is_empty() {
            ui.label(
                RichText::new("No reasoning levels yet. Add a level to enable reasoning.")
                    .small()
                    .color(theme.fg_muted),
            );
        }
        for (index, level) in levels.iter().enumerate() {
            let draft_key = format!("{path}#level-{index}");
            let mut commit = false;
            let mut removed = false;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if !self.dirty_drafts.contains(&draft_key) {
                    self.drafts.insert(draft_key.clone(), level.clone());
                }
                let draft = self
                    .drafts
                    .entry(draft_key.clone())
                    .or_insert_with(|| level.clone());
                let response = ui.add_enabled(
                    row.editable,
                    egui::TextEdit::singleline(draft).desired_width(160.0),
                );
                if response.changed() {
                    self.dirty_drafts.insert(draft_key.clone());
                }
                if response.lost_focus() && self.dirty_drafts.contains(&draft_key) {
                    commit = true;
                }
                if ui
                    .add_enabled(row.editable, theme.quiet_button("Remove", false))
                    .clicked()
                {
                    removed = true;
                    let mut values = levels.clone();
                    values.remove(index);
                    actions.push(UiAction::SetFieldList {
                        segments: row.segments.clone(),
                        values,
                    });
                }
            });
            if commit && !removed {
                let edited = self.drafts.get(&draft_key).cloned().unwrap_or_default();
                let mut values = levels.clone();
                if let Some(slot) = values.get_mut(index) {
                    *slot = edited.trim().to_owned();
                }
                values.retain(|value| !value.is_empty());
                if values != levels {
                    actions.push(UiAction::SetFieldList {
                        segments: row.segments.clone(),
                        values,
                    });
                } else {
                    self.dirty_drafts.remove(&draft_key);
                }
            }
        }
        let new_key = format!("{path}#new");
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let draft = self.drafts.entry(new_key.clone()).or_default();
            ui.add_enabled(
                row.editable,
                egui::TextEdit::singleline(draft)
                    .hint_text("New level")
                    .desired_width(160.0),
            );
            let value = draft.trim().to_owned();
            if ui
                .add_enabled(row.editable, theme.secondary_button("Add level"))
                .clicked()
                && !value.is_empty()
            {
                let mut values = levels.clone();
                values.push(value);
                actions.push(UiAction::SetFieldList {
                    segments: row.segments.clone(),
                    values,
                });
            }
        });
        render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
        if let Some(error) = &row.validation_error {
            ui.colored_label(theme.danger, error);
        }
        if let Some(warning) = &row.warning {
            ui.colored_label(theme.warn, warning);
        }
        paint_settings_hairline(ui, theme.hairline);
    }

    pub(super) fn render_reasoning_default_row(
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        levels: &[String],
        actions: &mut Vec<UiAction>,
    ) {
        let selected = match &row.control {
            RowControl::Text { value, .. } => value.clone(),
            _ => String::new(),
        };
        let mut current = selected.clone();
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(RichText::new("Default level").strong().color(theme.fg));
            render_provenance_pill(ui, theme, row.provenance);
            ui.add_enabled_ui(row.editable, |ui| {
                egui::ComboBox::from_id_salt(row.path.as_str())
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
                        for option in levels {
                            if ui.selectable_label(&current == option, option).clicked() {
                                current = option.clone();
                            }
                        }
                    });
            });
            if row.can_reset
                && ui
                    .add(theme.quiet_button("Reset to default", false))
                    .clicked()
            {
                actions.push(UiAction::ResetField {
                    segments: row.segments.clone(),
                });
            }
        });
        ui.label(RichText::new(row.help).small().color(theme.fg_muted));
        render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
        if let Some(error) = &row.validation_error {
            ui.colored_label(theme.danger, error);
        }
        if let Some(warning) = &row.warning {
            ui.colored_label(theme.warn, warning);
        }
        if current != selected {
            actions.push(UiAction::SetFieldText {
                segments: row.segments.clone(),
                raw: current,
            });
        }
        paint_settings_hairline(ui, theme.hairline);
    }

    pub(super) fn render_model_picker(
        &mut self,
        ctx: &egui::Context,
        theme: &HarutalTheme,
        actions: &mut Vec<UiAction>,
    ) {
        let Some(picker) = self.model_picker.as_ref() else {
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
            ui.set_min_width((screen_width - 64.0).clamp(300.0, 520.0));
            ui.set_max_width((screen_width - 32.0).clamp(320.0, 620.0));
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
            ui.label(RichText::new(&status_text).small().color(theme.fg_muted));
            if let Some(error) = &error_text {
                ui.colored_label(theme.danger, error);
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
                                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                    if entry.added {
                                        ui.label(
                                            RichText::new("Added")
                                                .small()
                                                .color(theme.fg_muted),
                                        );
                                        ui.label(
                                            RichText::new(entry.id.as_ref())
                                                .monospace()
                                                .color(theme.fg_sec),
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
                                            .changed()
                                        {
                                            actions.push(UiAction::TogglePickerModel {
                                                model: entry.id.to_string(),
                                            });
                                        }
                                    }
                                    let mut meta = Vec::new();
                                    if let Some(context) = entry.context_window {
                                        meta.push(format!("context {}", format_count(context)));
                                    }
                                    if let Some(output) = entry.max_output_tokens {
                                        meta.push(format!("output {}", format_count(output)));
                                    }
                                    if entry.image_input == Some(true) {
                                        meta.push("image".to_owned());
                                    }
                                    if entry.reasoning {
                                        meta.push("reasoning".to_owned());
                                    }
                                    if !meta.is_empty() {
                                        ui.label(
                                            RichText::new(meta.join("  "))
                                                .small()
                                                .color(theme.fg_muted),
                                        );
                                    }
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
                if ui
                    .add_enabled(
                        selection_count > 0 && editable,
                        theme.primary_button(&label),
                    )
                    .clicked()
                {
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
