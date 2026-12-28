//! App event loop, screen rendering, and modal overlays.
//!
//! Transfers the A + B + D workspace layout:
//! - Collapsible left session sidebar (`Ctrl+B`; overlay drawer `< 880 px`).
//! - Zero permanent right Diffs/Inspector column: top-bar segmented mode switch flips the
//!   full-width stage between `Session` (Context Tape + DSH Focus Canvas), `Review`
//!   (full-width diff review with inline line comments), `Context` (exact usage & compaction),
//!   and `Log` (verbatim `events.jsonl`), plus `Mission Control` (`Ctrl+0`).

use super::*;

impl eframe::App for HarutalApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_background(&ctx);
        let viewport_rect = ctx.content_rect();
        let viewport_width = viewport_rect.width().max(1.0);
        self.handle_shortcuts(&ctx, viewport_width);
        self.tooltips.begin_frame();

        let active_id = self.view.active_session_id;
        let meter_model = active_id.and_then(|id| self.context_meter_model_for(id));
        let narrow_sidebar = viewport_width < BREAKPOINT_SIDEBAR_DRAWER;
        if !narrow_sidebar {
            self.sidebar_drawer_open = false;
        }

        let file_changes = self.cached_active_file_changes();
        let (diff_added, diff_removed) = file_changes.iter().fold((0_u32, 0_u32), |(a, r), c| {
            (a.saturating_add(c.added), r.saturating_add(c.removed))
        });

        // Approval keyboard intercept runs first when the approval card holds focus.
        if let Some(data) = self.active_approval_data()
            && self.approval_state.has_focus(&ctx)
        {
            let enter = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
            let escape = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape));
            if enter || escape {
                let action = ApprovalCardAction {
                    approval_id: data.approval_id,
                    decision: if enter {
                        ApprovalDecision::Once
                    } else {
                        ApprovalDecision::Deny
                    },
                    consumed_enter: enter,
                    consumed_escape: escape,
                };
                self.decide_approval(action, &ctx);
            }
        }

        // 1. Collapsible full-height left sidebar (`Ctrl+B` toggles desktop collapse; overlay `< 880 px`).
        let mut sidebar_actions = Vec::new();
        if !narrow_sidebar && self.sidebar_open {
            let panel_actions = egui::Panel::left("harutal_sidebar")
                .resizable(true)
                .default_size(SIDEBAR_DEFAULT_WIDTH)
                .size_range(200.0..=360.0)
                .show_separator_line(true)
                .frame(
                    egui::Frame::new()
                        .fill(self.theme.win_alt)
                        .inner_margin(Margin::ZERO),
                )
                .show(ui, |ui| {
                    show_sidebar_with_options(
                        ui,
                        &self.view,
                        self.settings_open,
                        false,
                        Some(&mut self.tooltips),
                    )
                })
                .inner;
            sidebar_actions.extend(panel_actions);
        }

        // 2. Full-width central workspace stage (no permanent right Diffs/Inspector column).
        let mut top_bar_actions: Vec<TopBarAction> = Vec::new();
        let mut composer_output = ComposerOutput::default();
        let mut approval_action: Option<ApprovalCardAction> = None;
        let mut open_workspace_clicked = false;
        let mut open_settings_clicked = false;
        let mut timeline_actions: Vec<TimelineAction> = Vec::new();
        let mut tape_actions: Vec<ContextTapeAction> = Vec::new();
        let mut review_actions: Vec<ReviewAction> = Vec::new();
        let mut mission_actions: Vec<MissionAction> = Vec::new();
        let mut inspector_action: Option<InspectorAction> = None;

        let central_frame = egui::Frame::new()
            .fill(self.theme.win_bg)
            .inner_margin(Margin::ZERO);
        egui::CentralPanel::default()
            .frame(central_frame)
            .show(ui, |ui| {
                let session_title = self.active_session_title();
                let utility_title = if self.settings_open {
                    Some("Settings")
                } else if self.view.workspace.is_none() {
                    Some("Workspace")
                } else if self.workspace_mode == WorkspaceMode::Mission {
                    Some("Mission Control")
                } else if let Some(err) = &self.view.session_load_error {
                    Some(if err.repairable {
                        "Log recovery"
                    } else {
                        "Corrupted log"
                    })
                } else {
                    None
                };

                egui::Panel::top("harutal_central_top_bar")
                    .show_separator_line(false)
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        if let Some(title) = utility_title {
                            let back = if (self.settings_open
                                || self.workspace_mode == WorkspaceMode::Mission)
                                && self.view.workspace.is_some()
                                && self.view.active_session_id.is_some()
                            {
                                Some("Back to session")
                            } else {
                                None
                            };
                            top_bar_actions = show_utility_top_bar(ui, title, narrow_sidebar, back);
                        } else {
                            top_bar_actions = show_session_top_bar(
                                ui,
                                &self.view.top_bar,
                                &session_title,
                                SessionTopBarOptions {
                                    narrow_sidebar,
                                    inspector_open: false,
                                    file_changes_count: file_changes.len(),
                                    mode: self.workspace_mode,
                                    diff_added,
                                    diff_removed,
                                },
                            );
                        }
                    });

                if self.view.workspace.is_none() && !self.settings_open {
                    render_no_workspace_welcome(
                        ui,
                        &self.theme,
                        &mut open_workspace_clicked,
                        &mut open_settings_clicked,
                    );
                } else if self.settings_open {
                    self.settings.refresh_detected_response_states();
                    self.settings.ui_with_tooltip_mode(ui, self.tooltips.mode);
                } else if self.workspace_mode == WorkspaceMode::Mission {
                    mission_actions = show_mission_control(ui, &self.view, &self.theme);
                } else if self.view.session_load_error.is_some() {
                    let session_dir = active_session_dir(&self.xdg, self.view.active_session_id);
                    timeline_actions = show_timeline_with_options(
                        ui,
                        &self.view,
                        session_dir.as_deref(),
                        &[],
                        TimelineOptions::blueprint(),
                    );
                } else {
                    let central_w = ui.available_width();
                    let min_pad = if central_w < 560.0 { 8.0 } else { 16.0 };

                    // Show composer dock on Session and Review views so staged diff comments appear live.
                    let show_composer_dock = matches!(
                        self.workspace_mode,
                        WorkspaceMode::Session | WorkspaceMode::Review
                    );
                    if show_composer_dock && let Some(session_id) = active_id {
                        let env = self.composer_environment(session_id);
                        let perm_mode = self.view.top_bar.permission_mode;
                        let active_provider = self.view.top_bar.provider.clone();
                        let active_model = self.view.top_bar.model.clone();
                        let active_reasoning = self.view.top_bar.reasoning.clone();
                        let model_options = self.composer_model_options();
                        let reasoning_levels = self.composer_reasoning_levels();
                        let telemetry = self.composer_telemetry(session_id);
                        let composers = &mut self.composers;
                        let services = &mut self.composer_services;
                        let meter_state = &mut self.context_meter_state;
                        let tooltips = &mut self.tooltips;
                        let bg = self.theme.win_bg;
                        composer_output = egui::Panel::bottom("harutal_composer")
                            .show_separator_line(false)
                            .frame(egui::Frame::new().fill(bg).inner_margin(Margin {
                                left: 0,
                                right: 0,
                                top: 6,
                                bottom: 8,
                            }))
                            .show(ui, |ui| {
                                centered_column(ui, READING_MAX_WIDTH, min_pad, |ui| {
                                    composers.get_mut(&session_id).map_or_else(
                                        ComposerOutput::default,
                                        |composer| {
                                            show_composer(
                                                ui,
                                                composer,
                                                &env,
                                                Some(session_id),
                                                services,
                                                Some(ComposerFooterControls {
                                                    permission_mode: perm_mode,
                                                    active_provider: active_provider.as_deref(),
                                                    active_model: active_model.as_deref(),
                                                    model_options: &model_options,
                                                    active_reasoning: active_reasoning.as_deref(),
                                                    reasoning_levels: &reasoning_levels,
                                                    meter_state,
                                                    meter_model: meter_model.as_ref(),
                                                    telemetry,
                                                    tooltips: Some(tooltips),
                                                }),
                                            )
                                        },
                                    )
                                })
                            })
                            .inner;
                        if let Some(composer) = self.composers.get(&session_id) {
                            let draft = composer.draft().to_owned();
                            self.view.set_session_draft(session_id, draft);
                        }
                    }

                    match self.workspace_mode {
                        WorkspaceMode::Session => {
                            // Pillar D: Interactive Context Tape + hidden-by-default prefix prompt viewer.
                            if let Some(session) = self.view.active_session() {
                                let configured_sys =
                                    self.settings.config().agent.system_prompt.clone();
                                let theme = self.theme.clone();
                                let tape_state = &mut self.context_tape;
                                let tooltips = &mut self.tooltips;
                                tape_actions = egui::Panel::top("harutal_context_tape")
                                    .show_separator_line(false)
                                    .frame(egui::Frame::NONE)
                                    .show(ui, |ui| {
                                        show_context_tape(
                                            ui,
                                            tape_state,
                                            &theme,
                                            session,
                                            meter_model.as_ref(),
                                            Some(tooltips),
                                            &configured_sys,
                                            &file_changes,
                                            READING_MAX_WIDTH,
                                            min_pad,
                                        )
                                    })
                                    .inner;
                            }

                            // Approval gate directly above the composer when a host approval is pending.
                            if let Some(data) = self.active_approval_data() {
                                let bg = self.theme.win_bg;
                                let max_approval_h = (ui.available_height() * 0.68).max(320.0);
                                approval_action = egui::Panel::bottom("harutal_approval")
                                    .resizable(false)
                                    .size_range(0.0..=max_approval_h)
                                    .show_separator_line(false)
                                    .frame(egui::Frame::new().fill(bg).inner_margin(Margin {
                                        left: 0,
                                        right: 0,
                                        top: 6,
                                        bottom: 4,
                                    }))
                                    .show(ui, |ui| {
                                        centered_column(ui, READING_MAX_WIDTH, min_pad, |ui| {
                                            show_approval_card_with_tooltips(
                                                ui,
                                                &mut self.approval_state,
                                                &data,
                                                Some(&mut self.tooltips),
                                            )
                                        })
                                    })
                                    .inner;
                            }

                            // Main DSH Focus Canvas conversation timeline.
                            let session_dir =
                                active_session_dir(&self.xdg, self.view.active_session_id);
                            timeline_actions = show_timeline_with_options(
                                ui,
                                &self.view,
                                session_dir.as_deref(),
                                &[],
                                TimelineOptions::blueprint(),
                            );
                        }
                        WorkspaceMode::Review => {
                            review_actions =
                                show_review(ui, &mut self.review, &self.theme, &file_changes);
                        }
                        WorkspaceMode::Context => {
                            if let Some(session) = self.view.active_session() {
                                egui::ScrollArea::vertical()
                                    .id_salt(("harutal_full_context", session.session_id))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        centered_column(ui, 920.0, 20.0, |ui| {
                                            ui.add_space(14.0);
                                            inspector_action = render_context_tab(
                                                ui,
                                                &self.theme,
                                                session,
                                                meter_model.as_ref(),
                                                &mut self.tooltips,
                                            );
                                            ui.add_space(24.0);
                                        });
                                    });
                            }
                        }
                        WorkspaceMode::Log => {
                            if let Some(session) = self.view.active_session() {
                                egui::ScrollArea::vertical()
                                    .id_salt(("harutal_full_log", session.session_id))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        centered_column(ui, 920.0, 20.0, |ui| {
                                            ui.add_space(14.0);
                                            render_log_tab(
                                                ui,
                                                &mut self.inspector,
                                                &self.theme,
                                                session,
                                            );
                                            ui.add_space(24.0);
                                        });
                                    });
                            }
                        }
                        WorkspaceMode::Mission => {}
                    }
                }
            });

        // Process top-bar actions immediately.
        for action in top_bar_actions {
            match action {
                TopBarAction::ToggleSidebarDrawer => {
                    if narrow_sidebar {
                        self.sidebar_drawer_open = !self.sidebar_drawer_open;
                    } else {
                        self.sidebar_open = !self.sidebar_open;
                    }
                }
                TopBarAction::SetWorkspaceMode(mode) => {
                    self.workspace_mode = mode;
                }
                TopBarAction::ToggleInspector => self.toggle_inspector(viewport_width),
                TopBarAction::BackToSession => {
                    self.settings_open = false;
                    self.workspace_mode = WorkspaceMode::Session;
                }
                TopBarAction::OpenSettings => self.settings_open = true,
            }
        }

        // Overlay Sidebar Drawer (< 880 px) with click-away dimmed scrim.
        if narrow_sidebar && self.sidebar_drawer_open {
            if render_overlay_scrim(&ctx, "harutal_sidebar_scrim", viewport_rect) {
                self.sidebar_drawer_open = false;
            }
            let drawer_w = SIDEBAR_DEFAULT_WIDTH.min((viewport_width - 40.0).max(200.0));
            let drawer_size = egui::vec2(drawer_w, viewport_rect.height());
            let drawer_actions = egui::Area::new(egui::Id::unique("harutal_sidebar_drawer"))
                .order(Order::Foreground)
                .fade_in(false)
                .fixed_pos(viewport_rect.left_top())
                .default_size(drawer_size)
                .show(&ctx, |ui| {
                    egui::Frame::new()
                        .fill(self.theme.win_alt)
                        .stroke(Stroke::new(1.0, self.theme.border_strong))
                        .inner_margin(Margin::ZERO)
                        .show(ui, |ui| {
                            ui.set_width(drawer_w);
                            ui.set_height(viewport_rect.height());
                            show_sidebar_with_options(
                                ui,
                                &self.view,
                                self.settings_open,
                                true,
                                Some(&mut self.tooltips),
                            )
                        })
                        .inner
                })
                .inner;
            sidebar_actions.extend(drawer_actions);
        }

        // Dispatch emitted actions cleanly after panel layout completes.
        for action in &sidebar_actions {
            self.handle_sidebar_action(action);
        }
        for action in mission_actions {
            match action {
                MissionAction::OpenSession(session_id) => {
                    self.workspace_mode = WorkspaceMode::Session;
                    self.select_session(session_id);
                }
                MissionAction::NewSession => {
                    self.workspace_mode = WorkspaceMode::Session;
                    self.new_session();
                }
                MissionAction::OpenWorkspace => {
                    self.open_workspace_from_picker();
                }
                MissionAction::DecideApproval {
                    session_id,
                    decision,
                } => {
                    if let Some(approval_id) = self
                        .view
                        .session(session_id)
                        .and_then(SessionViewModel::pending_approval)
                        .and_then(|p| p.approval_id)
                    {
                        self.decide_approval_for_session(session_id, approval_id, decision, &ctx);
                    }
                }
            }
        }
        for action in tape_actions {
            match action {
                ContextTapeAction::JumpToBlock(block_id) => {
                    if let Some(session_id) = self.view.active_session_id {
                        request_block_jump(&ctx, session_id, block_id);
                    }
                }
                ContextTapeAction::JumpToSummary(summary_seq) => {
                    if let Some(session_id) = self.view.active_session_id {
                        request_summary_jump(&ctx, session_id, summary_seq);
                    }
                }
                ContextTapeAction::OpenContextView => {
                    self.tooltips.close_all();
                    self.workspace_mode = WorkspaceMode::Context;
                }
                ContextTapeAction::EditSystemPrompt => {
                    self.settings.select_tab(SettingsTab::Agent);
                    self.settings_open = true;
                }
                ContextTapeAction::StageRecall(snippet) => {
                    if let Some(session_id) = self.view.active_session_id
                        && let Some(composer) = self.composers.get_mut(&session_id)
                    {
                        composer.push_staged_ref(snippet.clone(), snippet);
                    }
                }
            }
        }
        for action in review_actions {
            match action {
                ReviewAction::JumpToBlock(block_id) => {
                    self.workspace_mode = WorkspaceMode::Session;
                    if let Some(session_id) = self.view.active_session_id {
                        request_block_jump(&ctx, session_id, block_id);
                    }
                }
                ReviewAction::StageComment { label, prompt_text } => {
                    if let Some(session_id) = self.view.active_session_id
                        && let Some(composer) = self.composers.get_mut(&session_id)
                    {
                        composer.push_staged_ref(label, prompt_text);
                    }
                }
            }
        }
        if let Some(action) = inspector_action {
            match action {
                InspectorAction::Close => self.workspace_mode = WorkspaceMode::Session,
                InspectorAction::RequestFullCompaction => self.request_full_compaction(&ctx),
                InspectorAction::StopCompaction => self.request_stop(&ctx),
            }
        }
        if let Some(action) = composer_output.meter_action {
            match action {
                ContextMeterAction::RequestFullCompaction => {
                    self.request_full_compaction(&ctx);
                }
                ContextMeterAction::StopCompaction => self.request_stop(&ctx),
                ContextMeterAction::ToggleInspectorContext => {
                    self.tooltips.close_all();
                    self.workspace_mode = if self.workspace_mode == WorkspaceMode::Context {
                        WorkspaceMode::Session
                    } else {
                        WorkspaceMode::Context
                    };
                }
            }
        }
        if let Some(mode) = composer_output.permission_change {
            self.change_permission_mode(mode);
        }
        if let Some((provider, model)) = composer_output.model_change {
            self.change_agent_model(&provider, &model);
        }
        if let Some(reasoning) = composer_output.reasoning_change {
            self.change_agent_reasoning(reasoning.as_deref());
        }
        if let Some(attachment) = composer_output.preview_attachment {
            self.lightbox_image = Some(LightboxPreview::from_attachment(&attachment));
        }
        if let Some(request) = composer_output.send {
            self.workspace_mode = WorkspaceMode::Session;
            self.dispatch_send(request, &ctx);
        }
        if composer_output.stop {
            self.request_stop(&ctx);
        }
        if composer_output.open_models_settings {
            self.settings.select_tab(SettingsTab::Models);
            self.settings_open = true;
        } else if composer_output.open_settings || open_settings_clicked {
            self.settings_open = true;
        }
        if let Some(action) = approval_action {
            self.decide_approval(action, &ctx);
        }
        if open_workspace_clicked {
            self.open_workspace_from_picker();
        }
        for action in timeline_actions {
            match action {
                TimelineAction::OpenLogs => {
                    let logs_dir = self.xdg.logs_dir();
                    (self.open_logs)(&logs_dir);
                }
                TimelineAction::RepairTruncatedLog => {
                    if let Some(session_id) = self.view.active_session_id {
                        self.repair_active_session_log(session_id);
                    }
                }
                TimelineAction::OpenFileInInspector(path) => {
                    self.review.selected_file = Some(path.clone());
                    self.inspector.tab = InspectorTab::Changes;
                    self.inspector.selected_file = Some(path);
                    self.workspace_mode = WorkspaceMode::Review;
                }
                TimelineAction::OpenImageLightbox(image) => {
                    self.lightbox_image = Some(LightboxPreview::from_session(image));
                }
            }
        }

        // A mid-session confirmation raised from an inline control stays on the current screen.
        if !self.settings_open {
            self.settings.render_pending_confirmation(&ctx);
        }

        // In-app Image Lightbox modal.
        if let Some(preview) = self.lightbox_image.clone() {
            let session_dir = active_session_dir(&self.xdg, self.view.active_session_id);
            if render_image_lightbox(&ctx, &self.theme, session_dir.as_deref(), &preview) {
                self.lightbox_image = None;
            }
        }

        // Paradox nested lockable tooltips.
        let tooltip_action = {
            let data = build_tooltip_data(&self.view, self.settings.config(), meter_model.as_ref());
            self.tooltips.show(&ctx, &self.theme, &data)
        };
        if let Some(action) = tooltip_action {
            match action {
                TooltipAction::OpenSettings(tab) => {
                    self.settings.select_tab(tab);
                    self.settings_open = true;
                }
                TooltipAction::OpenInspectorContext => {
                    self.workspace_mode = WorkspaceMode::Context;
                }
            }
            ctx.request_repaint();
        }

        // Global Escape hierarchy.
        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
            if self.lightbox_image.is_some() {
                self.lightbox_image = None;
            } else if self.settings.pending_confirmation().is_some() {
                self.settings.cancel_pending();
            } else if self.settings.model_picker_open() {
                self.settings.close_model_picker();
                if matches!(
                    self.settings.model_refresh_status(),
                    ModelRefreshStatus::Running { .. }
                ) {
                    let _ignored = self.settings.cancel_model_refresh();
                }
            } else if self.tooltips.pop_layer() {
                // Popped one tooltip layer.
            } else if self.context_tape.close_prefix() {
                // Hid open prefix prompt viewer.
            } else if self.review.cancel_comment() {
                // Cancelled inline diff review comment.
            } else if self.sidebar_drawer_open {
                self.sidebar_drawer_open = false;
            } else if self.settings_open {
                if matches!(
                    self.settings.model_refresh_status(),
                    ModelRefreshStatus::Running { .. }
                ) {
                    let _ignored = self.settings.cancel_model_refresh();
                } else {
                    self.settings_open = false;
                }
            } else if self.workspace_mode == WorkspaceMode::Mission {
                self.workspace_mode = WorkspaceMode::Session;
            }
        }

        if !self.settings_open {
            self.settings.close_model_picker();
        }
        self.process_settings_effects(&ctx);
        if self.approval_state.is_active() && self.active_approval_data().is_none() {
            self.approval_state.release(&ctx);
        }
    }

    fn on_exit(&mut self) {
        self.shutdown();
    }
}

