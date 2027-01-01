//! Compaction, retry, failure, diagnostic, and load-error row rendering.

use super::media::*;
use super::raw::*;
use super::*;
use crate::os_theme::centered_column;

pub(super) fn render_compaction_card(ui: &mut Ui, card: &UiCompactionCard) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let (status_short, status_color) = match &card.status {
        UiCompactionStatus::Committed => ("committed", theme.pos),
        UiCompactionStatus::Failed { .. } => ("failed", theme.danger),
        UiCompactionStatus::Cancelled => ("cancelled", theme.warn),
        UiCompactionStatus::Unclosed => ("unclosed (interrupted)", theme.danger),
    };
    let trigger = match card.trigger {
        CompactionTrigger::ModelBlocks => "model blocks",
        CompactionTrigger::Threshold => "threshold",
        CompactionTrigger::Overflow => "overflow",
        CompactionTrigger::ManualComplete => "manual complete",
    };
    let range = match card.end_seq {
        Some(end) => format!("seq {}–{}", card.start_seq, end),
        None => format!("seq {}–?", card.start_seq),
    };
    let mut header_job = egui::text::LayoutJob::default();
    header_job.append(
        "Compaction",
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(11.5),
            color: theme.fg_sec,
            ..Default::default()
        },
    );
    header_job.append(
        trigger,
        8.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(11.5),
            color: theme.fg_muted,
            ..Default::default()
        },
    );
    header_job.append(
        status_short,
        8.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(11.5),
            color: status_color,
            ..Default::default()
        },
    );
    header_job.append(
        &range,
        8.0,
        egui::TextFormat {
            font_id: egui::FontId::monospace(11.0),
            color: theme.fg_muted,
            ..Default::default()
        },
    );
    egui::Frame::new()
        .fill(theme.view_alt)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let state_id = ui
                .make_persistent_id("compaction-card")
                .with(("compaction", card.compaction_id.to_string()));
            let open_requested = take_compaction_open(ui.ctx(), card.compaction_id);
            caretless_block(
                ui,
                state_id,
                None,
                open_requested,
                open_requested.then_some(true),
                header_job,
                |ui| {
                ui.label(
                    RichText::new(format!("Status: {status_short}"))
                        .strong()
                        .color(status_color),
                );
                if !card.prunes.is_empty() {
                    ui.label(
                        RichText::new(format!("Prune actions ({})", card.prunes.len())).strong(),
                    );
                    for prune in &card.prunes {
                        render_prune(ui, prune);
                    }
                }
                if !card.summaries.is_empty() {
                    ui.label(
                        RichText::new(format!("Summaries ({})", card.summaries.len())).strong(),
                    );
                    for summary in &card.summaries {
                        render_compaction_summary(ui, summary);
                    }
                }
                match &card.status {
                    UiCompactionStatus::Failed { error } => {
                        ui.label(RichText::new(format!("Failure: {error}")).color(theme.danger));
                    }
                    UiCompactionStatus::Unclosed => {
                        ui.label(
                            RichText::new(
                                "No compaction/end was recorded; recovery treats this transaction as interrupted and it does not alter the transcript.",
                            )
                            .color(theme.danger),
                        );
                    }
                    UiCompactionStatus::Committed | UiCompactionStatus::Cancelled => {}
                }
                ui.label(
                    RichText::new(
                        "Read-only originals for this transaction are visible in the Inspector Log tab.",
                    )
                    .small()
                    .color(theme.fg_muted),
                );
                },
            );
        });
}

pub(super) fn render_prune(ui: &mut Ui, prune: &harutal_store::projection::UiCompactionPrune) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    match &prune.action {
        PruneAction::ToolResultsDropped {
            block_id,
            replacement_text,
        } => {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(format!("seq {}", prune.seq))
                        .small()
                        .monospace()
                        .color(theme.fg_muted),
                );
                ui.label(
                    RichText::new(format!("target seq {}", prune.target_seq))
                        .small()
                        .monospace()
                        .color(theme.fg_muted),
                );
                ui.label(
                    RichText::new(format!("tool results dropped for {block_id}"))
                        .small()
                        .color(theme.fg_sec),
                );
            });
            if !replacement_text.is_empty() {
                scroll_code(
                    ui,
                    ("prune-replacement", prune.seq.0),
                    replacement_text,
                    120.0,
                );
            }
        }
        PruneAction::ImagesDropped { replacement } => {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(format!("seq {}", prune.seq))
                        .small()
                        .monospace()
                        .color(theme.fg_muted),
                );
                ui.label(
                    RichText::new(format!("target seq {}", prune.target_seq))
                        .small()
                        .monospace()
                        .color(theme.fg_muted),
                );
                let part_label = if replacement.len() == 1 {
                    "1 replacement part".to_owned()
                } else {
                    format!("{} replacement parts", replacement.len())
                };
                ui.label(
                    RichText::new(format!("images dropped ({part_label})"))
                        .small()
                        .color(theme.fg_sec),
                );
            });
            for part in replacement {
                if let UserContentPart::Text { text } = part {
                    ui.add(
                        egui::Label::new(RichText::new(text).monospace())
                            .selectable(true)
                            .wrap(),
                    );
                }
            }
        }
    }
}

