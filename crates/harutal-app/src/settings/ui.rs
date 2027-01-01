//! Settings panel rendering.

use super::apply::*;
use super::helpers::*;
use super::*;

impl SettingsState {
    /// Renders the Settings panel into `ui`.
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        self.ui_with_tooltip_mode(ui, TooltipLockMode::DwellAndMiddleClick);
    }

    /// Renders the centered, hairline-divided Settings panel with live OS theme & tooltip metadata.
    pub fn ui_with_tooltip_mode(&mut self, ui: &mut egui::Ui, tooltip_mode: TooltipLockMode) {
        let theme = HarutalTheme::from_ctx_arc(ui.ctx());
        let mut actions = Vec::new();
        let current_tab = self.tab;
        ui.add_space(6.0);
        centered_column(ui, SETTINGS_MAX_WIDTH, 12.0, |ui| {
            let strip_top = ui.cursor().top();
            let strip_x = ui.available_rect_before_wrap().x_range();
            ui.painter().hline(
                strip_x,
                strip_top + 34.0 - 0.5,
                egui::Stroke::new(1.0, theme.hairline),
            );
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 34.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for tab in SettingsTab::ALL {
                        if theme
                            .tab_button(ui, tab.title(), current_tab == tab)
                            .clicked()
                        {
                            actions.push(UiAction::SelectTab(tab));
                        }
                    }
                },
            );
            if self.read_only {
                ui.colored_label(
                    theme.danger,
                    "Configuration is read-only (newer schema version); edits are disabled.",
                );
            }
            if let Some(error) = &self.load_error {
                ui.colored_label(theme.danger, format!("Configuration error: {error}"));
            }
            if !self.diagnostics.is_empty() {
                egui::CollapsingHeader::new(format!("Diagnostics ({})", self.diagnostics.len()))
                    .show(ui, |ui| {
                        for diagnostic in &self.diagnostics {
                            ui.label(format!("{}: {}", diagnostic.path, diagnostic.message));
                        }
                    });
            }
        });
        egui::ScrollArea::vertical()
            .id_salt("harutal_settings_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                centered_column(ui, SETTINGS_MAX_WIDTH, 12.0, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    self.render_current_tab(ui, &theme, tooltip_mode, &mut actions);
                    ui.add_space(16.0);
                });
            });
        self.render_confirmation(ui.ctx(), &theme, &mut actions);
        self.render_model_picker(ui.ctx(), &theme, &mut actions);
        for action in actions {
            self.apply_ui_action(action);
        }
    }

    /// Renders the pending settings confirmation modal and applies the chosen action.
    ///
    /// Inline controls such as the composer's model selector can raise a mid-session
    /// confirmation without opening Settings, so the dialog renders over the current screen.
    pub fn render_pending_confirmation(&mut self, ctx: &egui::Context) {
        if self.pending.is_none() {
            return;
        }
        let theme = HarutalTheme::from_ctx_arc(ctx);
        let mut actions = Vec::new();
        self.render_confirmation(ctx, &theme, &mut actions);
        for action in actions {
            self.apply_ui_action(action);
        }
    }

    fn render_current_tab(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        tooltip_mode: TooltipLockMode,
        actions: &mut Vec<UiAction>,
    ) {
        match self.tab {
            SettingsTab::Providers => self.render_providers_tab(ui, theme, actions),
            SettingsTab::Models => self.render_models_tab(ui, theme, actions),
            SettingsTab::Agent
            | SettingsTab::Permissions
            | SettingsTab::Compaction
            | SettingsTab::Limits
            | SettingsTab::Daemon => {
                if self.tab == SettingsTab::Compaction {
                    self.render_compaction_preview(ui, theme);
                }
                let rows = self.static_rows(self.tab);
                for row in &rows {
                    self.render_row(ui, theme, row, actions);
                }
            }
            SettingsTab::DataAbout => self.render_data_about(ui, theme, tooltip_mode, actions),
        }
    }

    pub(super) fn render_add_provider_form(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        actions: &mut Vec<UiAction>,
    ) {
        let Some(SettingsDialog::AddProvider(draft)) = self.dialog.as_mut() else {
            return;
        };
        egui::Frame::new()
            .fill(theme.view_alt)
            .stroke(egui::Stroke::new(1.0, theme.border))
            .corner_radius(egui::CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.strong("Add provider");
                ui.horizontal(|ui| {
                    ui.label("Provider id");
                    ui.add(egui::TextEdit::singleline(&mut draft.id));
                });
                ui.horizontal(|ui| {
                    ui.label("Display name");
                    ui.add(egui::TextEdit::singleline(&mut draft.display_name));
                });
                ui.horizontal(|ui| {
                    ui.label("Base URL");
                    ui.add(egui::TextEdit::singleline(&mut draft.base_url));
                });
                ui.horizontal(|ui| {
                    ui.label("API protocol");
                    egui::ComboBox::from_id_salt("settings_new_provider_api")
                        .selected_text(draft.api.clone())
                        .show_ui(ui, |ui| {
                            for option in ["responses", "chat_completions"] {
                                if ui.selectable_label(draft.api == option, option).clicked() {
                                    draft.api = option.to_owned();
                                }
                            }
                        });
                });
                ui.horizontal(|ui| {
                    ui.label("Response state");
                    let stateful_enabled = draft.api == "responses";
                    ui.add_enabled_ui(stateful_enabled, |ui| {
                        egui::ComboBox::from_id_salt("settings_new_provider_state")
                            .selected_text(draft.response_state.clone())
                            .show_ui(ui, |ui| {
                                for option in ["autodetect", "stateless", "stateful"] {
                                    if ui
                                        .selectable_label(draft.response_state == option, option)
                                        .clicked()
                                    {
                                        draft.response_state = option.to_owned();
                                    }
                                }
                            });
                    });
                    if !stateful_enabled {
                        draft.response_state = "stateless".to_owned();
                    }
                });
                let derived_env = if draft.id.trim().is_empty() {
                    "<PROVIDER_ID>_API_KEY".to_owned()
                } else {
                    derive_provider_env_var(draft.id.trim()).to_string()
                };
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut draft.use_env_var, "Use environment variable");
                    ui.label(
                        RichText::new(&derived_env)
                            .monospace()
                            .small()
                            .color(theme.accent),
                    );
                });
                if !draft.use_env_var {
                    ui.horizontal(|ui| {
                        ui.label("API key");
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.api_key)
                                .password(true)
                                .hint_text("Optional — save now or later"),
                        );
                    });
                }
                ui.horizontal(|ui| {
                    if ui.add(theme.primary_button("Create provider")).clicked() {
                        actions.push(UiAction::AddProvider);
                    }
                    if ui.add(theme.secondary_button("Cancel")).clicked() {
                        actions.push(UiAction::ToggleAddProvider);
                    }
                });
            });
    }

    pub(super) fn refresh_status_text(&self) -> String {
        match &self.refresh {
            RefreshState::Idle => String::new(),
            RefreshState::Running { .. } => "Refreshing models…".to_owned(),
            RefreshState::Succeeded { count, .. } => format!("Discovered {count} model(s)"),
            RefreshState::Failed { message, .. } => format!("Refresh failed: {message}"),
            RefreshState::Cancelled { .. } => "Refresh cancelled".to_owned(),
        }
    }

    fn render_compaction_preview(&self, ui: &mut egui::Ui, theme: &HarutalTheme) {
        let preview = self.compaction_preview();
        let policy = self.config().compaction_policy().unwrap_or_default();
        ui.add_space(8.0);
        egui::Frame::new()
            .fill(theme.view_alt)
            .stroke(egui::Stroke::new(1.0, theme.border))
            .corner_radius(egui::CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.label(
                    RichText::new("Resolved thresholds")
                        .strong()
                        .color(theme.fg),
                );
                paint_context_bar(
                    ui,
                    ui.available_width().min(540.0),
                    7.0,
                    ContextBarData {
                        context_window: preview.context_window,
                        effective_input_tokens: preview.effective_input_budget,
                        last_input_tokens: None,
                        last_cached_input_tokens: None,
                    },
                    &policy,
                    theme,
                );
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(14.0, 4.0);
                    let limits: Vec<(&str, String, Option<Provenance>, Option<String>)> = vec![
                        (
                            "Window W",
                            format_count(preview.context_window),
                            Some(preview.context_window_provenance),
                            None,
                        ),
                        (
                            "Max output",
                            format_count(preview.max_output_tokens),
                            Some(preview.max_output_tokens_provenance),
                            None,
                        ),
                        (
                            "Reserve O",
                            format_count(preview.output_limit),
                            Some(preview.output_limit_provenance),
                            preview.output_limit_clamped.then(|| {
                                format!(
                                    "clamped from {} ({})",
                                    format_count(preview.requested_output_limit),
                                    provenance_label(preview.requested_output_limit_provenance)
                                )
                            }),
                        ),
                        (
                            "Margin B",
                            format_count(preview.safety_margin_tokens),
                            Some(preview.safety_margin_tokens_provenance),
                            None,
                        ),
                        (
                            "Remaining input E",
                            format_count(preview.remaining_input_tokens()),
                            None,
                            None,
                        ),
                    ];
                    for (label, value, provenance, note) in limits {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.label(RichText::new(label).small().color(theme.fg_muted));
                            ui.label(RichText::new(value).monospace().small().color(theme.fg_sec));
                            if let Some(provenance) = provenance {
                                render_provenance_pill(ui, theme, provenance);
                            }
                            if let Some(note) = note {
                                ui.label(RichText::new(note).small().color(theme.warn));
                            }
                        });
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(14.0, 4.0);
                    for (label, resolved, raw) in [
                        (
                            "Reminder",
                            preview.reminder_threshold,
                            preview.raw_reminder_threshold,
                        ),
                        (
                            "Hard push",
                            preview.hard_push_threshold,
                            preview.raw_hard_push_threshold,
                        ),
                        (
                            "Enforce",
                            preview.enforce_threshold,
                            preview.raw_enforce_threshold,
                        ),
                        (
                            "Complete",
                            preview.complete_threshold,
                            preview.raw_complete_threshold,
                        ),
                    ] {
                        let capped = resolved < raw;
                        let value = if capped {
                            format!("{} (raw {})", format_count(resolved), format_count(raw))
                        } else {
                            format_count(resolved)
                        };
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.label(RichText::new(label).small().color(theme.fg_muted));
                            ui.label(RichText::new(value).monospace().small().color(if capped {
                                theme.warn
                            } else {
                                theme.fg_muted
                            }));
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(RichText::new("Retain").small().color(theme.fg_muted));
                        ui.label(
                            RichText::new(format!("{:.2}", preview.retain_ratio))
                                .monospace()
                                .small()
                                .color(theme.fg_muted),
                        );
                    });
                });
                if !preview.capped_tiers.is_empty() {
                    let names: Vec<&str> = preview
                        .capped_tiers
                        .iter()
                        .map(|tier| match tier {
                            CompactionTier::Soft => "reminder",
                            CompactionTier::Hard => "hard push",
                            CompactionTier::Enforced => "enforce",
                            CompactionTier::Complete => "complete",
                        })
                        .collect();
                    let message = if preview.capped_tiers.len() == 4 {
                        format!(
                            "All four tiers collapsed to E = {}.",
                            format_count(preview.effective_input_budget)
                        )
                    } else {
                        format!(
                            "Collapsed tiers capped to E = {}: {}.",
                            format_count(preview.effective_input_budget),
                            names.join(", ")
                        )
                    };
                    ui.colored_label(theme.warn, message);
                }
                if let Some(hint) = preview.recovery_hint() {
                    ui.colored_label(theme.danger, hint);
                }
                for warning in &preview.warnings {
                    ui.colored_label(theme.warn, compaction_warning_text(warning));
                }
            });
    }

    fn render_data_about(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        tooltip_mode: TooltipLockMode,
        actions: &mut Vec<UiAction>,
    ) {
        let rows = self.static_rows(SettingsTab::DataAbout);
        for row in &rows {
            self.render_row(ui, theme, row, actions);
        }

        // Desktop appearance (native Qt / KDE OS palette & font inheritance).
        ui.add_space(10.0);
        ui.label(
            RichText::new("Desktop appearance (OS / Qt)")
                .strong()
                .color(theme.fg),
        );
        ui.label(
            RichText::new(
                "Harutal inherits your Linux Qt/KDE color palette and OS font sizes instead of imposing a bundled theme.",
            )
            .small()
            .color(theme.fg_muted),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Color palette: {}", theme.source_label))
                .monospace()
                .small()
                .color(theme.fg_sec),
        );
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            ui.label(RichText::new("Fonts:").small().color(theme.fg_muted));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(RichText::new("UI").small().color(theme.fg_muted));
                ui.label(
                    RichText::new(&theme.ui_font_label)
                        .monospace()
                        .small()
                        .color(theme.fg_sec),
                );
            });
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(RichText::new("Mono").small().color(theme.fg_muted));
                ui.label(
                    RichText::new(&theme.mono_font_label)
                        .monospace()
                        .small()
                        .color(theme.fg_sec),
                );
            });
        });
        ui.horizontal_wrapped(|ui| {
            if ui.add(theme.secondary_button("Reload OS theme")).clicked() {
                actions.push(UiAction::ReloadOsTheme);
            }
            let mode_label = match tooltip_mode {
                TooltipLockMode::DwellAndMiddleClick => {
                    "Tooltip lock: Dwell (450 ms) + middle-click"
                }
                TooltipLockMode::ManualOnly => "Tooltip lock: Manual only (middle/right-click)",
            };
            if ui.add(theme.secondary_button(mode_label)).clicked() {
                actions.push(UiAction::ToggleTooltipLockMode);
            }
        });

        paint_settings_hairline(ui, theme.hairline);
        let about = self.about.clone();
        ui.add_space(10.0);
        ui.label(RichText::new("Data & About").strong().color(theme.fg));
        ui.add_space(4.0);
        let about_rows: [(&str, String); 11] = [
            ("Config directory", about.config_dir.display().to_string()),
            ("Config file", about.config_file.display().to_string()),
            ("Data directory", about.data_dir.display().to_string()),
            (
                "Fallback credentials file",
                about.credentials_file.display().to_string(),
            ),
            ("State directory", about.state_dir.display().to_string()),
            ("Cache directory", about.cache_dir.display().to_string()),
            (
                "Model discovery cache",
                about.models_cache_file.display().to_string(),
            ),
            (
                "Sessions directory",
                about.sessions_dir.display().to_string(),
            ),
            (
                "Workspace session count",
                about.workspace_session_count.to_string(),
            ),
            ("Log folder", about.logs_dir.display().to_string()),
            (
                "Version",
                format!("{} ({})", about.app_version, about.license),
            ),
        ];
        let two_col = ui.available_width() >= BREAKPOINT_STACK_SETTINGS;
        for (label, value) in &about_rows {
            if two_col {
                let total_w = ui.available_width();
                let left_w = (total_w * 0.30).clamp(180.0, 220.0);
                let right_w = (total_w - left_w - 16.0).max(160.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 16.0;
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_w, 22.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_width(left_w);
                            ui.label(RichText::new(*label).small().color(theme.fg_muted));
                        },
                    );
                    ui.vertical(|ui| {
                        ui.set_width(right_w);
                        ui.set_max_width(right_w);
                        ui.add(
                            egui::Label::new(
                                RichText::new(value).monospace().small().color(theme.fg_sec),
                            )
                            .selectable(true)
                            .wrap(),
                        );
                    });
                });
            } else {
                ui.label(
                    RichText::new(format!("{label}: {value}"))
                        .monospace()
                        .small()
                        .color(theme.fg_sec),
                );
            }
            paint_settings_hairline(ui, theme.hairline);
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if ui.add(theme.secondary_button("Open logs")).clicked() {
                actions.push(UiAction::OpenLogs);
            }
            ui.label(
                RichText::new("No telemetry or update checks in v1.")
                    .small()
                    .color(theme.fg_muted),
            );
        });
    }

    pub(super) fn render_row(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        actions: &mut Vec<UiAction>,
    ) {
        let total_w = ui.available_width();
        let two_col = total_w >= BREAKPOINT_STACK_SETTINGS;
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(0, 10))
            .show(ui, |ui| {
                if two_col {
                    let left_w = (total_w * 0.42).clamp(220.0, 340.0);
                    let right_w = (total_w - left_w - 24.0).max(220.0);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 24.0;
                        ui.vertical(|ui| {
                            ui.set_width(left_w);
                            ui.set_max_width(left_w);
                            ui.spacing_mut().item_spacing.y = 4.0;
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(RichText::new(row.label).strong().color(theme.fg));
                                render_provenance_pill(ui, theme, row.provenance);
                            });
                            ui.add(
                                egui::Label::new(
                                    RichText::new(row.help).small().color(theme.fg_muted),
                                )
                                .wrap(),
                            );
                        });
                        ui.vertical(|ui| {
                            ui.set_width(right_w);
                            ui.set_max_width(right_w);
                            ui.spacing_mut().item_spacing.y = 4.0;
                            self.render_row_control_column(ui, theme, row, actions);
                        });
                    });
                } else {
                    ui.spacing_mut().item_spacing.y = 5.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(RichText::new(row.label).strong().color(theme.fg));
                        render_provenance_pill(ui, theme, row.provenance);
                    });
                    ui.add(
                        egui::Label::new(RichText::new(row.help).small().color(theme.fg_muted))
                            .wrap(),
                    );
                    self.render_row_control_column(ui, theme, row, actions);
                }
            });
        paint_settings_hairline(ui, theme.hairline);
    }

    pub(super) fn render_row_control_column(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        actions: &mut Vec<UiAction>,
    ) {
        match &row.control {
            RowControl::Group | RowControl::ReadOnly => {
                ui.label(
                    RichText::new(format!("Effective: {}", row.effective))
                        .monospace()
                        .small()
                        .color(theme.fg_sec),
                );
            }
            RowControl::Bool { value } => {
                let mut current = *value;
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(row.editable, egui::Checkbox::new(&mut current, ""))
                        .changed()
                    {
                        actions.push(UiAction::SetFieldBool {
                            segments: row.segments.clone(),
                            value: current,
                        });
                    }
                    ui.label(
                        RichText::new(format!("Effective: {}", row.effective))
                            .monospace()
                            .small()
                            .color(theme.fg_sec),
                    );
                    if row.can_reset
                        && row_differs_from_default(row)
                        && ui
                            .add(theme.quiet_button("Reset to default", false))
                            .clicked()
                    {
                        actions.push(UiAction::ResetField {
                            segments: row.segments.clone(),
                        });
                    }
                });
            }
            RowControl::Integer { value, .. } => {
                self.render_text_control(ui, theme, row, &value.to_string(), false, actions);
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
            }
            RowControl::Float { value } => {
                self.render_text_control(ui, theme, row, &format!("{value:.2}"), false, actions);
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
            }
            RowControl::Threshold { value } => {
                self.render_threshold_control(ui, theme, row, *value, actions);
                let preview = self.compaction_preview();
                let raw_tokens = value.resolve_raw(preview.context_window);
                let resolved_tokens = raw_tokens.min(preview.effective_input_budget);
                let resolved_note = if raw_tokens > preview.effective_input_budget
                    && preview.effective_input_budget > 0
                {
                    format!(
                        "{} tokens (capped to E = {})",
                        format_count(resolved_tokens),
                        format_count(preview.effective_input_budget)
                    )
                } else {
                    format!("{} tokens", format_count(resolved_tokens))
                };
                let effective = format!("{} ({resolved_note})", row.effective);
                render_effective_default_meta(ui, theme, &effective, &row.default_text);
            }
            RowControl::Text { value, multiline } => {
                self.render_text_control(ui, theme, row, value, *multiline, actions);
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
            }
            RowControl::Url { value } => {
                self.render_text_control(ui, theme, row, value, false, actions);
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
            }
            RowControl::StringList { values } => {
                let initial = values.join(", ");
                self.render_text_control(ui, theme, row, &initial, false, actions);
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
            }
            RowControl::Enum { options, selected } => {
                let mut current = selected.clone();
                ui.horizontal_wrapped(|ui| {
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
                    });
                    if row.can_reset
                        && row_differs_from_default(row)
                        && ui
                            .add(theme.quiet_button("Reset to default", false))
                            .clicked()
                    {
                        actions.push(UiAction::ResetField {
                            segments: row.segments.clone(),
                        });
                    }
                });
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
                if current != *selected {
                    actions.push(UiAction::SetFieldEnum {
                        segments: row.segments.clone(),
                        value: current,
                    });
                }
            }
            RowControl::ReasoningLevel { options, selected } => {
                let mut current = selected.clone();
                ui.horizontal_wrapped(|ui| {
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
                                for option in options {
                                    if ui.selectable_label(&current == option, option).clicked() {
                                        current = option.clone();
                                    }
                                }
                            });
                    });
                    if row.can_reset
                        && row_differs_from_default(row)
                        && ui
                            .add(theme.quiet_button("Reset to default", false))
                            .clicked()
                    {
                        actions.push(UiAction::ResetField {
                            segments: row.segments.clone(),
                        });
                    }
                });
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
                if current != *selected {
                    actions.push(UiAction::SetFieldText {
                        segments: row.segments.clone(),
                        raw: current,
                    });
                }
            }
            RowControl::Choice {
                options,
                labels,
                selected,
            } => {
                let mut current = selected.clone();
                let label_for = |value: &str| -> String {
                    options
                        .iter()
                        .position(|option| option == value)
                        .and_then(|index| labels.get(index))
                        .filter(|label| !label.is_empty())
                        .cloned()
                        .unwrap_or_else(|| value.to_owned())
                };
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(row.editable, |ui| {
                        egui::ComboBox::from_id_salt(row.path.as_str())
                            .selected_text(label_for(&current))
                            .show_ui(ui, |ui| {
                                for option in options {
                                    if ui
                                        .selectable_label(&current == option, label_for(option))
                                        .clicked()
                                    {
                                        current = option.clone();
                                    }
                                }
                            });
                    });
                    if row.can_reset
                        && row_differs_from_default(row)
                        && ui
                            .add(theme.quiet_button("Reset to default", false))
                            .clicked()
                    {
                        actions.push(UiAction::ResetField {
                            segments: row.segments.clone(),
                        });
                    }
                });
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
                if current != *selected {
                    actions.push(UiAction::SetFieldText {
                        segments: row.segments.clone(),
                        raw: current,
                    });
                }
            }
            RowControl::CredentialReference { display } => {
                self.render_credential_control(ui, theme, row, display, actions);
            }
        }
        if matches!(
            row.control,
            RowControl::Group | RowControl::ReadOnly | RowControl::Bool { .. }
        ) {
            ui.label(
                RichText::new(format!("Default: {}", row.default_text))
                    .small()
                    .color(theme.fg_muted),
            );
        }
        if let Some(reason) = &row.disabled_reason {
            ui.label(RichText::new(reason).small().color(theme.fg_muted));
        }
        if let Some(error) = &row.validation_error {
            ui.colored_label(theme.danger, error);
        }
        if let Some(warning) = &row.warning {
            ui.colored_label(theme.warn, warning);
        }
    }

    pub(super) fn render_text_control(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        initial: &str,
        multiline: bool,
        actions: &mut Vec<UiAction>,
    ) {
        let path = row.path.clone();
        let mut commit = false;
        ui.horizontal_wrapped(|ui| {
            {
                let draft = self
                    .drafts
                    .entry(path.clone())
                    .or_insert_with(|| initial.to_owned());
                let show_reset = row.can_reset && row_differs_from_default(row);
                let field_w = (ui.available_width() - if show_reset { 224.0 } else { 84.0 })
                    .clamp(128.0, 260.0);
                let response = if multiline {
                    ui.add_enabled(
                        row.editable,
                        egui::TextEdit::multiline(draft)
                            .desired_width(field_w)
                            .desired_rows(4),
                    )
                } else {
                    ui.add_enabled(
                        row.editable,
                        egui::TextEdit::singleline(draft).desired_width(field_w),
                    )
                };
                if response.changed() {
                    self.dirty_drafts.insert(path.clone());
                }
                if response.lost_focus() && self.dirty_drafts.contains(&path) {
                    self.dirty_drafts.remove(&path);
                    commit = true;
                }
            }
            if row.editable && ui.add(theme.secondary_button("Apply")).clicked() {
                commit = true;
            }
            if row.can_reset
                && row_differs_from_default(row)
                && ui
                    .add(theme.quiet_button("Reset to default", false))
                    .clicked()
            {
                actions.push(UiAction::ResetField {
                    segments: row.segments.clone(),
                });
            }
        });
        if commit {
            let raw = self.drafts.get(&path).cloned().unwrap_or_default();
            actions.push(UiAction::SetFieldText {
                segments: row.segments.clone(),
                raw,
            });
        }
    }

    pub(super) fn render_threshold_control(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        initial: CompactionThreshold,
        actions: &mut Vec<UiAction>,
    ) {
        let path = row.path.clone();
        let initial_text = initial.display_label();
        let mut commit = false;
        let mut focused_rect: Option<egui::Rect> = None;
        ui.horizontal_wrapped(|ui| {
            {
                let draft = self
                    .drafts
                    .entry(path.clone())
                    .or_insert_with(|| initial_text.clone());
                let show_reset = row.can_reset && row_differs_from_default(row);
                let field_w = (ui.available_width() - if show_reset { 224.0 } else { 84.0 })
                    .clamp(128.0, 260.0);
                let response = ui.add_enabled(
                    row.editable,
                    egui::TextEdit::singleline(draft)
                        .desired_width(field_w)
                        .hint_text("e.g. 40% or 400000"),
                );
                if response.has_focus() {
                    focused_rect = Some(response.rect);
                }
                if response.changed() {
                    self.dirty_drafts.insert(path.clone());
                }
                if response.lost_focus() && self.dirty_drafts.contains(&path) {
                    self.dirty_drafts.remove(&path);
                    commit = true;
                }
            }
            if row.editable && ui.add(theme.secondary_button("Apply")).clicked() {
                commit = true;
            }
            if row.can_reset
                && row_differs_from_default(row)
                && ui
                    .add(theme.quiet_button("Reset to default", false))
                    .clicked()
            {
                actions.push(UiAction::ResetField {
                    segments: row.segments.clone(),
                });
            }
        });
        if let Some(input_rect) = focused_rect {
            let draft_text = self.drafts.get(&path).cloned().unwrap_or(initial_text);
            let preview = self.compaction_preview();
            render_threshold_typing_tooltip(
                ui.ctx(),
                theme,
                &path,
                input_rect,
                &draft_text,
                preview.context_window,
                preview.effective_input_budget,
            );
        }
        if commit {
            let raw = self.drafts.get(&path).cloned().unwrap_or_default();
            actions.push(UiAction::SetFieldText {
                segments: row.segments.clone(),
                raw,
            });
        }
    }

    pub(super) fn render_credential_control(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        display: &CredentialDisplay,
        actions: &mut Vec<UiAction>,
    ) {
        let provider = row.segments.get(1).cloned().unwrap_or_default();
        let derived_env = derive_provider_env_var(&provider);
        let derived_cred = derive_provider_credential_name(&provider);
        let active_env_var = display.reference.strip_prefix("env:");
        let mut use_env = active_env_var.is_some();

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let checkbox = ui.add_enabled(
                row.editable,
                egui::Checkbox::new(&mut use_env, "Use environment variable"),
            );
            ui.label(
                RichText::new(derived_env.as_str())
                    .monospace()
                    .small()
                    .color(theme.accent),
            );
            if checkbox.changed() {
                let next_ref = if use_env {
                    format!("env:{derived_env}")
                } else {
                    format!("credential:{derived_cred}")
                };
                actions.push(UiAction::SetFieldText {
                    segments: row.segments.clone(),
                    raw: next_ref,
                });
            }
        });

        if use_env {
            let var_name = active_env_var.unwrap_or(derived_env.as_str());
            if let Some(error) = &display.preview_error {
                ui.colored_label(theme.danger, format!("Credential error: {error}"));
            } else if display.configured {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    egui::Frame::new()
                        .fill(theme.pos_soft)
                        .corner_radius(egui::CornerRadius::same(3))
                        .inner_margin(egui::Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.label(RichText::new(var_name).monospace().small().color(theme.pos));
                        });
                    ui.label(
                        RichText::new("from environment")
                            .small()
                            .color(theme.fg_muted),
                    );
                    ui.label(
                        RichText::new(&display.masked)
                            .monospace()
                            .small()
                            .color(theme.fg_sec),
                    );
                });
            } else {
                ui.label(
                    RichText::new(format!("{var_name} is not set in the current environment."))
                        .small()
                        .color(theme.fg_muted),
                );
            }
            if var_name != derived_env.as_str() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("Custom env var `{var_name}` from config.toml."))
                            .small()
                            .color(theme.fg_muted),
                    );
                    if row.editable
                        && ui
                            .add(theme.quiet_button(format!("Use {derived_env}"), false))
                            .clicked()
                    {
                        actions.push(UiAction::SetFieldText {
                            segments: row.segments.clone(),
                            raw: format!("env:{derived_env}"),
                        });
                    }
                });
            }
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled(
                    row.editable,
                    egui::TextEdit::singleline(&mut self.credential_input)
                        .password(true)
                        .desired_width(190.0)
                        .hint_text("Enter API key…"),
                );
                if ui
                    .add_enabled(row.editable, theme.primary_button("Save key"))
                    .clicked()
                {
                    actions.push(UiAction::SaveCredential {
                        provider: provider.clone(),
                    });
                }
                if ui
                    .add_enabled(
                        row.editable && display.configured,
                        theme
                            .danger_outline_button("Clear")
                            .with_accessible_label("Clear stored key"),
                    )
                    .clicked()
                {
                    actions.push(UiAction::ClearCredential { provider });
                }
            });
            if let Some(error) = &display.preview_error {
                ui.colored_label(theme.danger, format!("Credential error: {error}"));
            } else if display.configured {
                let store_label = match display.source {
                    Some(CredentialSource::Keychain) => "OS keychain",
                    Some(CredentialSource::File) => "fallback file",
                    Some(CredentialSource::Env) => "environment",
                    None => "credential store",
                };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(
                        RichText::new(format!("Saved in {store_label}"))
                            .small()
                            .color(theme.fg_muted),
                    );
                    ui.label(
                        RichText::new(&display.masked)
                            .monospace()
                            .small()
                            .color(theme.fg_sec),
                    );
                });
            } else {
                ui.label(
                    RichText::new(
                        "No API key saved yet. Keys are stored in your system keychain (or a private fallback file), never in config.toml.",
                    )
                    .small()
                    .color(theme.fg_muted),
                );
            }
        }

        for warning in &display.warnings {
            ui.colored_label(theme.warn, credential_warning_text(warning));
        }
        if let Some(cleanup) = &display.stale_cleanup {
            match cleanup {
                FallbackCleanup::Removed { path } => {
                    ui.label(
                        RichText::new(format!(
                            "Stale fallback credential entry removed: {}",
                            path.display()
                        ))
                        .small()
                        .color(theme.fg_muted),
                    );
                }
                FallbackCleanup::Failed { path, error } => {
                    ui.colored_label(
                        theme.warn,
                        format!(
                            "Stale fallback cleanup failed for {}: {error}",
                            path.display()
                        ),
                    );
                }
                FallbackCleanup::NothingToRemove => {}
            }
        }
        match display.save_destination {
            Some(SaveDestination::FallbackFile) => {
                if let Some(path) = &display.fallback_path {
                    ui.colored_label(
                        theme.warn,
                        format!(
                            "Saved to the unencrypted fallback credentials file {}.",
                            path.display()
                        ),
                    );
                }
            }
            Some(SaveDestination::Keychain) => {
                ui.label(
                    RichText::new("Saved to the OS keychain.")
                        .small()
                        .color(theme.fg_muted),
                );
            }
            None => {}
        }
    }

    fn render_confirmation(
        &self,
        ctx: &egui::Context,
        theme: &HarutalTheme,
        actions: &mut Vec<UiAction>,
    ) {
        let Some(pending) = &self.pending else {
            return;
        };
        let title = match pending.kind {
            ConfirmationKind::MidSessionSwitch => "Confirm mid-session settings change",
            ConfirmationKind::DangerFullAccess => "Enable danger-full-access?",
        };
        let confirm_label = match pending.kind {
            ConfirmationKind::MidSessionSwitch => "Switch anyway",
            ConfirmationKind::DangerFullAccess => "Enable danger-full-access",
        };
        egui::Modal::new(egui::Id::unique("settings-confirmation")).show(ctx, |ui| {
            ui.set_max_width(480.0);
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(RichText::new(title).strong().size(15.0).color(theme.fg));
            ui.add(egui::Label::new(RichText::new(&pending.message).color(theme.fg_sec)).wrap());
            ui.horizontal(|ui| {
                let confirm_btn = match pending.kind {
                    ConfirmationKind::DangerFullAccess => theme.danger_button(confirm_label),
                    ConfirmationKind::MidSessionSwitch => theme.primary_button(confirm_label),
                };
                if ui.add(confirm_btn).clicked() {
                    actions.push(UiAction::ConfirmPending);
                }
                if ui.add(theme.secondary_button("Cancel")).clicked() {
                    actions.push(UiAction::CancelPending);
                }
            });
        });
    }

    fn apply_ui_action(&mut self, action: UiAction) {
        match action {
            UiAction::SelectTab(tab) => self.select_tab(tab),
            UiAction::SelectProvider(provider) => {
                let _ = self.select_provider(&provider);
            }
            UiAction::SelectModel(model) => {
                let _ = self.select_model(&model);
            }
            UiAction::CollapseModel => {
                self.selected_model = None;
            }
            UiAction::ToggleAddModel => {
                if matches!(self.dialog, Some(SettingsDialog::AddModel { .. })) {
                    self.dialog = None;
                } else {
                    self.dialog = Some(SettingsDialog::AddModel {
                        draft: String::new(),
                    });
                }
            }
            UiAction::SetFieldText { segments, raw } => {
                let refs = segment_refs(&segments);
                let _ = self.set_text_field(&refs, &raw);
            }
            UiAction::SetFieldBool { segments, value } => {
                let refs = segment_refs(&segments);
                let _ = self.set_field(&refs, SettingInput::Bool(value));
            }
            UiAction::SetFieldEnum { segments, value } => {
                let refs = segment_refs(&segments);
                let _ = self.set_field(&refs, SettingInput::Text(value));
            }
            UiAction::SetFieldList { segments, values } => {
                let refs = segment_refs(&segments);
                let outcome = self.set_field(&refs, SettingInput::List(values));
                if outcome == CommitOutcome::Applied {
                    let path = segments.join(".");
                    let prefix = format!("{path}#");
                    self.drafts.retain(|key, _| !key.starts_with(&prefix));
                    self.dirty_drafts.retain(|key| !key.starts_with(&prefix));
                }
            }
            UiAction::ResetField { segments } => {
                let refs = segment_refs(&segments);
                let _ = self.reset_field(&refs);
            }
            UiAction::SaveCredential { provider } => {
                let _ = self.save_credential(&provider);
            }
            UiAction::ClearCredential { provider } => {
                let _ = self.clear_credential(&provider);
            }
            UiAction::RefreshModels { provider } => {
                self.open_model_picker(&provider);
                if let Err(error) = self.start_refresh(&provider)
                    && !matches!(error, RefreshError::AlreadyRunning)
                {
                    self.field_errors
                        .insert(format!("providers.{provider}"), error.to_string());
                }
            }
            UiAction::TogglePickerModel { model } => {
                let _ = self.toggle_model_picker_selection(&model);
            }
            UiAction::ConfirmModelPicker => {
                let _ = self.confirm_model_picker();
            }
            UiAction::CloseModelPicker => self.close_model_picker(),
            UiAction::CancelRefresh => {
                let _ = self.cancel_model_refresh();
            }
            UiAction::ToggleAddProvider => {
                if matches!(self.dialog, Some(SettingsDialog::AddProvider(_))) {
                    self.dialog = None;
                } else {
                    self.dialog = Some(SettingsDialog::AddProvider(NewProviderDraft::default()));
                }
            }
            UiAction::AddProvider => {
                if let Some(SettingsDialog::AddProvider(draft)) = self.dialog.as_ref() {
                    let draft = draft.clone();
                    let _ = self.add_provider(&draft);
                }
            }
            UiAction::DeleteProvider { provider } => {
                let _ = self.delete_provider(&provider);
            }
            UiAction::AddModel { provider } => {
                if let Some(SettingsDialog::AddModel { draft }) = self.dialog.as_ref() {
                    let model = draft.clone();
                    let _ = self.add_model(&provider, &model);
                }
            }
            UiAction::RemoveModel { provider, model } => {
                let _ = self.remove_model(&provider, &model);
            }
            UiAction::ConfirmPending => {
                let _ = self.confirm_pending();
            }
            UiAction::CancelPending => self.cancel_pending(),
            UiAction::OpenLogs => self.request_open_logs(),
            UiAction::ReloadOsTheme => self.actions.push(SettingsAction::ReloadOsTheme),
            UiAction::ToggleTooltipLockMode => {
                self.actions.push(SettingsAction::ToggleTooltipLockMode);
            }
        }
    }
}