fn render_no_workspace_welcome(
    ui: &mut egui::Ui,
    theme: &HarutalTheme,
    open_workspace_clicked: &mut bool,
    open_settings_clicked: &mut bool,
) {
    ui.vertical_centered(|ui| {
        ui.add_space(64.0);
        let (logo_rect, _) = ui.allocate_exact_size(egui::vec2(64.0, 64.0), Sense::hover());
        paint_pinch_h_logo(ui.painter(), logo_rect, theme.fg, theme.accent);
        ui.add_space(10.0);
        paint_brand_wordmark(ui, 16.0, theme.fg_sec);
        ui.add_space(10.0);
        ui.label(
            RichText::new("Open a workspace")
                .size(18.0)
                .strong()
                .color(theme.fg),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("Choose a local project folder to begin a coding session.")
                .color(theme.fg_muted),
        );
        ui.add_space(16.0);
        ui.horizontal(|ui| {
            let btn_row_w = 296.0_f32;
            let pad = ((ui.available_width() - btn_row_w) * 0.5).max(0.0);
            ui.add_space(pad);
            if ui
                .add(
                    theme
                        .primary_button("Open workspace…")
                        .with_icon(icon::FOLDER),
                )
                .clicked()
            {
                *open_workspace_clicked = true;
            }
            if ui
                .add(
                    theme
                        .secondary_button("Open Settings")
                        .with_icon(icon::GEAR),
                )
                .clicked()
            {
                *open_settings_clicked = true;
            }
        });
    });
}