pub(super) fn render_compaction_summary(ui: &mut Ui, summary: &UiCompactionSummary) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    ui.group(|ui| {
        ui.label(RichText::new(&summary.tag).monospace().strong());
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(
                RichText::new(format!(
                    "blocks {}–{}",
                    summary.block_range.from.as_u64(),
                    summary.block_range.to.as_u64()
                ))
                .small()
                .monospace()
                .color(theme.fg_sec),
            );
            ui.label(
                RichText::new(format!("anchor seq {}", summary.anchor_seq))
                    .small()
                    .monospace()
                    .color(theme.fg_muted),
            );
            ui.label(
                RichText::new(format!("{} chars", summary.chars))
                    .small()
                    .color(theme.fg_muted),
            );
        });
        if let Some(freed) = summary.chars_freed {
            ui.label(RichText::new(format!("freed {freed} chars")).small());
        }
        if let Some(model) = &summary.model {
            ui.label(RichText::new(format!("model: {model}")).small().weak());
        }
        ui.label(
            RichText::new(if summary.active {
                "live in model projection"
            } else {
                "not live (shadowed)"
            })
            .small()
            .weak(),
        );
        scroll_code(
            ui,
            ("summary-text", summary.seq.0),
            &summary.text,
            SUMMARY_TEXT_MAX_HEIGHT,
        );
    });
}

pub(super) fn render_retry(
    ui: &mut Ui,
    seq: Seq,
    attempt: NonZeroU32,
    max_attempts: NonZeroU32,
    delay: Duration,
    error: &ProviderErrorSummary,
) {
    let headline = format!(
        "Retrying request ({}/{}) in {}",
        attempt.get(),
        max_attempts.get(),
        format_retry_delay(delay)
    );
    ui.group(|ui| {
        let theme = HarutalTheme::from_ctx_arc(ui.ctx());
        ui.label(RichText::new(&headline).strong().color(theme.warn));
        ui.add(
            egui::Label::new(RichText::new(error_summary_line(error)).small())
                .selectable(true)
                .wrap(),
        );
        let state_id = ui
            .make_persistent_id("retry-details")
            .with(("retry-details", seq.0));
        caretless_block(
            ui,
            state_id,
            None,
            false,
            None,
            row_atoms("Details", &[]),
            |ui| {
                let details = error_details(error);
                ui.add(
                    egui::Label::new(RichText::new(&details).monospace())
                        .selectable(true)
                        .wrap(),
                );
                copy_button(ui, &details);
            },
        );
    });
}

pub(super) fn render_request_failure(
    ui: &mut Ui,
    seq: Seq,
    attempts: NonZeroU32,
    error: &ProviderErrorSummary,
) {
    ui.group(|ui| {
        let theme = HarutalTheme::from_ctx_arc(ui.ctx());
        let attempt_label = if attempts.get() == 1 {
            "1 attempt".to_owned()
        } else {
            format!("{} attempts", attempts.get())
        };
        ui.label(
            RichText::new(format!("Request failed after {attempt_label}"))
                .strong()
                .color(theme.danger),
        );
        ui.add(
            egui::Label::new(RichText::new(error_summary_line(error)))
                .selectable(true)
                .wrap(),
        );
        let state_id = ui
            .make_persistent_id("failure-details")
            .with(("failure-details", seq.0));
        caretless_block(
            ui,
            state_id,
            None,
            false,
            None,
            row_atoms("Details", &[]),
            |ui| {
                let details = error_details(error);
                ui.add(
                    egui::Label::new(RichText::new(&details).monospace())
                        .selectable(true)
                        .wrap(),
                );
                copy_button(ui, &details);
            },
        );
        ui.label(
            RichText::new("Send your message again to retry. There is no Resume button in v1.")
                .small()
                .weak(),
        );
    });
}

