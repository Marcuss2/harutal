//! Assistant, program card, and host tool row rendering.

use super::media::*;
use super::raw::*;
use super::*;

pub(super) fn render_reasoning_step(
    ui: &mut Ui,
    session_id: SessionId,
    text: &str,
    id_salt: (&'static str, u64, u64),
    block: Option<RowBlock>,
    streaming: bool,
    open_override: Option<bool>,
) -> bool {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let (label, label_color, preview) = if streaming {
        (
            "Thinking",
            theme.accent,
            latest_line_tail_preview(text, 120),
        )
    } else {
        (
            "Think",
            theme.fg_sec,
            single_line_preview(first_non_blank_line(text), 120),
        )
    };
    let job = row_atoms_with_label_color(
        label,
        label_color,
        &[(&preview, ui.visuals().weak_text_color())],
    );
    let state_id = egui::Id::unique((
        "harutal_reasoning_row",
        session_id,
        id_salt.0,
        id_salt.1,
        id_salt.2,
    ));
    let response = caretless_block(ui, state_id, block, false, open_override, job, |ui| {
        egui::Frame::new()
            .fill(theme.code_bg)
            .stroke(Stroke::new(1.0, theme.hairline))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt(("reasoning-body", id_salt))
                    .max_height(REASONING_BODY_MAX_HEIGHT)
                    .stick_to_bottom(streaming)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(text).small().color(theme.fg_sec))
                                .selectable(true)
                                .wrap(),
                        );
                    });
            });
    });
    response.open
}

pub(super) fn render_streaming_assistant(
    ui: &mut Ui,
    session_id: SessionId,
    reasoning: &str,
    text: &str,
    state: &mut TimelineState,
) {
    if !reasoning.is_empty() {
        let actively_streaming = text.is_empty();
        let open_override = if state.reset_streaming_reasoning {
            state.reset_streaming_reasoning = false;
            Some(false)
        } else {
            None
        };
        let open = render_reasoning_step(
            ui,
            session_id,
            reasoning,
            ("reasoning-stream", 0, 0),
            None,
            actively_streaming,
            open_override,
        );
        state.streaming_reasoning_open = open;
    }
    if !text.is_empty() {
        prose_block(ui, None, |ui| {
            render_markdown(ui, text);
            ui.label(RichText::new("streaming…").small().weak());
        });
    } else if reasoning.is_empty() {
        ui.label(RichText::new("Waiting for output…").small().weak());
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Program card rendering carries session, item, nested tools, timeline data, state, and block span."
)]
pub(super) fn render_program_card(
    ui: &mut Ui,
    session_id: SessionId,
    item: &UiTimelineItem,
    nested: &[usize],
    timeline: &[UiTimelineItem],
    block_summaries: &BTreeMap<BlockId, BlockSummary>,
    _state: &mut TimelineState,
    block: Option<RowBlock>,
) {
    let UiTimelineItem::Program {
        call_id,
        block_id,
        code,
        timeout,
        output,
        outcome,
        duration,
        result,
    } = item
    else {
        return;
    };
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let (status, color) = program_status(&theme, outcome.as_ref());
    let weak = ui.visuals().weak_text_color();
    let mut details: Vec<(String, Color32)> = vec![(status.to_owned(), color)];
    if let Some(duration) = duration {
        details.push((format_duration(*duration), weak));
    }
    if let Some(block_id) = block_id {
        details.push((
            block_tool_counts(*block_id, nested, timeline, block_summaries),
            weak,
        ));
    }
    if *timeout > Duration::ZERO {
        let near_timeout = duration.is_some_and(|d| d.mul_f32(1.33) >= *timeout);
        if matches!(outcome, Some(ProgramOutcome::Timeout)) || near_timeout {
            details.push((format!("timeout {}", format_duration(*timeout)), weak));
        }
    }
    if let Some(footer) = truncated_footer(result.as_ref(), *block_id) {
        details.push((footer, ui.visuals().strong_text_color()));
    }
    let detail_refs: Vec<(&str, Color32)> = details
        .iter()
        .map(|(text, color)| (text.as_str(), *color))
        .collect();
    let job = row_atoms_with_label_color("prompt", theme.fg_sec, &detail_refs);
    let state_id = egui::Id::unique(("harutal_program_row", session_id, call_id.to_string()));
    caretless_block(ui, state_id, block, false, None, job, |ui| {
        ui.add_space(4.0);
        ui.label(RichText::new("Python").small().weak());
        scroll_code_lang(ui, "program-source", code, "py", CODE_BLOCK_MAX_HEIGHT);
        render_program_output(ui, output);
        render_program_outcome(ui, outcome.as_ref(), output);
        if let Some(result) = result {
            render_program_result(ui, result, *block_id);
        }
        for &nested_index in nested {
            if let Some(nested_item) = timeline.get(nested_index) {
                let nested_block = match nested_item {
                    UiTimelineItem::HostTool { block_id, .. } => block_id.map(RowBlock::Block),
                    _ => None,
                };
                ui.indent(("nested-tools", call_id.to_string()), |ui| {
                    render_host_tool(ui, session_id, nested_item, nested_block);
                });
            }
        }
    });
}

