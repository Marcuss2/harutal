//! Raw session event browser and small formatting helpers.

use super::*;

pub(super) struct RawEventFlags {
    shadowed: HashSet<Seq>,
    failed_compactions: HashSet<Seq>,
    unclosed_compactions: HashSet<Seq>,
}

impl RawEventFlags {
    fn from_projection(projection: &UiProjection) -> Self {
        let mut shadowed = HashSet::new();
        let mut failed_compactions = HashSet::new();
        let mut unclosed_compactions = HashSet::new();
        for item in &projection.timeline {
            match item {
                UiTimelineItem::UserMessage {
                    seq,
                    shadowed: true,
                    ..
                }
                | UiTimelineItem::AssistantMessage {
                    seq,
                    shadowed: true,
                    ..
                }
                | UiTimelineItem::RuntimeReset {
                    seq,
                    shadowed: true,
                    ..
                } => {
                    shadowed.insert(*seq);
                }
                UiTimelineItem::Compaction(card) => {
                    for summary in &card.summaries {
                        for seq in &summary.shadowed_seqs {
                            shadowed.insert(*seq);
                        }
                    }
                    let target = match &card.status {
                        UiCompactionStatus::Failed { .. } => Some(&mut failed_compactions),
                        UiCompactionStatus::Unclosed => Some(&mut unclosed_compactions),
                        UiCompactionStatus::Committed | UiCompactionStatus::Cancelled => None,
                    };
                    if let Some(target) = target {
                        target.insert(card.start_seq);
                        if let Some(end) = card.end_seq {
                            target.insert(end);
                        }
                        for prune in &card.prunes {
                            target.insert(prune.seq);
                        }
                        for summary in &card.summaries {
                            target.insert(summary.seq);
                        }
                    }
                }
                _ => {}
            }
        }
        Self {
            shadowed,
            failed_compactions,
            unclosed_compactions,
        }
    }

    fn label_for(&self, seq: Seq) -> String {
        let mut marks = Vec::new();
        if self.shadowed.contains(&seq) {
            marks.push("shadowed");
        }
        if self.failed_compactions.contains(&seq) {
            marks.push("failed compaction");
        }
        if self.unclosed_compactions.contains(&seq) {
            marks.push("unclosed compaction (interrupted)");
        }
        marks.join(", ")
    }
}

/// Renders the read-only raw event view for `events`, marking shadowed events and failed or
/// unclosed compaction transactions from the current projection.
pub fn show_raw_events(ui: &mut Ui, events: &[EventEnvelope], projection: &UiProjection) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let flags = RawEventFlags::from_projection(projection);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(RichText::new("Raw events (read-only)").strong());
        egui::Frame::new()
            .fill(theme.code_bg)
            .stroke(Stroke::new(1.0, theme.hairline))
            .corner_radius(CornerRadius::same(3))
            .inner_margin(Margin::symmetric(6, 1))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(format!("{} events", events.len()))
                        .small()
                        .monospace()
                        .color(theme.fg_muted),
                );
            });
    });
    ui.label(
        RichText::new(
            "Original log events verbatim. Shadowed events and failed/unclosed compactions never alter the transcript.",
        )
        .small()
        .weak(),
    );
    ScrollArea::vertical()
        .id_salt("harutal_raw_events")
        .max_height(RAW_EVENT_MAX_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            if events.is_empty() {
                ui.label(RichText::new("No events recorded.").weak());
            }
            for envelope in events {
                let marks = flags.label_for(envelope.seq);
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    &format!("seq {}", envelope.seq.0),
                    0.0,
                    egui::TextFormat {
                        font_id: egui::FontId::monospace(11.5),
                        color: theme.fg_muted,
                        ..Default::default()
                    },
                );
                job.append(
                    envelope.event.event_type(),
                    8.0,
                    egui::TextFormat {
                        font_id: egui::FontId::proportional(12.0),
                        color: theme.fg,
                        ..Default::default()
                    },
                );
                if !marks.is_empty() {
                    job.append(
                        &marks,
                        8.0,
                        egui::TextFormat {
                            font_id: egui::FontId::proportional(11.5),
                            color: theme.warn,
                            ..Default::default()
                        },
                    );
                }
                egui::CollapsingHeader::new(job)
                    .id_salt(("raw-event", envelope.seq.0))
                    .default_open(false)
                    .show(ui, |ui| {
                        let pretty =
                            serde_json::to_string_pretty(envelope).unwrap_or_else(|error| {
                                format!("<event could not be rendered: {error}>")
                            });
                        ui.add(
                            egui::Label::new(RichText::new(&pretty).monospace())
                                .selectable(true)
                                .wrap(),
                        );
                        copy_button(ui, &pretty);
                    });
            }
        });
}

pub(super) fn pretty_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value)
        .unwrap_or_else(|error| format!("<value could not be rendered: {error}>"))
}

pub(super) fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1_000 {
        format!("{millis} ms")
    } else {
        format!("{:.1} s", millis as f64 / 1_000.0)
    }
}

pub(super) fn format_retry_delay(delay: Duration) -> String {
    let millis = delay.as_millis();
    if millis < 1_000 {
        format!("{millis}ms")
    } else if millis.is_multiple_of(1_000) {
        format!("{}s", millis / 1_000)
    } else {
        format!("{:.1}s", millis as f64 / 1_000.0)
    }
}

pub(super) fn scroll_code(ui: &mut Ui, id_salt: impl egui::AsIdSalt, text: &str, max_height: f32) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    egui::Frame::new()
        .fill(theme.code_bg)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ScrollArea::both()
                .id_salt(id_salt)
                .max_height(max_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(text).monospace().small().color(theme.fg))
                            .selectable(true)
                            .extend(),
                    );
                });
        });
}

pub(super) fn scroll_code_lang(
    ui: &mut Ui,
    id_salt: impl egui::AsIdSalt,
    text: &str,
    language: &str,
    max_height: f32,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    egui::Frame::new()
        .fill(theme.code_bg)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ScrollArea::both()
                .id_salt(id_salt)
                .max_height(max_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let job = highlight_code_job(ui, &theme, text, language);
                    ui.add(egui::Label::new(job).selectable(true).extend());
                });
        });
}

pub(super) fn copy_button(ui: &mut Ui, text: &str) {
    if ui
        .small_button("Copy")
        .on_hover_text("Copy to clipboard")
        .clicked()
    {
        ui.ctx().copy_text(text.to_owned());
    }
}