pub(super) fn error_summary_line(error: &ProviderErrorSummary) -> String {
    format!("{}: {}", error.kind, error.message)
}

pub(super) fn error_details(error: &ProviderErrorSummary) -> String {
    format!(
        "kind: {}\nstatus: {}\nprovider_request_id: {}\nmessage: {}",
        error.kind,
        error
            .status_code
            .map_or_else(|| "none".to_owned(), |code| code.to_string()),
        error.provider_request_id.as_deref().unwrap_or("none"),
        error.message
    )
}

pub(super) fn render_interrupted(ui: &mut Ui) {
    ui.group(|ui| {
        let theme = HarutalTheme::from_ctx_arc(ui.ctx());
        ui.label(RichText::new("Stream interrupted").strong().color(theme.warn));
        ui.label(
            RichText::new(
                "The last turn ended without a terminal event and was closed as interrupted. It is not retried automatically.",
            )
            .small(),
        );
    });
}

pub(super) fn render_runtime_reset(ui: &mut Ui, reason: ResetReason, shadowed: bool) {
    ui.group(|ui| {
        let theme = HarutalTheme::from_ctx_arc(ui.ctx());
        ui.label(RichText::new("Runtime reset").strong().color(theme.warn));
        ui.add(
            egui::Label::new(RichText::new(runtime_notice_text(reason)))
                .selectable(true)
                .wrap(),
        );
        if shadowed {
            ui.label(RichText::new("shadowed by compaction").small().weak());
        }
    });
}

pub(super) fn render_reminder_audit(
    ui: &mut Ui,
    seq: Seq,
    tier: ReminderTier,
    input_tokens: u64,
    effective_input_tokens: u64,
    compactable: &harutal_core::compaction::CompactableAggregate,
    summaries: &harutal_core::compaction::SummaryAggregate,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let (tier_text, color) = match tier {
        ReminderTier::Soft => ("soft", theme.accent),
        ReminderTier::Hard => ("hard", theme.warn),
        ReminderTier::Enforced => ("enforced", theme.danger),
    };
    let percent = input_tokens
        .saturating_mul(100)
        .checked_div(effective_input_tokens.max(1))
        .unwrap_or(0);
    let weak = ui.visuals().weak_text_color();
    let tokens_part = format!("{input_tokens}/{effective_input_tokens} tokens ({percent}%)");
    let blocks_part = format!("{} blocks / {} chars", compactable.count, compactable.chars);
    let summaries_part = format!("{} summaries", summaries.count);
    card_frame(ui).show(ui, |ui| {
        compact_row(
            ui,
            ("reminder", seq.0),
            row_atoms(
                "Context reminder",
                &[
                    (tier_text, color),
                    (&tokens_part, weak),
                    (&blocks_part, weak),
                    (&summaries_part, weak),
                ],
            ),
            None,
            |ui| {
                ui.label(
                    RichText::new(format!("Tier: {tier_text}"))
                        .small()
                        .strong()
                        .color(color),
                );
                ui.label(
                    RichText::new(format!(
                        "Exact provider input {input_tokens} of {effective_input_tokens} effective input tokens ({percent}%)"
                    ))
                    .small(),
                );
                ui.label(
                    RichText::new(format!(
                        "Compactable blocks: {} ({} chars, {} tool results); live summaries: {} ({} chars)",
                        compactable.count,
                        compactable.chars,
                        compactable.tool_results,
                        summaries.count,
                        summaries.chars
                    ))
                    .small(),
                );
                ui.label(
                    RichText::new(
                        "Log-only audit entry: the reminder text was appended to that request's tail and is never replayed at a historical position.",
                    )
                    .small()
                    .weak(),
                );
            },
        );
    });
}