pub(super) fn render_running_program_row(
    ui: &mut Ui,
    session_id: SessionId,
    item: &UiTimelineItem,
    block: Option<RowBlock>,
) {
    let UiTimelineItem::Program {
        call_id,
        code,
        output,
        outcome: None,
        ..
    } = item
    else {
        return;
    };
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let mut job = egui::text::LayoutJob::default();
    job.append(
        ">_ ",
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::monospace(11.0),
            color: theme.fg_muted,
            ..Default::default()
        },
    );
    job.append(
        "Running prompt",
        8.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(11.5),
            color: theme.fg_sec,
            ..Default::default()
        },
    );
    let state_id = egui::Id::unique(("harutal_program_row", session_id, call_id.to_string()));
    caretless_block(ui, state_id, block, false, None, job, |ui| {
        ui.add_space(4.0);
        egui::Frame::new()
            .fill(theme.code_bg)
            .stroke(Stroke::new(1.0, theme.hairline))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt(("running-program-body", call_id.to_string()))
                    .max_height(REASONING_BODY_MAX_HEIGHT)
                    .stick_to_bottom(true)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(code).monospace().small().color(theme.fg),
                            )
                            .selectable(true)
                            .extend(),
                        );
                        for chunk in output {
                            let (label, color) = match chunk.stream {
                                OutputStream::Stdout => ("stdout", theme.fg_sec),
                                OutputStream::Stderr => ("stderr", theme.warn),
                            };
                            ui.label(RichText::new(format!("[{label}]")).small().color(color));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&chunk.text)
                                        .monospace()
                                        .small()
                                        .color(theme.fg),
                                )
                                .selectable(true)
                                .wrap(),
                            );
                        }
                        if output.is_empty() {
                            ui.label(RichText::new("Waiting for output…").small().weak());
                        }
                    });
            });
    });
}

pub(super) fn program_status(
    theme: &HarutalTheme,
    outcome: Option<&ProgramOutcome>,
) -> (&'static str, Color32) {
    match outcome {
        None => ("running", theme.accent),
        Some(ProgramOutcome::Ok { .. }) => ("ok", theme.pos),
        Some(ProgramOutcome::Error { .. }) => ("error", theme.danger),
        Some(ProgramOutcome::Timeout) => ("timeout", theme.danger),
        Some(ProgramOutcome::Abort) => ("aborted", theme.warn),
        Some(ProgramOutcome::OutputLimit) => ("output limit", theme.danger),
        Some(ProgramOutcome::WorkerExit { .. }) => ("worker exit", theme.danger),
    }
}

pub(super) fn truncated_footer(
    result: Option<&UiToolResult>,
    block_id: Option<BlockId>,
) -> Option<String> {
    let result = result?;
    let block_id = block_id?;
    let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = &result.outcome else {
        return None;
    };
    let footer = block_footer(block_id);
    if text.trim_end().ends_with(&footer) || text.contains("[truncated:") {
        Some(footer)
    } else {
        None
    }
}

pub(super) fn block_tool_counts(
    block_id: BlockId,
    nested: &[usize],
    timeline: &[UiTimelineItem],
    block_summaries: &BTreeMap<BlockId, BlockSummary>,
) -> String {
    let tools: BTreeMap<ToolName, u32> = if let Some(summary) = block_summaries.get(&block_id) {
        summary.tools.clone()
    } else {
        let mut counts: BTreeMap<ToolName, u32> = BTreeMap::new();
        for &index in nested {
            if let Some(UiTimelineItem::HostTool { call, .. }) = timeline.get(index) {
                *counts.entry(call.tool_name()).or_insert(0) += 1;
            }
        }
        counts
    };
    let total: u32 = tools.values().sum();
    if total == 0 {
        return "0 tool calls".to_owned();
    }
    let breakdown = tools
        .iter()
        .map(|(name, count)| format!("{name} ×{count}"))
        .collect::<Vec<_>>()
        .join(", ");
    let noun = if total == 1 {
        "tool call"
    } else {
        "tool calls"
    };
    format!("{total} {noun} ({breakdown})")
}