pub(super) fn render_provenance_pill(
    ui: &mut egui::Ui,
    theme: &HarutalTheme,
    provenance: Provenance,
) {
    let label = provenance_label(provenance);
    let (fg, bg, border) = match provenance {
        Provenance::User => (theme.accent, theme.accent_soft, theme.border),
        Provenance::Discovered => (theme.pos, theme.pos_soft, theme.border),
        Provenance::Default => {
            ui.label(RichText::new(label).small().color(theme.fg_muted));
            return;
        }
    };
    theme.paint_pill(ui, label, fg, bg, border);
}

pub(super) fn paint_settings_hairline(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().line_segment(
        [
            egui::pos2(rect.left(), rect.center().y),
            egui::pos2(rect.right(), rect.center().y),
        ],
        egui::Stroke::new(1.0, color),
    );
}

pub(super) fn render_threshold_typing_tooltip(
    ctx: &egui::Context,
    theme: &HarutalTheme,
    path: &str,
    input_rect: egui::Rect,
    draft: &str,
    context_window: u64,
    effective_input_budget: u64,
) {
    let screen = ctx.content_rect();
    let tip_w = 340.0_f32.min((screen.width() - 24.0).max(220.0));
    let height_key = egui::Id::unique(("harutal_threshold_tip_h", path));
    let prev_h = ctx.data(|d| d.get_temp::<f32>(height_key).unwrap_or(84.0));
    let left = input_rect
        .left()
        .min((screen.right() - tip_w - 12.0).max(screen.left() + 12.0))
        .max(screen.left() + 12.0);
    // Position directly ABOVE the focused threshold input (fall below only if clipped at top).
    let above_top = input_rect.top() - prev_h - 6.0;
    let top = if above_top >= screen.top() + 8.0 {
        above_top
    } else {
        (input_rect.bottom() + 6.0).min((screen.bottom() - prev_h - 8.0).max(screen.top() + 8.0))
    };

    let area_resp = egui::Area::new(egui::Id::unique(("harutal_threshold_tip", path)))
        .order(egui::Order::Tooltip)
        .fixed_pos(egui::pos2(left, top))
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme.tip_bg)
                .stroke(egui::Stroke::new(1.0, theme.accent))
                .corner_radius(egui::CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(tip_w - 20.0);
                    ui.set_max_width(tip_w - 20.0);
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Enter % (or 0.xx) for a fraction of model context W, or a regular number for exact input tokens.",
                            )
                            .small()
                            .color(theme.tip_fg),
                        )
                        .wrap(),
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(RichText::new("Examples:").small().color(theme.fg_muted));
                        for sample in ["40%", "0.40", "400000"] {
                            egui::Frame::new()
                                .fill(theme.code_bg)
                                .stroke(egui::Stroke::new(1.0, theme.hairline))
                                .corner_radius(egui::CornerRadius::same(3))
                                .inner_margin(egui::Margin::symmetric(5, 1))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(sample)
                                            .monospace()
                                            .small()
                                            .color(theme.tip_fg),
                                    );
                                });
                        }
                    });
                    match CompactionThreshold::parse(draft) {
                        Ok(CompactionThreshold::Ratio(ratio)) => {
                            let raw_tokens =
                                CompactionThreshold::Ratio(ratio).resolve_raw(context_window);
                            let cap_suffix = if effective_input_budget > 0
                                && raw_tokens > effective_input_budget
                            {
                                format!(
                                    " (capped to live budget E = {})",
                                    format_count(effective_input_budget)
                                )
                            } else {
                                String::new()
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "→ {} of {} = {} tokens{cap_suffix}",
                                        CompactionThreshold::Ratio(ratio).display_label(),
                                        format_count(context_window),
                                        format_count(raw_tokens),
                                    ))
                                    .monospace()
                                    .small()
                                    .color(theme.accent),
                                )
                                .wrap(),
                            );
                        }
                        Ok(CompactionThreshold::Tokens(tokens)) => {
                            let n = tokens.get();
                            let pct = n as f64 / context_window.max(1) as f64 * 100.0;
                            let cap_suffix =
                                if effective_input_budget > 0 && n > effective_input_budget {
                                    format!(
                                        " (capped to live budget E = {})",
                                        format_count(effective_input_budget)
                                    )
                                } else {
                                    String::new()
                                };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "→ {} tokens ({pct:.1}% of {}){cap_suffix}",
                                        format_count(n),
                                        format_count(context_window),
                                    ))
                                    .monospace()
                                    .small()
                                    .color(theme.accent),
                                )
                                .wrap(),
                            );
                        }
                        Err(err) => {
                            ui.add(
                                egui::Label::new(RichText::new(err).small().color(theme.danger))
                                    .wrap(),
                            );
                        }
                    }
                });
        });

    let measured_h = area_resp.response.rect.height();
    if (measured_h - prev_h).abs() > 1.0 && measured_h > 10.0 {
        ctx.data_mut(|d| d.insert_temp(height_key, measured_h));
        ctx.request_discard("threshold typing tooltip height");
    }
}