pub(super) fn render_approval_entry(
    ui: &mut Ui,
    call: &HostToolCall,
    reason: Option<&str>,
    decision: Option<&harutal_store::projection::UiApprovalDecision>,
) {
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Approval").strong());
            ui.label(RichText::new(call.tool_name().to_string()).monospace());
            let label = match decision {
                None => "pending".to_owned(),
                Some(decision) => {
                    let actor = match decision.decided_by {
                        ApprovalActor::User => "user",
                        ApprovalActor::Policy => "policy",
                        ApprovalActor::Cancelled => "Stop",
                    };
                    match decision.decision {
                        ApprovalDecision::Once => format!("allowed once ({actor})"),
                        ApprovalDecision::Session => format!("allowed for session ({actor})"),
                        ApprovalDecision::Deny => format!("denied ({actor})"),
                    }
                }
            };
            ui.label(RichText::new(label).small().weak());
        });
        if let Some(reason) = reason {
            ui.add(
                egui::Label::new(RichText::new(reason).small())
                    .selectable(true)
                    .wrap(),
            );
        }
    });
}

pub(super) fn render_diagnostic(ui: &mut Ui, diagnostic: &SessionDiagnostic) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    match diagnostic {
        SessionDiagnostic::Error(error) => {
            ui.group(|ui| {
                ui.label(RichText::new("Error").strong().color(theme.danger));
                ui.add(
                    egui::Label::new(RichText::new(diagnostic_error_text(error)))
                        .selectable(true)
                        .wrap(),
                );
            });
        }
        SessionDiagnostic::Warning(warning) => {
            ui.group(|ui| {
                ui.label(RichText::new("Warning").strong().color(theme.warn));
                ui.add(
                    egui::Label::new(RichText::new(diagnostic_warning_text(warning)))
                        .selectable(true)
                        .wrap(),
                );
            });
        }
    }
}

pub(super) fn diagnostic_error_text(error: &DiagnosticError) -> String {
    match error {
        DiagnosticError::Image { error } => format!("Image: {error}"),
        DiagnosticError::Provider { error } => format!("Provider: {error}"),
        DiagnosticError::Store { message } => format!("Store: {message}"),
        DiagnosticError::Config { message } => format!("Config: {message}"),
        DiagnosticError::Runtime { message } => format!("Runtime: {message}"),
    }
}

pub(crate) fn diagnostic_warning_text(warning: &DiagnosticWarning) -> String {
    match warning {
        DiagnosticWarning::ContextWindowBelowBaseline {
            context_window,
            baseline,
        } => format!(
            "Context window {context_window} is below the {baseline}-token baseline; compaction thresholds were recomputed."
        ),
        DiagnosticWarning::OutputLimitExceedsBudget {
            output_limit_tokens,
            context_window,
            safety_margin_tokens,
        } => format!(
            "Output limit {output_limit_tokens} is at least the context window {context_window} minus the {safety_margin_tokens}-token safety margin; no effective input budget remains. Lower agent.output_limit_tokens or raise the model's context_window / max_output_tokens in Settings before sending."
        ),
        DiagnosticWarning::AgentsMdTruncated {
            file,
            kept_bytes,
            original_bytes,
        } => format!(
            "AGENTS.md was truncated: {} ({kept_bytes} of {original_bytes} bytes kept).",
            file.display()
        ),
        DiagnosticWarning::AgentsMdInvalidUtf8 { file } => format!(
            "AGENTS.md was skipped because it is not valid UTF-8: {}.",
            file.display()
        ),
        DiagnosticWarning::ProviderItemsDropped { count, reason, .. } => {
            provider_items_dropped_text(*count, reason)
        }
        DiagnosticWarning::CrashRecoveredBlock { block_id } => {
            format!("Block {block_id} was recovered by append-only crash recovery.")
        }
        DiagnosticWarning::CredentialFallback { name, message } => {
            format!(
                "Credential `{name}` was loaded from the fallback file instead of the system keychain: {message}"
            )
        }
        DiagnosticWarning::CredentialCleanupFailed { name, message } => {
            format!("Credential `{name}` cleanup failed: {message}")
        }
        DiagnosticWarning::RuntimeNotice { message } => message.clone(),
    }
}