pub(super) fn render_program_output(ui: &mut Ui, output: &[UiProgramOutput]) {
    if output.is_empty() {
        return;
    }
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    ui.label(RichText::new("Output").small().weak());
    let mut groups: Vec<(OutputStream, String)> = Vec::new();
    for chunk in output {
        if let Some((stream, text)) = groups.last_mut()
            && *stream == chunk.stream
        {
            text.push_str(&chunk.text);
        } else {
            groups.push((chunk.stream, chunk.text.clone()));
        }
    }
    ScrollArea::vertical()
        .id_salt("program-output")
        .max_height(OUTPUT_MAX_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (stream, text) in &groups {
                let (label, color) = match stream {
                    OutputStream::Stdout => ("stdout", ui.visuals().text_color()),
                    OutputStream::Stderr => ("stderr", theme.warn),
                };
                ui.label(RichText::new(format!("[{label}]")).small().color(color));
                ui.add(
                    egui::Label::new(RichText::new(text).monospace())
                        .selectable(true)
                        .wrap(),
                );
            }
        });
}

pub(super) fn render_program_outcome(
    ui: &mut Ui,
    outcome: Option<&ProgramOutcome>,
    output: &[UiProgramOutput],
) {
    match outcome {
        None => {
            ui.label(RichText::new("Program has not ended yet.").small().weak());
        }
        Some(ProgramOutcome::Ok { value }) => {
            if let Some(value) = value {
                ui.label(RichText::new("Result").small().weak());
                scroll_code_lang(
                    ui,
                    "program-result-value",
                    &pretty_json(value),
                    "json",
                    CODE_BLOCK_MAX_HEIGHT,
                );
            }
        }
        Some(ProgramOutcome::Error { message }) => {
            render_program_failure(ui, "error", message, output);
        }
        Some(ProgramOutcome::Timeout) => {
            render_program_failure(ui, "timeout", "the program exceeded its timeout", output);
        }
        Some(ProgramOutcome::Abort) => {
            render_program_failure(ui, "aborted", "the program was stopped", output);
        }
        Some(ProgramOutcome::OutputLimit) => {
            render_program_failure(
                ui,
                "output limit",
                "the program exceeded its output limit",
                output,
            );
        }
        Some(ProgramOutcome::WorkerExit { exit_code }) => {
            let message = match exit_code {
                Some(code) => format!("the worker exited unexpectedly with code {code}"),
                None => "the worker exited unexpectedly".to_owned(),
            };
            render_program_failure(ui, "worker exit", &message, output);
        }
    }
}

pub(super) fn render_program_failure(
    ui: &mut Ui,
    kind: &str,
    message: &str,
    output: &[UiProgramOutput],
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    ui.label(
        RichText::new(format!("Error kind: {kind}"))
            .strong()
            .color(theme.danger),
    );
    ui.add(
        egui::Label::new(RichText::new(message))
            .selectable(true)
            .wrap(),
    );
    match log_excerpt(output) {
        Some(excerpt) => {
            ui.label(RichText::new("Log excerpt").small().weak());
            scroll_code(ui, "program-failure-excerpt", &excerpt, OUTPUT_MAX_HEIGHT);
        }
        None => {
            ui.label(RichText::new("(no program output)").small().weak());
        }
    }
}

pub(super) fn log_excerpt(output: &[UiProgramOutput]) -> Option<String> {
    let mut combined = String::new();
    for chunk in output {
        combined.push_str(&chunk.text);
    }
    if combined.is_empty() {
        return None;
    }
    const MAX_EXCERPT_CHARS: usize = 2_000;
    let char_count = combined.chars().count();
    if char_count <= MAX_EXCERPT_CHARS {
        return Some(combined);
    }
    let skip = char_count - MAX_EXCERPT_CHARS;
    let start = combined
        .char_indices()
        .nth(skip)
        .map_or(combined.len(), |(index, _)| index);
    Some(format!("…{}", &combined[start..]))
}