pub(super) fn build_tooltip_data<'a>(
    view: &'a AppViewModel,
    config: &ConfigV1,
    meter_model: Option<&ContextMeterModel>,
) -> TooltipData<'a> {
    let top = &view.top_bar;
    let policy = meter_model.map_or_else(Default::default, |m| m.policy);
    let (summaries_count, summaries_chars) = meter_model.map_or((0, 0), |m| {
        (m.stats.summaries.count, m.stats.summaries.chars)
    });
    let (agents_md_files, agents_md_chars) = view
        .active_session()
        .and_then(SessionViewModel::instructions)
        .map_or_else(
            || (Vec::new(), 0usize),
            |inst| {
                let files = inst
                    .files
                    .iter()
                    .map(|p| {
                        p.file_name().map_or_else(
                            || p.display().to_string(),
                            |n| n.to_string_lossy().into_owned(),
                        )
                    })
                    .collect();
                (files, inst.text.chars().count())
            },
        );
    let limits = &config.limits;
    let model_display = top.model.as_deref().map(|wire_id| {
        ModelId::try_new(wire_id.to_owned()).map_or_else(
            |_| harutal_config::schema::short_model_id(wire_id).to_owned(),
            |model_id| {
                config
                    .providers
                    .get(&config.agent.provider)
                    .and_then(|provider| provider.models.get(&model_id))
                    .map_or_else(
                        || harutal_config::schema::default_model_display_name(&model_id).to_owned(),
                        |model| model.effective_display_name(&model_id).to_owned(),
                    )
            },
        )
    });
    TooltipData {
        last_input_tokens: top.last_input_tokens,
        last_cached_input_tokens: top.last_cached_input_tokens,
        session_cache: view
            .active_session()
            .map_or_else(Default::default, |s| s.projection.context.session_cache),
        since_compaction_cache: view.active_session().map_or_else(Default::default, |s| {
            s.projection.context.since_compaction_cache
        }),
        effective_input_tokens: top.effective_input_tokens,
        context_window: top.context_window,
        output_limit_tokens: top.output_limit_tokens,
        policy,
        summaries_count,
        summaries_chars,
        provider: top.provider.as_deref(),
        model: top.model.as_deref(),
        model_display,
        reasoning: top.reasoning.as_deref(),
        stateful_responses: top.stateful_responses,
        agents_md_files,
        agents_md_chars,
        workspace_path: top.workspace.as_deref(),
        session_count: view.sessions.len(),
        max_image_bytes: limits.max_image_bytes,
        max_images_per_message: limits.max_images_per_message,
        max_message_image_bytes: limits.max_message_image_bytes,
    }
}