fn provider_drop_summary_text(
    total: usize,
    records: usize,
    reasons: &BTreeMap<String, usize>,
) -> String {
    if records <= 1 && reasons.len() <= 1 {
        let reason = reasons.keys().next().map_or("unknown", String::as_str);
        provider_items_dropped_text(total, reason)
    } else {
        let reason_text = reasons
            .iter()
            .map(|(reason, count)| format!("{reason}: {count}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{total} provider replay items were omitted across {records} warnings ({reason_text})."
        )
    }
}

pub(super) fn render_provider_drop_summary(
    ui: &mut Ui,
    total: usize,
    records: usize,
    reasons: &BTreeMap<String, usize>,
    details: &[(String, ProviderItemDropDetail)],
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let state_id = ui.scope_id().with("provider-drop-disclosure");
    let mut state =
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), state_id, false);
    let detail = provider_drop_summary_text(total, records, reasons);
    let mut job = egui::text::LayoutJob::default();
    job.append(
        "Warning",
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(12.5),
            color: theme.warn,
            ..Default::default()
        },
    );
    job.append("\n", 0.0, egui::TextFormat::default());
    job.append(
        &detail,
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(12.5),
            color: theme.fg,
            ..Default::default()
        },
    );
    ui.group(|ui| {
        let header = ui
            .add(egui::Label::new(job).sense(Sense::click()).wrap())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Click to show which records were dropped");
        if header.clicked() {
            state.toggle(ui);
            mark_collapse_toggle(ui);
        }
        if state.is_open() {
            ui.separator();
            if details.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "This warning was recorded before per-item details were available; only the aggregate count is recorded.",
                        )
                        .small()
                        .weak(),
                    )
                    .wrap(),
                );
            } else {
                let records_label = if details.len() == 1 {
                    "1 dropped record".to_owned()
                } else {
                    format!("{} dropped records", details.len())
                };
                ui.label(RichText::new(records_label).small().weak());
                ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                    for (reason, detail) in details {
                        let block = detail.block_id.map_or_else(
                            || format!("seq {}", detail.seq.0),
                            |id| format!("{id} (seq {})", detail.seq.0),
                        );
                        let kinds = if detail.kinds.is_empty() {
                            if detail.count == 1 {
                                "1 item".to_owned()
                            } else {
                                format!("{} items", detail.count)
                            }
                        } else {
                            detail
                                .kinds
                                .iter()
                                .map(|(kind, count)| format!("{count} {kind}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("{block}, {kinds}, {reason}"))
                                    .monospace()
                                    .small(),
                            )
                            .selectable(true)
                            .wrap(),
                        );
                    }
                });
            }
        }
    });
    state.store(ui.ctx());
}

pub(super) fn render_load_error(
    ui: &mut Ui,
    error: &SessionLoadError,
    actions: &mut Vec<TimelineAction>,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let border_color = if error.repairable {
        theme.warn
    } else {
        theme.danger
    };
    ui.add_space(32.0);
    centered_column(ui, 520.0, 12.0, |ui| {
        egui::Frame::new()
            .fill(theme.view_bg)
            .stroke(Stroke::new(2.0, border_color))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 8.0;
                    ui.label(
                        RichText::new("Session could not be loaded")
                            .size(15.0)
                            .strong()
                            .color(border_color),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "Log: {}",
                                sanitize_untrusted_text(&error.filename, MAX_NAME_CHARS)
                            ))
                            .small()
                            .monospace()
                            .color(theme.fg_sec),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                    egui::Frame::new()
                        .fill(theme.code_bg)
                        .stroke(Stroke::new(1.0, theme.hairline))
                        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&error.diagnostic)
                                        .monospace()
                                        .small()
                                        .color(theme.fg),
                                )
                                .selectable(true)
                                .wrap(),
                            );
                        });
                    if error.repairable {
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "The log was not modified. Repair preserves the unreadable trailing bytes in events.jsonl.truncated and truncates only those trailing bytes.",
                                )
                                .small()
                                .color(theme.fg_muted),
                            )
                            .wrap(),
                        );
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "The log was not modified. Open the logs folder for diagnostics.",
                                )
                                .small()
                                .color(theme.fg_muted),
                            )
                            .wrap(),
                        );
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if error.repairable
                            && ui
                                .add(theme.primary_button("Repair truncated log"))
                                .clicked()
                        {
                            actions.push(TimelineAction::RepairTruncatedLog);
                        }
                        if ui.add(theme.secondary_button("Open logs")).clicked() {
                            actions.push(TimelineAction::OpenLogs);
                        }
                    });
                });
    });
}

pub(super) fn render_no_session(ui: &mut Ui, app: &AppViewModel) {
    let message = if app.workspace.is_none() {
        "Open a workspace to begin. Configure a provider in Settings."
    } else if app.sessions.is_empty() {
        "No sessions yet. Create a new session in the sidebar."
    } else {
        "Select a session from the sidebar to view its timeline."
    };
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(message).weak());
    });
}