pub(super) fn render_program_result(ui: &mut Ui, result: &UiToolResult, block_id: Option<BlockId>) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let duration_label = format_duration(result.duration);
    let job = row_atoms("Model-visible result", &[(&duration_label, theme.fg_muted)]);
    let state_id = ui
        .make_persistent_id("program-result")
        .with(("program-result", result.seq.0));
    caretless_block(ui, state_id, None, false, None, job, |ui| {
        match &result.outcome {
            ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => {
                scroll_code(ui, "program-result-text", text, CODE_BLOCK_MAX_HEIGHT);
                if text.contains("[truncated:") {
                    ui.label(
                        RichText::new("Result was truncated to the 64 KiB model-visible cap.")
                            .small()
                            .weak(),
                    );
                }
                if let Some(footer) = block_id.map(block_footer)
                    && text.trim_end().ends_with(&footer)
                {
                    ui.label(RichText::new(footer).monospace().strong());
                }
            }
            ToolOutcome::Ok(ToolResultPayload::HostTool(_)) => {
                ui.label(RichText::new("Unexpected nested tool result for run_code.").weak());
            }
            ToolOutcome::Err(error) => render_tool_error(ui, error),
        }
    });
}

pub(super) fn render_host_tool(
    ui: &mut Ui,
    session_id: SessionId,
    item: &UiTimelineItem,
    block: Option<RowBlock>,
) {
    let UiTimelineItem::HostTool {
        seq,
        call_id,
        call,
        result,
        ..
    } = item
    else {
        return;
    };
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let state_id = egui::Id::unique((
        "harutal_host_tool_row",
        session_id,
        seq.0,
        call_id.to_string(),
    ));
    if result.is_none() {
        let mut job = egui::text::LayoutJob::default();
        job.append(
            ">_ ",
            0.0,
            egui::TextFormat {
                font_id: egui::FontId::monospace(11.0),
                color: theme.fg_muted,
                ..Default::default()
            },
        );
        job.append(
            &format!("Running {}", call.tool_name()),
            8.0,
            egui::TextFormat {
                font_id: egui::FontId::proportional(11.5),
                color: theme.fg_sec,
                ..Default::default()
            },
        );
        caretless_block(ui, state_id, block, false, None, job, |ui| {
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(theme.code_bg)
                .stroke(Stroke::new(1.0, theme.hairline))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ScrollArea::vertical()
                        .id_salt(("host-tool-live", seq.0, call_id.to_string()))
                        .max_height(REASONING_BODY_MAX_HEIGHT)
                        .stick_to_bottom(true)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(tool_arguments_json(call))
                                        .monospace()
                                        .small()
                                        .color(theme.fg),
                                )
                                .selectable(true)
                                .extend(),
                            );
                            ui.label(RichText::new("Waiting for result…").small().weak());
                        });
                });
        });
        return;
    }
    let (status, color) = match result {
        None => ("pending", theme.warn),
        Some(result) => match result.outcome {
            ToolOutcome::Ok(_) => ("ok", theme.pos),
            ToolOutcome::Err(_) => ("error", theme.danger),
        },
    };
    let weak = ui.visuals().weak_text_color();
    let mut details: Vec<(String, Color32)> = vec![
        (single_line_preview(&host_tool_preview(call), 80), weak),
        (status.to_owned(), color),
    ];
    if let Some(result) = result {
        details.push((format_duration(result.duration), weak));
    }
    let detail_refs: Vec<(&str, Color32)> = details
        .iter()
        .map(|(text, color)| (text.as_str(), *color))
        .collect();
    let job = row_atoms_with_label_color(host_tool_label(call), theme.fg_sec, &detail_refs);
    caretless_block(ui, state_id, block, false, None, job, |ui| {
        ui.add_space(4.0);
        ui.label(RichText::new("Arguments").small().weak());
        scroll_code_lang(
            ui,
            "tool-arguments",
            &tool_arguments_json(call),
            "json",
            CODE_BLOCK_MAX_HEIGHT,
        );
        match result {
            None => {
                ui.label(RichText::new("Waiting for result…").weak());
            }
            Some(result) => render_tool_outcome(ui, call, &result.outcome),
        }
    });
}