pub(super) fn render_overlay_scrim(ctx: &egui::Context, id: &'static str, rect: Rect) -> bool {
    let mut dismissed = false;
    egui::Area::new(egui::Id::unique(id))
        .order(Order::Middle)
        .fade_in(false)
        .fixed_pos(rect.left_top())
        .default_size(rect.size())
        .show(ctx, |ui| {
            let resp = ui.allocate_rect(rect, Sense::click());
            ui.painter()
                .rect_filled(rect, 0.0, Color32::from_black_alpha(120));
            if resp.clicked() {
                dismissed = true;
            }
        });
    dismissed
}

pub(super) fn render_image_lightbox(
    ctx: &egui::Context,
    theme: &HarutalTheme,
    session_dir: Option<&Path>,
    preview: &LightboxPreview,
) -> bool {
    let mut close = false;
    let image = &preview.image;
    let name = image.name.as_deref().map_or_else(
        || "Attached image".to_owned(),
        |raw| sanitize_untrusted_text(raw, 80),
    );
    egui::Modal::new(egui::Id::unique("harutal_image_lightbox")).show(ctx, |ui| {
        ui.set_max_width(720.0);
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.horizontal(|ui| {
            ui.label(RichText::new(&name).strong().color(theme.fg));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(theme.quiet_button("Close preview", false)).clicked() {
                    close = true;
                }
            });
        });
        let decoded = if let Some(bytes) = preview.inline_bytes.as_deref() {
            crate::composer::decode_preview(bytes)
        } else if let Some(dir) = session_dir {
            let blob_path = SessionDir::new(dir).blob_path(&image.sha256);
            match fs::read(&blob_path) {
                Ok(bytes) => crate::composer::decode_preview(&bytes),
                Err(_) => None,
            }
        } else {
            None
        };
        if let Some(decoded) = decoded {
            let tex = ctx.load_texture(
                format!("harutal-lightbox-{}", image.sha256),
                decoded,
                egui::TextureOptions::LINEAR,
            );
            let sz = tex.resolution_vec2();
            let scale = (680.0 / sz.x.max(1.0)).min(480.0 / sz.y.max(1.0)).min(2.0);
            ui.add(egui::Image::new((tex.id(), sz * scale)));
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for chip in [
                format!("{}×{}", image.width.get(), image.height.get()),
                format!("{} bytes", image.bytes.get()),
                image.media_type.as_str().to_owned(),
            ] {
                egui::Frame::new()
                    .fill(theme.code_bg)
                    .stroke(Stroke::new(1.0, theme.hairline))
                    .corner_radius(egui::CornerRadius::same(3))
                    .inner_margin(Margin::symmetric(5, 1))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(chip)
                                .monospace()
                                .small()
                                .color(theme.fg_muted),
                        );
                    });
            }
            ui.add(
                egui::Label::new(
                    RichText::new(format!("sha256 {}", image.sha256))
                        .monospace()
                        .small()
                        .color(theme.fg_muted),
                )
                .selectable(true),
            );
        });
    });
    close
}

pub(super) fn active_session_dir(xdg: &XdgRoots, session_id: Option<SessionId>) -> Option<PathBuf> {
    let session_id = session_id?;
    Some(
        SessionDir::for_session(&xdg.sessions_dir(), &session_id)
            .root()
            .to_path_buf(),
    )
}
