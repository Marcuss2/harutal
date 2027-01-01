//! App event loop, screen rendering, and modal overlays.
//!
//! Transfers the A + B + D workspace layout:
//! - Collapsible left session sidebar (`Ctrl+B`; overlay drawer `< 880 px`).
//! - Zero permanent right Diffs/Inspector column: the top-bar segmented mode switch flips the
//!   full-width stage between `Session` (Context Tape + DSH Focus Canvas) and `Review`
//!   (full-width diff review with inline line comments), plus `Mission Control` (`Ctrl+0`).
//!   Context telemetry lives in the Context Tape readout's Paradox card, so there is no separate
//!   Context or Log stage and no bottom telemetry bar.

use super::*;

impl eframe::App for HarutalApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_background(&ctx);
        self.settings.refresh_detected_response_states_throttled();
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
        let review_sources = if self.workspace_mode == WorkspaceMode::Review {
            self.cached_review_sources(&file_changes)
        } else {
            std::sync::Arc::new(std::collections::BTreeMap::new())
        };

        // Approval keyboard intercept runs first only while the pinned approval card is visible.
        let expanded_canvas = self.sidebar_expanded && !self.settings_open && !self.skills_open;
        let approval_card_visible = !expanded_canvas
            && self.workspace_mode == WorkspaceMode::Session
            && !self.settings_open
            && !self.skills_open
            && self.view.session_load_error.is_none();
        if approval_card_visible
            && let Some(data) = self.active_approval_data()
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

        // 1. Slide-out left sidebar (compact -> medium side-by-side -> full-width expanded).
        let mut sidebar_actions = Vec::new();
        let mut top_bar_actions: Vec<TopBarAction> = Vec::new();
        let mut composer_output = ComposerOutput::default();
        let mut approval_action: Option<ApprovalCardAction> = None;
        let mut open_workspace_clicked = false;
        let mut open_settings_clicked = false;
        let mut timeline_actions: Vec<TimelineAction> = Vec::new();
        let mut tape_actions: Vec<ContextTapeAction> = Vec::new();
        let mut review_actions: Vec<ReviewAction> = Vec::new();
        let mut mission_actions: Vec<MissionAction> = Vec::new();
        let mut skills_browser_actions = Vec::new();
        let mut top_bar_bottom = viewport_rect.top() + crate::os_theme::TOP_BAR_HEIGHT;
        let pending_suggestions_count = self.skills_browser.pending_suggestions.len();
        let warnings_unread = self
            .warnings_drawer
            .unread_count(self.view.active_session());
        let warnings_total = self.warnings_drawer.total_count(self.view.active_session());

        if expanded_canvas {
            let expanded_frame = egui::Frame::new()
                .fill(self.theme.win_alt)
                .inner_margin(Margin::ZERO);
            let panel_actions = egui::CentralPanel::default()
                .frame(expanded_frame)
                .show(ui, |ui| {
                    show_sidebar_with_options(
                        ui,
                        &self.view,
                        self.settings_open,
                        SidebarOptions {
                            show_close_button: false,
                            expanded: true,
                            progressive_disclosure: true,
                            tooltips: Some(&mut self.tooltips),
                            review: Some(&mut self.mission_review),
                            nav: Some(&mut self.sidebar_nav),
                            skills_open: self.skills_open,
                            pending_suggestions_count,
                        },
                    )
                })
                .inner;
            sidebar_actions.extend(panel_actions);
        } else {
            let max_side_by_side = Self::sidebar_max_side_by_side(viewport_width);
            if !narrow_sidebar && self.sidebar_open {
                let rendered_w = self
                    .sidebar_width
                    .clamp(SIDEBAR_MIN_WIDTH, max_side_by_side);
                let panel_resp = egui::Panel::left("harutal_sidebar")
                    .resizable(false)
                    .exact_size(rendered_w)
                    .show_separator_line(false)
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
                            SidebarOptions {
                                show_close_button: false,
                                expanded: false,
                                progressive_disclosure: true,
                                tooltips: Some(&mut self.tooltips),
                                review: Some(&mut self.mission_review),
                                nav: Some(&mut self.sidebar_nav),
                                skills_open: self.skills_open,
                                pending_suggestions_count,
                            },
                        )
                    });
                sidebar_actions.extend(panel_resp.inner);

                // Custom 6 px draggable right-edge splitter with readability-floor snap guardrail.
                let panel_rect = panel_resp.response.rect;
                let splitter_x = panel_rect.right();
                let splitter_rect = Rect::from_center_size(
                    egui::pos2(splitter_x, panel_rect.center().y),
                    egui::vec2(6.0, panel_rect.height()),
                );
                let splitter_resp = ui
                    .interact(
                        splitter_rect,
                        egui::Id::unique("harutal_sidebar_splitter"),
                        Sense::click_and_drag(),
                    )
                    .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
                if splitter_resp.double_clicked() {
                    self.sidebar_width = SIDEBAR_DEFAULT_WIDTH;
                    self.sidebar_saved_width = SIDEBAR_DEFAULT_WIDTH;
                } else if splitter_resp.drag_started() {
                    self.sidebar_saved_width = self
                        .sidebar_width
                        .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_SAVED_WIDTH_CAP);
                } else if splitter_resp.dragged() {
                    let desired = ctx.pointer_interact_pos().map_or_else(
                        || self.sidebar_width + splitter_resp.drag_delta().x,
                        |pos| pos.x - viewport_rect.left(),
                    );
                    if desired > max_side_by_side + SIDEBAR_SNAP_PULL_PX {
                        self.sidebar_expanded = true;
                        self.settings_open = false;
                    } else {
                        self.sidebar_width = desired.clamp(SIDEBAR_MIN_WIDTH, max_side_by_side);
                        self.sidebar_saved_width = self.sidebar_width.min(SIDEBAR_SAVED_WIDTH_CAP);
                    }
                }
                let (line_w, line_color) = if splitter_resp.dragged() || splitter_resp.hovered() {
                    (2.0, self.theme.accent)
                } else {
                    (1.0, self.theme.hairline)
                };
                ui.painter().vline(
                    splitter_x,
                    panel_rect.y_range(),
                    Stroke::new(line_w, line_color),
                );
            }

            // 2. Full-width central workspace stage (no permanent right Diffs/Inspector column).
            let central_frame = egui::Frame::new()
                .fill(self.theme.win_bg)
                .inner_margin(Margin::ZERO);
            egui::CentralPanel::default()
                .frame(central_frame)
                .show(ui, |ui| {
                    let session_title = self.active_session_title();
                    let lineage_trail = self.active_lineage_trail();
                    let utility_title = if self.settings_open {
                        Some("Settings")
                    } else if self.skills_open {
                        Some("Skills")
                    } else if self.view.workspace.is_none() {
                        Some("Workspace")
                    } else if let Some(err) = &self.view.session_load_error {
                        Some(if err.repairable {
                            "Log recovery"
                        } else {
                            "Corrupted log"
                        })
                    } else {
                        None
                    };

                    let top_bar_resp = egui::Panel::top("harutal_central_top_bar")
                        .show_separator_line(false)
                        .frame(egui::Frame::NONE)
                        .show(ui, |ui| {
                            if let Some(title) = utility_title {
                                let back = if (self.settings_open || self.skills_open)
                                    && self.view.workspace.is_some()
                                    && self.view.active_session_id.is_some()
                                {
                                    Some("Back to session")
                                } else {
                                    None
                                };
                                top_bar_actions =
                                    show_utility_top_bar(ui, title, narrow_sidebar, back);
                            } else {
                                top_bar_actions = show_session_top_bar(
                                    ui,
                                    &self.view.top_bar,
                                    &session_title,
                                    SessionTopBarOptions {
                                        narrow_sidebar,
                                        file_changes_count: file_changes.len(),
                                        mode: self.workspace_mode,
                                        diff_added,
                                        diff_removed,
                                        lineage_trail: &lineage_trail,
                                        warnings_unread,
                                        warnings_total,
                                        warnings_open: self.warnings_drawer.open,
                                    },
                                );
                            }
                        });
                    top_bar_bottom = top_bar_resp.response.rect.bottom();

                    if self.view.workspace.is_none() && !self.settings_open && !self.skills_open {
                        render_no_workspace_welcome(
                            ui,
                            &self.theme,
                            &mut open_workspace_clicked,
                            &mut open_settings_clicked,
                        );
                    } else if self.settings_open {
                        self.settings.ui_with_tooltip_mode(ui, self.tooltips.mode);
                    } else if self.skills_open {
                        skills_browser_actions = show_skills_browser(
                            ui,
                            &self.theme,
                            &mut self.skills_browser,
                            self.view.workspace.is_some(),
                            Some(&mut self.tooltips),
                        );
                    } else if self.view.session_load_error.is_some() {
                        let session_dir =
                            active_session_dir(&self.xdg, self.view.active_session_id);
                        timeline_actions = show_timeline_with_options(
                            ui,
                            &self.view,
                            session_dir.as_deref(),
                            &[],
                            TimelineOptions::blueprint(),
                            Some(&mut self.tooltips),
                        );
                    } else {
                        let central_w = ui.available_width();
                        let min_pad = crate::timeline::session_stage_min_pad(
                            central_w,
                            viewport_rect.height(),
                            self.theme.body_px(),
                        );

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
                            let composers = &mut self.composers;
                            let services = &mut self.composer_services;
                            let tooltips = &mut self.tooltips;
                            let bg = self.theme.win_bg;
                            let max_composer_h = (ui.available_height()
                                * COMPOSER_MAX_HEIGHT_FRACTION)
                                .max(COMPOSER_MAX_HEIGHT_FLOOR);
                            let composer_panel = egui::Panel::bottom("harutal_composer")
                                .resizable(false)
                                .size_range(0.0..=max_composer_h)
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
                                                        active_provider: active_provider.as_ref(),
                                                        active_model: active_model.as_ref(),
                                                        model_options: &model_options,
                                                        active_reasoning: active_reasoning.as_ref(),
                                                        reasoning_levels: &reasoning_levels,
                                                        tooltips: Some(tooltips),
                                                        skill_suggestions_count:
                                                            pending_suggestions_count,
                                                        skill_suggestions_open: self
                                                            .suggestion_popover
                                                            .open,
                                                        skills_catalog: self
                                                            .skills_browser
                                                            .catalog
                                                            .as_ref(),
                                                        can_compact_session: self
                                                            .view
                                                            .active_session()
                                                            .is_some_and(|s| {
                                                                s.status == SessionUiStatus::Idle
                                                            }),
                                                    }),
                                                )
                                            },
                                        )
                                    })
                                });
                            composer_output = composer_panel.inner;
                            if let Some(pill_rect) = composer_output.skill_suggestions_pill_rect {
                                let panel_top = composer_panel.response.rect.top();
                                composer_output.skill_suggestions_pill_rect =
                                    Some(egui::Rect::from_min_max(
                                        egui::pos2(pill_rect.left(), panel_top),
                                        egui::pos2(pill_rect.right(), panel_top),
                                    ));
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
                                    Some(&mut self.tooltips),
                                );
                            }
                            WorkspaceMode::Review => {
                                let active_turn_id =
                                    self.view.active_session().and_then(latest_turn_id);
                                review_actions = show_review(
                                    ui,
                                    &mut self.review,
                                    &self.theme,
                                    &file_changes,
                                    active_turn_id,
                                    review_sources.as_ref(),
                                );
                            }
                        }
                    }
                });
        }

        // Bound, focus-trapped approval review modal for inline sidebar tree-table approvals.
        let tree_table_visible = expanded_canvas
            || (!narrow_sidebar && self.sidebar_open && self.sidebar_width >= SIDEBAR_MEDIUM_WIDTH);
        if tree_table_visible {
            show_mission_approval_review(
                &ctx,
                &self.view,
                &self.theme,
                &mut self.mission_review,
                &mut mission_actions,
            );
        } else {
            self.mission_review.close(&ctx);
        }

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
                TopBarAction::SelectSession(session_id) => {
                    self.select_session(session_id);
                }
                TopBarAction::BackToSession => {
                    self.settings_open = false;
                    self.skills_open = false;
                    self.workspace_mode = WorkspaceMode::Session;
                }
                TopBarAction::OpenSettings => {
                    self.skills_open = false;
                    self.settings_open = true;
                }
                TopBarAction::OpenBudgetSettings => {
                    self.skills_open = false;
                    self.settings.select_tab(SettingsTab::Compaction);
                    self.settings_open = true;
                }
                TopBarAction::ToggleWarningsDrawer => {
                    self.warnings_drawer.open = !self.warnings_drawer.open;
                    if self.warnings_drawer.open {
                        self.refresh_app_warnings();
                    }
                }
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
                                SidebarOptions {
                                    show_close_button: true,
                                    expanded: false,
                                    progressive_disclosure: false,
                                    tooltips: Some(&mut self.tooltips),
                                    review: None,
                                    nav: Some(&mut self.sidebar_nav),
                                    skills_open: self.skills_open,
                                    pending_suggestions_count,
                                },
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
                    self.collapse_sidebar_if_expanded(viewport_width);
                    self.workspace_mode = WorkspaceMode::Session;
                    self.select_session(session_id);
                }
                MissionAction::NewSession => {
                    self.collapse_sidebar_if_expanded(viewport_width);
                    self.workspace_mode = WorkspaceMode::Session;
                    self.new_session();
                }
                MissionAction::OpenWorkspace => {
                    self.open_workspace_from_picker();
                }
                MissionAction::DecideApproval {
                    session_id,
                    approval_id,
                    decision,
                } => {
                    self.decide_approval_for_session(session_id, approval_id, decision, &ctx);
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
                ReviewAction::OpenSource(seq) => {
                    if let Some(session_id) = self.view.active_session_id {
                        self.open_source_viewer(session_id, seq, &ctx);
                    }
                }
            }
        }
        if let Some(mode) = composer_output.permission_change {
            self.change_permission_mode(mode);
        }
        if let Some((provider, model)) = composer_output.model_change {
            self.change_agent_model(provider.as_ref(), model.as_ref());
        }
        if let Some(reasoning) = composer_output.reasoning_change {
            self.change_agent_reasoning(reasoning.as_ref().map(AsRef::as_ref));
        }
        if let Some(attachment) = composer_output.preview_attachment {
            self.active_modal = Some(ActiveModal::Lightbox(LightboxPreview::from_attachment(
                &attachment,
            )));
        }
        if let Some(rect) = composer_output.skill_suggestions_pill_rect {
            self.suggestion_popover.anchor_rect = Some(rect);
        }
        if composer_output.toggle_skill_suggestions {
            self.suggestion_popover.open = !self.suggestion_popover.open;
            if self.suggestion_popover.open {
                self.refresh_pending_suggestions();
            }
        }
        if let Some(cmd) = composer_output.slash_command {
            match cmd {
                crate::slash_palette::SlashBuiltinCommand::Compact => {
                    self.request_full_compaction(&ctx);
                }
                crate::slash_palette::SlashBuiltinCommand::NewSession => {
                    self.workspace_mode = WorkspaceMode::Session;
                    self.new_session();
                }
                crate::slash_palette::SlashBuiltinCommand::OpenSkills => {
                    self.settings_open = false;
                    self.skills_open = true;
                    self.refresh_skills_browser_all();
                }
                crate::slash_palette::SlashBuiltinCommand::OpenSettings => {
                    self.skills_open = false;
                    self.settings_open = true;
                }
                crate::slash_palette::SlashBuiltinCommand::OpenWarnings => {
                    self.warnings_drawer.open = true;
                    self.refresh_app_warnings();
                }
            }
        }
        for action in skills_browser_actions {
            self.handle_skills_browser_action(action);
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
        } else if composer_output.open_budget_settings {
            self.settings.select_tab(SettingsTab::Compaction);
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
                    self.review.selected_file = Some(path.display().to_string());
                    self.workspace_mode = WorkspaceMode::Review;
                }
                TimelineAction::OpenImageLightbox(image) => {
                    self.active_modal =
                        Some(ActiveModal::Lightbox(LightboxPreview::from_session(image)));
                }
                TimelineAction::OpenSource(seq) => {
                    if let Some(session_id) = self.view.active_session_id {
                        self.open_source_viewer(session_id, seq, &ctx);
                    }
                }
                TimelineAction::OpenSession(session_id) => {
                    self.select_session(session_id);
                }
            }
        }

        // A mid-session confirmation raised from an inline control stays on the current screen.
        if !self.settings_open {
            self.settings.render_pending_confirmation(&ctx);
        }

        // Mutually exclusive blocking workspace modal (Image Lightbox or Source Viewer).
        match self.active_modal.clone() {
            Some(ActiveModal::Lightbox(preview)) => {
                let session_dir = active_session_dir(&self.xdg, self.view.active_session_id);
                if render_image_lightbox(&ctx, &self.theme, session_dir.as_deref(), &preview) {
                    self.active_modal = None;
                }
            }
            Some(ActiveModal::SourceViewer(viewer)) => {
                match render_source_viewer(&ctx, &self.theme, &viewer) {
                    SourceViewerAction::None => {}
                    SourceViewerAction::Close => self.active_modal = None,
                    SourceViewerAction::PreviousPage => self.page_source_viewer(false, &ctx),
                    SourceViewerAction::NextPage => self.page_source_viewer(true, &ctx),
                    SourceViewerAction::Stage => self.stage_source_viewer(&ctx),
                }
            }
            None => {}
        }

        // Paradox nested lockable tooltips.
        let tooltip_action = {
            let detected = self
                .view
                .top_bar
                .provider
                .as_ref()
                .zip(self.view.top_bar.model.as_ref())
                .and_then(|(id, model)| self.settings.detected_response_state(id, model));
            let data = build_tooltip_data(
                &self.view,
                self.settings.config(),
                meter_model.as_ref(),
                detected,
            );
            self.tooltips.show(&ctx, &self.theme, &data)
        };
        if let Some(action) = tooltip_action {
            match action {
                TooltipAction::OpenSettings(tab) => {
                    self.settings.select_tab(tab);
                    self.settings_open = true;
                }
                TooltipAction::RequestFullCompaction => self.request_full_compaction(&ctx),
                TooltipAction::StopCompaction => self.request_stop(&ctx),
            }
            ctx.request_repaint();
        }

        // Non-modal anchored Skill Suggestion popover above composer footer pill (ADR 0013).
        if self.suggestion_popover.open
            && !self.settings_open
            && !self.skills_open
            && !expanded_canvas
        {
            let suggestion_actions = show_suggestion_popover(
                &ctx,
                &self.theme,
                viewport_rect,
                &mut self.suggestion_popover,
                &self.skills_browser.pending_suggestions,
                self.skills_browser.catalog.as_ref(),
                self.view.workspace.is_some(),
            );
            for action in suggestion_actions {
                self.handle_suggestion_action(action);
            }
        }

        // Non-modal right-anchored Warnings & Diagnostics drawer (ADR 0041 amendment).
        if self.warnings_drawer.open && !expanded_canvas {
            let active_session = self.view.active_session();
            let warning_actions = show_warnings_drawer(
                &ctx,
                &self.theme,
                viewport_rect,
                top_bar_bottom,
                &mut self.warnings_drawer,
                active_session,
            );
            for action in &warning_actions {
                self.handle_warnings_action(action, &ctx);
            }
        }

        // Global Escape hierarchy.
        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
            if self.active_modal.is_some() {
                self.active_modal = None;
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
            } else if self.suggestion_popover.open {
                self.suggestion_popover.open = false;
            } else if self.warnings_drawer.open {
                self.warnings_drawer.open = false;
            } else if self.tooltips.pop_layer() {
                // Popped one tooltip layer.
            } else if self.context_tape.close_prefix() {
                // Hid open prefix prompt viewer.
            } else if self.review.cancel_comment() {
                // Cancelled inline diff review comment.
            } else if self.sidebar_drawer_open {
                self.sidebar_drawer_open = false;
            } else if self.skills_open {
                if self.skills_browser.preview.is_some() {
                    self.skills_browser.preview = None;
                } else {
                    self.skills_open = false;
                }
            } else if self.settings_open {
                if matches!(
                    self.settings.model_refresh_status(),
                    ModelRefreshStatus::Running { .. }
                ) {
                    let _ignored = self.settings.cancel_model_refresh();
                } else {
                    self.settings_open = false;
                }
            } else if self.sidebar_expanded {
                self.collapse_sidebar_if_expanded(viewport_width);
            }
        }

        if !self.settings_open {
            self.settings.close_model_picker();
        }
        self.process_settings_effects(&ctx);
        if self.approval_state.is_active()
            && (expanded_canvas
                || self.workspace_mode != WorkspaceMode::Session
                || self.active_approval_data().is_none())
        {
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
    detected_response_state: Option<&'a str>,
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
    let response_state_mode = top
        .provider
        .as_ref()
        .and_then(|id| config.providers.get(id))
        .map_or("stateless", |provider| {
            if provider.api == harutal_core::ids::ApiProtocol::ChatCompletions {
                "stateless"
            } else {
                provider.response_state.as_str()
            }
        });
    let model_display = top.model.as_ref().map(|model_id| {
        config
            .providers
            .get(&config.agent.provider)
            .and_then(|provider| provider.models.get(model_id))
            .map_or_else(
                || harutal_config::schema::default_model_display_name(model_id).to_owned(),
                |model| model.effective_display_name(model_id).to_owned(),
            )
    });
    TooltipData {
        idle: meter_model.is_some_and(|m| m.idle),
        full_compaction: meter_model
            .map_or(FullCompactionState::Idle, |m| m.full_compaction.clone()),
        last_input_tokens: top.last_input_tokens,
        last_cached_input_tokens: top.last_cached_input_tokens,
        session_cache: view
            .active_session()
            .map_or_else(Default::default, |s| s.projection.context.session_cache),
        since_compaction_cache: view.active_session().map_or_else(Default::default, |s| {
            s.projection.context.since_compaction_cache
        }),
        effective_input_tokens: top.effective_input_tokens,
        context_window: top.context_window.get(),
        output_limit_tokens: top.output_limit_tokens.get(),
        policy,
        summaries_count,
        summaries_chars,
        provider: top.provider.as_ref().map(AsRef::as_ref),
        model: top.model.as_ref().map(AsRef::as_ref),
        model_display,
        reasoning: top.reasoning.as_ref().map(AsRef::as_ref),
        stateful_responses: top.stateful_responses,
        response_state_mode,
        detected_response_state,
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
        match crate::timeline::media::validated_image_texture(
            ctx,
            session_dir,
            image,
            preview.inline_bytes.as_deref(),
        ) {
            crate::timeline::media::ThumbState::Loaded(tex) => {
                let sz = tex.resolution_vec2();
                let scale = (680.0 / sz.x.max(1.0)).min(480.0 / sz.y.max(1.0)).min(2.0);
                ui.add(egui::Image::new((tex.id(), sz * scale)));
            }
            crate::timeline::media::ThumbState::Unavailable(reason) => {
                ui.label(RichText::new(format!("Image unavailable: {reason}")).color(theme.warn));
            }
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

/// Outcome of one frame of the bounded verbatim user-source viewer modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceViewerAction {
    /// No interaction.
    None,
    /// Close the viewer without staging.
    Close,
    /// Load the previous Unicode-character page.
    PreviousPage,
    /// Load the next Unicode-character page.
    NextPage,
    /// Explicitly stage the displayed redacted page on the composer.
    Stage,
}

fn source_state_detail(state: harutal_core::source::SourceState) -> String {
    match state {
        harutal_core::source::SourceState::Live => "live".to_owned(),
        harutal_core::source::SourceState::Summarized {
            summary_seq,
            block_range,
        } => format!(
            "summarized in summary seq {} (block {}–{})",
            summary_seq.0,
            block_range.from.as_u64(),
            block_range.to.as_u64()
        ),
        harutal_core::source::SourceState::Archived => "archived".to_owned(),
    }
}

pub(super) fn render_source_viewer(
    ctx: &egui::Context,
    theme: &HarutalTheme,
    viewer: &SourceViewer,
) -> SourceViewerAction {
    let mut action = SourceViewerAction::None;
    let viewport = ctx.content_rect();
    let max_w = (viewport.width() - 48.0).clamp(320.0, 720.0);
    egui::Modal::new(egui::Id::unique("harutal_source_viewer")).show(ctx, |ui| {
        ui.set_max_width(max_w);
        ui.set_min_width(max_w.min(ui.available_width()));
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("User source seq {}", viewer.seq.0))
                    .strong()
                    .color(theme.fg),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(theme.quiet_button("Close source viewer", false))
                    .clicked()
                {
                    action = SourceViewerAction::Close;
                }
            });
        });

        if let Some(reason) = &viewer.unavailable {
            ui.label(
                RichText::new("Archived source unavailable")
                    .strong()
                    .color(theme.danger),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Reattach disabled: {reason}"))
                        .small()
                        .color(theme.fg_muted),
                )
                .wrap(),
            );
        } else if let Some(error) = &viewer.error {
            ui.label(
                RichText::new(format!("Cannot read user source: {error}"))
                    .small()
                    .color(theme.danger),
            );
        } else if let Some(output) = &viewer.output {
            ui.label(
                RichText::new(format!("State: {}", source_state_detail(output.state)))
                    .small()
                    .color(theme.fg_sec),
            );
            let returned = u64::try_from(output.text.chars().count()).unwrap_or(u64::MAX);
            let end = output.offset.saturating_add(returned);
            let mut meta = format!("Chars {}–{} of {}", output.offset, end, output.total_chars);
            if output.redacted {
                meta.push_str(" (redacted)");
            }
            if output.truncated {
                meta.push_str(" (more pages)");
            }
            ui.label(RichText::new(meta).small().color(theme.fg_muted));
            egui::Frame::new()
                .fill(theme.code_bg)
                .stroke(Stroke::new(1.0, theme.hairline))
                .corner_radius(egui::CornerRadius::same(crate::os_theme::CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .id_salt(("harutal_source_viewer_text", viewer.seq))
                        .max_height(320.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&output.text)
                                        .monospace()
                                        .small()
                                        .color(theme.fg),
                                )
                                .selectable(true)
                                .wrap(),
                            );
                        });
                });
            ui.label(
                RichText::new("This exact redacted page is what Stage reattach will insert.")
                    .small()
                    .color(theme.fg_muted),
            );
        }

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let can_page =
                viewer.output.is_some() && viewer.unavailable.is_none() && viewer.error.is_none();
            let has_previous = can_page && viewer.offset > 0;
            let has_next = can_page
                && viewer
                    .output
                    .as_ref()
                    .is_some_and(|output| output.truncated);
            if ui
                .add_enabled(has_previous, theme.secondary_button("Previous page"))
                .clicked()
            {
                action = SourceViewerAction::PreviousPage;
            }
            if ui
                .add_enabled(has_next, theme.secondary_button("Next page"))
                .clicked()
            {
                action = SourceViewerAction::NextPage;
            }
            let can_stage = can_page;
            let stage = ui.add_enabled(can_stage, theme.primary_button("Stage reattach"));
            let stage = if can_stage {
                stage
            } else {
                stage.on_disabled_hover_text(
                    "Reattach is disabled until a readable source page is available",
                )
            };
            if stage.clicked() {
                action = SourceViewerAction::Stage;
            }
        });
    });
    action
}

pub(super) fn active_session_dir(xdg: &XdgRoots, session_id: Option<SessionId>) -> Option<PathBuf> {
    let session_id = session_id?;
    Some(
        SessionDir::for_session(&xdg.sessions_dir(), &session_id)
            .root()
            .to_path_buf(),
    )
}