pub(super) fn host_tool_label(call: &HostToolCall) -> &'static str {
    match call {
        HostToolCall::FsRead(_) => "Read file",
        HostToolCall::FsList(_) => "List files",
        HostToolCall::FsGlob(_) => "Find files",
        HostToolCall::FsGrep(_) => "Find text",
        HostToolCall::FsWrite(_) => "Write file",
        HostToolCall::FsEdit(_) => "Edit file",
        HostToolCall::ShellExec(_) => "Run command",
        HostToolCall::GitStatus(_) => "Git status",
        HostToolCall::GitDiff(_) => "Git diff",
        HostToolCall::GitLog(_) => "Git log",
        HostToolCall::GitShow(_) => "Git show",
        HostToolCall::AstSearch(_) => "AST search",
        HostToolCall::AstReplace(_) => "AST replace",
        HostToolCall::ContextStats(_) => "Context stats",
        HostToolCall::ContextCompact(_) => "Context compact",
        HostToolCall::ContextRecall(_) => "Context recall",
        HostToolCall::ContextSource(_) => "Context source",
        HostToolCall::AgentsSpawnRlm(_) => "Spawn subagent",
        HostToolCall::AgentsGetResult(_) => "Subagent result",
        HostToolCall::AgentsCancel(_) => "Cancel subagent",
        HostToolCall::AgentsSetResult(_) => "Set subagent result",
        HostToolCall::AgentsListModels(_) => "List RLM models",
        HostToolCall::AgentsListAgents(_) => "List subagents",
        HostToolCall::SwarmPost(_) => "Swarm post",
        HostToolCall::SwarmRead(_) => "Read swarm board",
        HostToolCall::SkillsLoad(_) => "Load skill",
        HostToolCall::SkillsSuggest(_) => "Suggest skill",
    }
}

/// One-line target preview for one host tool call.
pub(super) fn host_tool_preview(call: &HostToolCall) -> String {
    match call {
        HostToolCall::FsRead(args) => args.path.clone(),
        HostToolCall::FsList(args) => args.path.clone().unwrap_or_else(|| ".".to_owned()),
        HostToolCall::FsGlob(args) => args.pattern.clone(),
        HostToolCall::FsGrep(args) => args.pattern.clone(),
        HostToolCall::FsWrite(args) => args.path.clone(),
        HostToolCall::FsEdit(args) => args.path.clone(),
        HostToolCall::ShellExec(args) => args.command.clone(),
        HostToolCall::GitStatus(_) => "status".to_owned(),
        HostToolCall::GitDiff(args) => match (&args.base, &args.target) {
            (Some(base), Some(target)) => format!("{base}..{target}"),
            (Some(base), None) => format!("{base} vs worktree"),
            (None, _) if args.staged.unwrap_or(false) => "staged".to_owned(),
            _ => "worktree".to_owned(),
        },
        HostToolCall::GitLog(args) => args
            .rev
            .clone()
            .or_else(|| args.path.clone())
            .unwrap_or_else(|| "HEAD".to_owned()),
        HostToolCall::GitShow(args) => args.rev.clone().unwrap_or_else(|| "HEAD".to_owned()),
        HostToolCall::AstSearch(args) => args.pattern.clone(),
        HostToolCall::AstReplace(args) => format!("{} -> {}", args.pattern, args.rewrite),
        HostToolCall::ContextStats(args) => match &args.range {
            Some(range) => format!("block {}..{}", range.from.as_u64(), range.to.as_u64()),
            None => "all".to_owned(),
        },
        HostToolCall::ContextCompact(args) => {
            let ranges = args.ranges.as_ref().map_or(0, Vec::len);
            match (ranges, &args.drop_images_before) {
                (0, Some(_)) => "drop images".to_owned(),
                (count, Some(_)) => format!("{count} range(s) + drop images"),
                (count, None) => format!("{count} range(s)"),
            }
        }
        HostToolCall::ContextRecall(args) => args.block_id.to_string(),
        HostToolCall::ContextSource(args) => format!("user seq {}", args.seq.0),
        HostToolCall::AgentsSpawnRlm(args) => args
            .name
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| sanitize_untrusted_text(&args.prompt, 72)),
        HostToolCall::AgentsGetResult(args) => args.agent_id.to_string(),
        HostToolCall::AgentsCancel(args) => args.agent_id.to_string(),
        HostToolCall::AgentsSetResult(args) => args.value.prompt_metadata_summary(),
        HostToolCall::AgentsListModels(_) => "enabled models".to_owned(),
        HostToolCall::AgentsListAgents(_) => "child sessions".to_owned(),
        HostToolCall::SwarmPost(args) => sanitize_untrusted_text(&args.body, 72),
        HostToolCall::SwarmRead(args) => args
            .since_seq
            .map_or_else(|| "all posts".to_owned(), |seq| format!("since {}", seq.0)),
        HostToolCall::SkillsLoad(args) => args.name.to_string(),
        HostToolCall::SkillsSuggest(args) => {
            format!("{} ({} range(s))", args.name, args.blocks.len())
        }
    }
}

pub(super) fn tool_arguments_json(call: &HostToolCall) -> String {
    match serde_json::to_value(call) {
        Ok(value) => {
            let args = value.get("args").cloned().unwrap_or(value);
            pretty_json(&args)
        }
        Err(error) => format!("<arguments unavailable: {error}>"),
    }
}

pub(super) fn render_tool_outcome(ui: &mut Ui, call: &HostToolCall, outcome: &ToolOutcome) {
    match outcome {
        ToolOutcome::Err(error) => render_tool_error(ui, error),
        ToolOutcome::Ok(ToolResultPayload::HostTool(output)) => {
            render_host_tool_output(ui, call, output);
        }
        ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => {
            scroll_code(ui, "run-code-result", text, CODE_BLOCK_MAX_HEIGHT);
        }
    }
}

pub(super) fn render_tool_error(ui: &mut Ui, error: &ToolError) {
    let record = error.to_wire_record();
    let code = tool_error_code_text(record.code);
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    ui.label(
        RichText::new(format!("Error [{code}]"))
            .strong()
            .color(theme.danger),
    );
    ui.add(
        egui::Label::new(RichText::new(record.message))
            .selectable(true)
            .wrap(),
    );
}

pub(super) fn tool_error_code_text(code: ToolErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{code:?}"))
}

pub(super) fn render_host_tool_output(ui: &mut Ui, call: &HostToolCall, output: &HostToolOutput) {
    match output {
        HostToolOutput::FsWrite(FsWriteOutput {
            bytes,
            lines,
            created,
            diff,
            ..
        }) => {
            ui.label(
                RichText::new(format!(
                    "Wrote {bytes} bytes ({lines} lines); created: {}",
                    if *created { "yes" } else { "no" }
                ))
                .small(),
            );
            match diff {
                Some(diff) => render_diff(ui, diff),
                None => {
                    ui.label(RichText::new("No diff recorded.").weak());
                }
            }
        }
        HostToolOutput::FsEdit(FsEditOutput {
            replacements,
            diff,
            first_changed_line,
            ..
        }) => {
            ui.label(RichText::new(format!("Applied {replacements} replacement(s)")).small());
            if let Some(line) = first_changed_line {
                ui.label(RichText::new(format!("First changed line: {line}")).small());
            }
            render_diff(ui, diff);
        }
        HostToolOutput::ShellExec(output) => render_shell_output(ui, call, output),
        HostToolOutput::FsRead(FsReadOutput {
            content,
            start_line,
            end_line,
            total_lines,
            truncated,
            ..
        }) => {
            ui.label(
                RichText::new(format!(
                    "Read lines {start_line}–{end_line} of {total_lines}; truncated: {}",
                    if *truncated { "yes" } else { "no" }
                ))
                .small(),
            );
            scroll_code(ui, "fs-read-content", content, CODE_BLOCK_MAX_HEIGHT);
        }
        HostToolOutput::FsList(FsListOutput { entries }) => {
            let lines = entries
                .iter()
                .map(|entry| {
                    let size = entry
                        .size
                        .map_or_else(String::new, |size| format!(" ({size} bytes)"));
                    format!("{}{size}", entry.name)
                })
                .collect::<Vec<_>>()
                .join("\n");
            if lines.is_empty() {
                ui.label(RichText::new("(empty directory)").weak());
            } else {
                scroll_code(ui, "fs-list-entries", &lines, CODE_BLOCK_MAX_HEIGHT);
            }
        }
        HostToolOutput::FsGlob(FsGlobOutput { paths, truncated }) => {
            ui.label(
                RichText::new(format!(
                    "{} path(s); truncated: {}",
                    paths.len(),
                    if *truncated { "yes" } else { "no" }
                ))
                .small(),
            );
            scroll_code(
                ui,
                "fs-glob-paths",
                &paths.join("\n"),
                CODE_BLOCK_MAX_HEIGHT,
            );
        }
        HostToolOutput::FsGrep(FsGrepOutput { matches, truncated }) => {
            ui.label(
                RichText::new(format!(
                    "{} match(es); truncated: {}",
                    matches.len(),
                    if *truncated { "yes" } else { "no" }
                ))
                .small(),
            );
            let lines = matches
                .iter()
                .map(|item| format!("{}:{}: {}", item.path, item.line, item.text))
                .collect::<Vec<_>>()
                .join("\n");
            scroll_code(ui, "fs-grep-matches", &lines, CODE_BLOCK_MAX_HEIGHT);
        }
        HostToolOutput::GitStatus(output) => {
            ui.label(
                RichText::new(format!(
                    "{} staged, {} unstaged, {} untracked (detached: {})",
                    output.staged.len(),
                    output.unstaged.len(),
                    output.untracked.len(),
                    if output.detached { "yes" } else { "no" }
                ))
                .small(),
            );
        }
        HostToolOutput::GitDiff(output) => {
            ui.label(
                RichText::new(format!(
                    "{} file(s) changed; truncated: {}",
                    output.files.len(),
                    if output.truncated { "yes" } else { "no" }
                ))
                .small(),
            );
            if let Some(patch) = &output.patch {
                scroll_code(ui, "git-diff-patch", patch, CODE_BLOCK_MAX_HEIGHT);
            }
        }
        HostToolOutput::AstSearch(output) => {
            ui.label(
                RichText::new(format!(
                    "{} match(es){}",
                    output.total_matches,
                    if output.truncated { " (truncated)" } else { "" }
                ))
                .small(),
            );
            if !output.matches.is_empty() {
                let lines = output
                    .matches
                    .iter()
                    .map(|m| format!("{}:{}: {}", m.path, m.line, m.text))
                    .collect::<Vec<_>>()
                    .join("\n");
                scroll_code(ui, "ast-search-matches", &lines, CODE_BLOCK_MAX_HEIGHT);
            }
        }
        HostToolOutput::AstReplace(output) => {
            let mode = if output.dry_run { " (dry run)" } else { "" };
            ui.label(
                RichText::new(format!(
                    "{} replacement(s) across {} file(s){mode}{}",
                    output.replacements,
                    output.files_changed,
                    if output.truncated { " (truncated)" } else { "" }
                ))
                .small(),
            );
            if !output.changes.is_empty() {
                let lines = output
                    .changes
                    .iter()
                    .map(|c| format!("{}:{}: {} -> {}", c.path, c.line, c.before, c.after))
                    .collect::<Vec<_>>()
                    .join("\n");
                scroll_code(ui, "ast-replace-changes", &lines, CODE_BLOCK_MAX_HEIGHT);
            }
        }
        HostToolOutput::GitLog(output) => {
            ui.label(
                RichText::new(format!(
                    "{} commit(s); truncated: {}",
                    output.commits.len(),
                    if output.truncated { "yes" } else { "no" }
                ))
                .small(),
            );
        }
        HostToolOutput::GitShow(output) => {
            ui.label(RichText::new(format!("{} — {}", output.short_oid, output.subject)).small());
            if let Some(patch) = &output.patch {
                scroll_code(ui, "git-show-patch", patch, CODE_BLOCK_MAX_HEIGHT);
            }
        }
        HostToolOutput::ContextStats(stats) | HostToolOutput::ContextCompact(stats) => {
            scroll_code_lang(
                ui,
                "context-stats",
                &pretty_json(stats),
                "json",
                CODE_BLOCK_MAX_HEIGHT,
            );
        }
        HostToolOutput::ContextRecall(output) => {
            let end = output.offset + output.text.chars().count() as u64;
            ui.label(
                RichText::new(format!(
                    "Recalled {} chars {}–{end} of {}; truncated: {}",
                    output.block_id,
                    output.offset,
                    output.total_chars,
                    if output.truncated { "yes" } else { "no" }
                ))
                .small(),
            );
            scroll_code(
                ui,
                "context-recall-text",
                &output.text,
                CODE_BLOCK_MAX_HEIGHT,
            );
        }
        HostToolOutput::ContextSource(output) => {
            let end = output.offset + output.text.chars().count() as u64;
            ui.label(
                RichText::new(format!(
                    "{} User source {} ({}) chars {}–{end} of {}; truncated: {}; redacted: {}",
                    output.tag,
                    output.source,
                    output.state.label(),
                    output.offset,
                    output.total_chars,
                    if output.truncated { "yes" } else { "no" },
                    if output.redacted { "yes" } else { "no" }
                ))
                .small(),
            );
            scroll_code(
                ui,
                "context-source-text",
                &output.text,
                CODE_BLOCK_MAX_HEIGHT,
            );
        }
        HostToolOutput::AgentsSpawnRlm(output) => {
            ui.label(
                RichText::new(format!(
                    "Subagent {} ({}) on {} ({})",
                    output.name,
                    output.status,
                    output.model,
                    output
                        .branch
                        .as_ref()
                        .map_or_else(|| "inherit".to_owned(), ToString::to_string)
                ))
                .small(),
            );
        }
        HostToolOutput::AgentsGetResult(output) => {
            ui.label(
                RichText::new(format!(
                    "Subagent {} ({}, {} ms)",
                    output.name,
                    output.status,
                    output.duration.as_millis()
                ))
                .small(),
            );
            if let Some(text) = &output.text {
                scroll_code(ui, "agents-get-result-text", text, CODE_BLOCK_MAX_HEIGHT);
            }
            if let Some(data) = &output.data {
                ui.label(
                    RichText::new(format!(
                        "Structured data: {}",
                        data.prompt_metadata_summary()
                    ))
                    .small(),
                );
            }
        }
        HostToolOutput::AgentsCancel(output) => {
            ui.label(
                RichText::new(format!(
                    "Cancelled {} ({} descendants)",
                    output.agent_id, output.descendants_cancelled
                ))
                .small(),
            );
        }
        HostToolOutput::SwarmPost(output) => {
            ui.label(
                RichText::new(format!(
                    "Swarm post {} at seq {} ({} mention(s))",
                    output.post_id,
                    output.seq.0,
                    output.mentions.len()
                ))
                .small(),
            );
        }
        HostToolOutput::SwarmRead(output) => {
            ui.label(RichText::new(format!("{} board post(s)", output.posts.len())).small());
        }
        HostToolOutput::AgentsSetResult(output) => {
            ui.label(
                RichText::new(format!(
                    "Stored subagent result: {}",
                    output.stored.prompt_metadata_summary()
                ))
                .small(),
            );
        }
        HostToolOutput::AgentsListModels(output) => {
            ui.label(
                RichText::new(format!("{} RLM-enabled model(s)", output.models.len())).small(),
            );
        }
        HostToolOutput::AgentsListAgents(output) => {
            ui.label(RichText::new(format!("{} child session(s)", output.agents.len())).small());
        }
        HostToolOutput::SkillsLoad(output) => {
            ui.label(
                RichText::new(format!(
                    "Loaded skill {} ({} file(s))",
                    output.detail.summary.name,
                    output.detail.files.len()
                ))
                .small(),
            );
        }
        HostToolOutput::SkillsSuggest(output) => {
            ui.label(
                RichText::new(format!(
                    "Suggested skill {} ({})",
                    output.name, output.suggestion_id
                ))
                .small(),
            );
        }
    }
}

pub(super) fn render_shell_output(ui: &mut Ui, call: &HostToolCall, output: &ShellExecOutput) {
    if let HostToolCall::ShellExec(args) = call {
        ui.add(
            egui::Label::new(RichText::new(format!("Command: {}", args.command)).monospace())
                .selectable(true)
                .wrap(),
        );
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "Cwd: {}",
                    args.cwd.as_deref().unwrap_or("(workspace default)")
                ))
                .monospace(),
            )
            .selectable(true)
            .wrap(),
        );
    }
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let (exit, exit_fg, exit_bg) = match output.exit_code {
        Some(0) => ("exit code 0".to_owned(), theme.pos, theme.pos_soft),
        Some(code) => (format!("exit code {code}"), theme.danger, theme.danger_soft),
        None => (
            "exit code none (signal or timeout)".to_owned(),
            theme.warn,
            theme.warn_soft,
        ),
    };
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        egui::Frame::new()
            .fill(exit_bg)
            .corner_radius(CornerRadius::same(3))
            .inner_margin(Margin::symmetric(6, 1))
            .show(ui, |ui| {
                ui.label(RichText::new(exit).small().monospace().color(exit_fg));
            });
        if output.timed_out {
            egui::Frame::new()
                .fill(theme.danger_soft)
                .corner_radius(CornerRadius::same(3))
                .inner_margin(Margin::symmetric(6, 1))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("timeout: yes")
                            .small()
                            .monospace()
                            .color(theme.danger),
                    );
                });
        } else {
            ui.label(RichText::new("timeout: no").small().color(theme.fg_muted));
        }
    });
    if !output.stdout.is_empty() {
        ui.label(RichText::new("stdout").small().weak());
        scroll_code(ui, "shell-stdout", &output.stdout, OUTPUT_MAX_HEIGHT);
    }
    if !output.stderr.is_empty() {
        ui.label(RichText::new("stderr").small().weak());
        scroll_code(ui, "shell-stderr", &output.stderr, OUTPUT_MAX_HEIGHT);
    }
    if output.stdout.is_empty() && output.stderr.is_empty() {
        ui.label(RichText::new("(no captured output)").weak());
    }
}

pub(super) fn render_diff(ui: &mut Ui, diff: &str) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    ui.label(RichText::new("Diff").small().color(theme.fg_muted));
    if diff.is_empty() {
        ui.label(RichText::new("(empty diff)").small().color(theme.fg_muted));
        return;
    }
    render_non_wrapping_diff(ui, "tool-diff", diff, &theme, DIFF_MAX_HEIGHT);
}
