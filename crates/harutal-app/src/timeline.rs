//! Virtualized conversation timeline and event card rendering.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Read as _;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use egui::{Color32, RichText, ScrollArea, Ui};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use harutal_core::content::{AssistantPart, ImageRef, UserContentPart};
use harutal_core::error::{
    DiagnosticError, DiagnosticWarning, SessionDiagnostic, ToolError, ToolErrorCode,
};
use harutal_core::events::{
    ApprovalActor, CompactionTrigger, EventEnvelope, OutputStream, ProgramOutcome, PruneAction,
    ReminderTier, ResetReason, ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{BlockId, CallId, Seq, Sha256Digest, ToolName};
use harutal_core::llm::ProviderErrorSummary;
use harutal_core::policy::ApprovalDecision;
use harutal_core::tools::{
    FsEditOutput, FsGlobOutput, FsGrepOutput, FsListOutput, FsReadOutput, FsWriteOutput,
    HostToolCall, HostToolOutput, ShellExecOutput,
};
use harutal_store::blobs::{self, BlobLimits};
use harutal_store::fs::SessionDir;
use harutal_store::projection::{
    InstructionsData, UiCompactionCard, UiCompactionStatus, UiCompactionSummary, UiProgramOutput,
    UiProjection, UiTimelineItem, UiToolResult, block_footer, runtime_notice_text,
};

use crate::sidebar::sanitize_untrusted_text;
use crate::view_model::{
    AppViewModel, BlockSummary, Notice, NoticeLevel, SessionLoadError, SessionViewModel,
};

/// Maximum bytes read from one local image blob for a bounded thumbnail.
const MAX_THUMBNAIL_BLOB_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum thumbnail display width in logical pixels.
const THUMBNAIL_MAX_WIDTH: f32 = 320.0;
/// Maximum thumbnail display height in logical pixels.
const THUMBNAIL_MAX_HEIGHT: f32 = 240.0;
/// Maximum decoded thumbnail edge in pixels.
/// Maximum characters kept from an untrusted image filename.
const MAX_NAME_CHARS: usize = 80;
const CODE_BLOCK_MAX_HEIGHT: f32 = 220.0;
const OUTPUT_MAX_HEIGHT: f32 = 220.0;
const DIFF_MAX_HEIGHT: f32 = 260.0;
const SUMMARY_TEXT_MAX_HEIGHT: f32 = 240.0;
const RAW_EVENT_MAX_HEIGHT: f32 = 260.0;
const DEFAULT_ROW_HEIGHT: f32 = 96.0;
const VIEWPORT_OVERSCAN: f32 = 48.0;
const WARN_COLOR: Color32 = Color32::from_rgb(220, 170, 60);
const ERROR_COLOR: Color32 = Color32::from_rgb(220, 80, 70);
const OK_COLOR: Color32 = Color32::from_rgb(90, 180, 110);
const INFO_COLOR: Color32 = Color32::from_rgb(86, 148, 230);
const DIFF_ADDED_COLOR: Color32 = Color32::from_rgb(90, 180, 110);
const DIFF_REMOVED_COLOR: Color32 = Color32::from_rgb(220, 100, 90);
const DIFF_HUNK_COLOR: Color32 = Color32::from_rgb(110, 160, 220);

/// Actions the timeline emits to the app shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineAction {
    /// Open the session logs directory without modifying the log.
    OpenLogs,
    /// Explicitly repair a truncated trailing record, preserving its bytes first.
    RepairTruncatedLog,
}

/// Renders the virtualized conversation timeline for the active session.
///
/// `session_dir` is the session's own directory (the parent of `blobs/`) used only for bounded
/// local image thumbnails; it is never fetched from the network. `raw_events` supplies verbatim
/// log envelopes for the read-only raw event view; when it is empty the session view model's
/// loaded raw events are used. Only rows intersecting the scroll viewport are rendered, and the
/// provisional streaming assistant row is the only row that reads live streaming text.
pub fn show_timeline(
    ui: &mut Ui,
    app: &AppViewModel,
    session_dir: Option<&Path>,
    raw_events: &[EventEnvelope],
) -> Vec<TimelineAction> {
    let mut actions = Vec::new();
    if let Some(error) = &app.session_load_error {
        for notice in &app.notices {
            render_notice(ui, notice);
        }
        render_load_error(ui, error, &mut actions);
        return actions;
    }
    let Some(session) = app.active_session() else {
        render_no_session(ui, app);
        return actions;
    };
    let events = if raw_events.is_empty() {
        session.raw_events()
    } else {
        raw_events
    };
    let raw_toggle_id = egui::Id::unique("harutal_raw_events_open");
    let mut raw_open = ui
        .ctx()
        .data(|data| data.get_temp::<bool>(raw_toggle_id).unwrap_or(false));
    ui.horizontal_wrapped(|ui| {
        if events.is_empty() {
            ui.label(RichText::new("Raw events unavailable (log not loaded)").small().weak());
        } else if ui
            .selectable_label(
                raw_open,
                format!("Raw events (read-only) · {}", events.len()),
            )
            .on_hover_text(
                "Show original log events verbatim, including shadowed events and failed/unclosed compactions",
            )
            .clicked()
        {
            raw_open = !raw_open;
            ui.ctx().data_mut(|data| data.insert_temp(raw_toggle_id, raw_open));
        }
    });
    if raw_open && !events.is_empty() {
        show_raw_events(ui, events, &session.projection);
        ui.separator();
    }
    render_session_timeline(ui, app, session, session_dir);
    actions
}

enum RowKind {
    AppNotice(Notice),
    Instructions,
    Item(usize),
    ProgramGroup {
        program: usize,
        nested: Vec<usize>,
    },
    Streaming,
    Interrupted,
    SessionNotice(Notice),
    EmptyHint,
    ProviderDropSummary {
        total: usize,
        records: usize,
        reasons: BTreeMap<String, usize>,
    },
}

fn build_rows(app: &AppViewModel, session: &SessionViewModel) -> Vec<RowKind> {
    let mut rows = Vec::new();
    for notice in &app.notices {
        rows.push(RowKind::AppNotice(notice.clone()));
    }
    let timeline = session.timeline();
    let has_instructions = session.instructions().is_some();
    let has_streaming =
        !session.streaming_text.is_empty() || !session.streaming_reasoning.is_empty();
    let has_session_content = !timeline.is_empty() || has_streaming;
    if has_instructions {
        rows.push(RowKind::Instructions);
    }
    let mut program_by_call: HashMap<CallId, usize> = HashMap::new();
    for (index, item) in timeline.iter().enumerate() {
        if let UiTimelineItem::Program { call_id, .. } = item {
            program_by_call.insert(call_id.clone(), index);
        }
    }
    let mut nested_by_program: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut attached: HashSet<usize> = HashSet::new();
    for (index, item) in timeline.iter().enumerate() {
        if let UiTimelineItem::HostTool { parent_call_id, .. } = item
            && let Some(&program_index) = program_by_call.get(parent_call_id)
        {
            nested_by_program
                .entry(program_index)
                .or_default()
                .push(index);
            attached.insert(index);
        }
    }
    let mut index = 0;
    while index < timeline.len() {
        if attached.contains(&index) {
            index += 1;
            continue;
        }
        if let UiTimelineItem::Diagnostic {
            diagnostic: SessionDiagnostic::Warning(DiagnosticWarning::ProviderItemsDropped { .. }),
            ..
        } = &timeline[index]
        {
            let mut total = 0usize;
            let mut records = 0usize;
            let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
            while let Some(UiTimelineItem::Diagnostic {
                diagnostic:
                    SessionDiagnostic::Warning(DiagnosticWarning::ProviderItemsDropped {
                        count,
                        reason,
                    }),
                ..
            }) = timeline.get(index)
            {
                total = total.saturating_add(*count);
                records = records.saturating_add(1);
                let entry = reasons.entry(reason.clone()).or_default();
                *entry = entry.saturating_add(*count);
                index += 1;
            }
            rows.push(RowKind::ProviderDropSummary {
                total,
                records,
                reasons,
            });
            continue;
        }
        if let UiTimelineItem::Program { .. } = &timeline[index] {
            let nested = nested_by_program.remove(&index).unwrap_or_default();
            rows.push(RowKind::ProgramGroup {
                program: index,
                nested,
            });
        } else {
            rows.push(RowKind::Item(index));
        }
        index += 1;
    }
    if has_streaming {
        rows.push(RowKind::Streaming);
    }
    if session.interrupted {
        rows.push(RowKind::Interrupted);
    }
    for notice in &session.notices {
        rows.push(RowKind::SessionNotice(notice.clone()));
    }
    if !has_session_content && session.notices.is_empty() {
        rows.push(RowKind::EmptyHint);
    }
    rows
}

fn render_session_timeline(
    ui: &mut Ui,
    app: &AppViewModel,
    session: &SessionViewModel,
    session_dir: Option<&Path>,
) {
    let rows = build_rows(app, session);
    if rows.is_empty() {
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("No messages yet. Type below and press Enter to send.").weak());
        });
        return;
    }
    let heights_id = egui::Id::unique(("harutal_timeline_row_heights", session.session_id));
    let heights: HashMap<usize, f32> = ui.ctx().data(|data| {
        data.get_temp::<HashMap<usize, f32>>(heights_id)
            .unwrap_or_default()
    });
    let spacing = ui.spacing().item_spacing.y;
    let total: f32 = rows
        .iter()
        .enumerate()
        .map(|(index, _)| heights.get(&index).copied().unwrap_or(DEFAULT_ROW_HEIGHT) + spacing)
        .sum();
    let mut rendered_heights: BTreeMap<usize, f32> = BTreeMap::new();
    ScrollArea::vertical()
        .id_salt("harutal_timeline")
        .auto_shrink([false, false])
        .show_viewport(ui, |ui, viewport| {
            ui.set_min_height(total);
            let mut cursor = 0.0_f32;
            for (index, row) in rows.iter().enumerate() {
                let estimated =
                    heights.get(&index).copied().unwrap_or(DEFAULT_ROW_HEIGHT) + spacing;
                let top = cursor;
                let bottom = top + estimated;
                if bottom < viewport.min.y - VIEWPORT_OVERSCAN
                    || top > viewport.max.y + VIEWPORT_OVERSCAN
                {
                    ui.add_space(estimated);
                    cursor = bottom;
                    continue;
                }
                let before = ui.cursor().top();
                ui.scope(|ui| {
                    ui.style_mut().interaction.selectable_labels = true;
                    render_row(ui, row, session, session_dir);
                });
                let after = ui.cursor().top();
                let consumed = (after - before).max(1.0);
                rendered_heights.insert(index, (consumed - spacing).max(1.0));
                // `ui.cursor()` is in screen coordinates, shifted by the scroll offset;
                // keep the manual content cursor in content coordinates so later rows
                // are not wrongly skipped once the timeline is scrolled.
                cursor = top + consumed;
            }
        });
    if !rendered_heights.is_empty() {
        ui.ctx().data_mut(|data| {
            let stored = data.get_temp_mut_or_default::<HashMap<usize, f32>>(heights_id);
            for (index, height) in rendered_heights {
                stored.insert(index, height);
            }
        });
    }
}

fn render_row(ui: &mut Ui, row: &RowKind, session: &SessionViewModel, session_dir: Option<&Path>) {
    match row {
        RowKind::AppNotice(notice) | RowKind::SessionNotice(notice) => render_notice(ui, notice),
        RowKind::Instructions => {
            if let Some(instructions) = session.instructions() {
                render_instructions(ui, instructions);
            }
        }
        RowKind::Item(index) => {
            if let Some(item) = session.timeline().get(*index) {
                render_timeline_item(ui, item, session, session_dir);
            }
        }
        RowKind::ProgramGroup { program, nested } => {
            let timeline = session.timeline();
            if let Some(item) = timeline.get(*program) {
                render_program_card(ui, item, nested, timeline, &session.block_summaries);
            }
        }
        RowKind::Streaming => {
            render_streaming_assistant(ui, &session.streaming_reasoning, &session.streaming_text);
        }
        RowKind::Interrupted => render_interrupted(ui),
        RowKind::EmptyHint => {
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("No messages yet. Type below and press Enter to send.").weak(),
                );
            });
        }
        RowKind::ProviderDropSummary {
            total,
            records,
            reasons,
        } => render_provider_drop_summary(ui, *total, *records, reasons),
    }
}

fn render_timeline_item(
    ui: &mut Ui,
    item: &UiTimelineItem,
    session: &SessionViewModel,
    session_dir: Option<&Path>,
) {
    match item {
        UiTimelineItem::UserMessage {
            content,
            shadowed,
            protected,
            ..
        } => render_user_message(ui, content, *shadowed, *protected, session_dir),
        UiTimelineItem::AssistantMessage {
            seq,
            content,
            shadowed,
            ..
        } => render_assistant_message(ui, content, *shadowed, *seq),
        UiTimelineItem::Program { .. } => {
            render_program_card(ui, item, &[], session.timeline(), &session.block_summaries);
        }
        UiTimelineItem::HostTool { .. } => render_host_tool(ui, item),
        UiTimelineItem::Approval {
            call,
            reason,
            decision,
            ..
        } => render_approval_entry(ui, call, reason.as_deref(), decision.as_ref()),
        UiTimelineItem::Compaction(card) => render_compaction_card(ui, card),
        UiTimelineItem::RuntimeReset {
            reason, shadowed, ..
        } => render_runtime_reset(ui, *reason, *shadowed),
        UiTimelineItem::Retry {
            seq,
            attempt,
            max_attempts,
            delay,
            error,
            ..
        } => render_retry(ui, *seq, *attempt, *max_attempts, *delay, error),
        UiTimelineItem::RequestFailure {
            seq,
            attempts,
            error,
            ..
        } => render_request_failure(ui, *seq, *attempts, error),
        UiTimelineItem::Reminder {
            tier,
            input_tokens,
            effective_input_tokens,
            compactable,
            summaries,
            ..
        } => render_reminder_audit(
            ui,
            *tier,
            *input_tokens,
            *effective_input_tokens,
            compactable,
            summaries,
        ),
        UiTimelineItem::Diagnostic { diagnostic, .. } => render_diagnostic(ui, diagnostic),
    }
}

fn render_notice(ui: &mut Ui, notice: &Notice) {
    let (label, color) = match notice.level {
        NoticeLevel::Error => ("Error", ERROR_COLOR),
        NoticeLevel::Warning => ("Warning", WARN_COLOR),
        NoticeLevel::Success => ("Success", OK_COLOR),
    };
    ui.group(|ui| {
        ui.label(RichText::new(label).strong().color(color));
        ui.add(
            egui::Label::new(RichText::new(&notice.message))
                .selectable(true)
                .wrap(),
        );
    });
}

fn render_instructions(ui: &mut Ui, instructions: &InstructionsData) {
    ui.group(|ui| {
        ui.label(RichText::new("Project instructions").strong());
        if instructions.files.is_empty() {
            ui.label(RichText::new("No AGENTS.md or AGENTS.local.md files are loaded.").weak());
        } else {
            let files = instructions
                .files
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            ui.add(
                egui::Label::new(RichText::new(format!("Loaded: {files}")).small())
                    .selectable(true)
                    .wrap(),
            );
        }
        if !instructions.text.is_empty() {
            egui::CollapsingHeader::new("Show instructions")
                .id_salt("harutal_instructions")
                .default_open(false)
                .show(ui, |ui| {
                    scroll_code(
                        ui,
                        "instructions-text",
                        &instructions.text,
                        CODE_BLOCK_MAX_HEIGHT,
                    );
                });
        }
    });
}

fn render_user_message(
    ui: &mut Ui,
    content: &[UserContentPart],
    shadowed: bool,
    protected: bool,
    session_dir: Option<&Path>,
) {
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("User").strong());
            if protected {
                ui.label(RichText::new("current message").small().weak());
            }
            if shadowed {
                ui.label(RichText::new("shadowed by compaction").small().weak());
            }
        });
        for part in content {
            match part {
                UserContentPart::Text { text } => render_markdown(ui, text),
                UserContentPart::Image(image) => render_image_attachment(ui, image, session_dir),
            }
        }
    });
}

fn render_markdown(ui: &mut Ui, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let cache = markdown_cache(ui.ctx());
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    CommonMarkViewer::new().show(ui, &mut guard, text);
}

fn markdown_cache(ctx: &egui::Context) -> Arc<Mutex<CommonMarkCache>> {
    let id = egui::Id::unique("harutal_commonmark_cache");
    if let Some(cache) = ctx.data(|data| data.get_temp::<Arc<Mutex<CommonMarkCache>>>(id)) {
        return cache;
    }
    let cache = Arc::new(Mutex::new(CommonMarkCache::default()));
    ctx.data_mut(|data| data.insert_temp(id, Arc::clone(&cache)));
    cache
}

#[derive(Clone)]
enum ThumbState {
    Loaded(egui::TextureHandle),
    Unavailable(String),
}

type ThumbCache = HashMap<(Sha256Digest, Option<std::path::PathBuf>), ThumbState>;

const THUMBNAIL_CACHE_LIMIT: usize = 64;

fn thumbnail_state(
    ctx: &egui::Context,
    session_dir: Option<&Path>,
    image: &ImageRef,
) -> ThumbState {
    let cache_id = egui::Id::unique("harutal_thumbnail_cache");
    let key = (image.sha256, session_dir.map(Path::to_path_buf));
    if let Some(cached) = ctx.data(|data| {
        let cache = data.get_temp::<ThumbCache>(cache_id)?;
        cache.get(&key).cloned()
    }) {
        return cached;
    }
    let state = load_thumbnail(ctx, session_dir, image);
    let cached = state.clone();
    ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<ThumbCache>(cache_id);
        if cache.len() >= THUMBNAIL_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(key, cached);
    });
    state
}

fn load_thumbnail(ctx: &egui::Context, session_dir: Option<&Path>, image: &ImageRef) -> ThumbState {
    let Some(dir) = session_dir else {
        return ThumbState::Unavailable("session blob store is not available".to_owned());
    };
    let session = SessionDir::new(dir);
    let path = session.blob_path(&image.sha256);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ThumbState::Unavailable("image blob is missing from this session".to_owned());
        }
        Err(error) => {
            return ThumbState::Unavailable(format!(
                "image blob could not be inspected: {}",
                error.kind()
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return ThumbState::Unavailable("image blob is not a regular file".to_owned());
    }
    if metadata.len() > MAX_THUMBNAIL_BLOB_BYTES {
        return ThumbState::Unavailable(format!(
            "image blob exceeds the {MAX_THUMBNAIL_BLOB_BYTES}-byte thumbnail limit"
        ));
    }
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) => {
            return ThumbState::Unavailable(format!(
                "image blob could not be opened: {}",
                error.kind()
            ));
        }
    };
    let mut bytes = Vec::new();
    let mut limited = file.take(MAX_THUMBNAIL_BLOB_BYTES + 1);
    if let Err(error) = limited.read_to_end(&mut bytes) {
        return ThumbState::Unavailable(format!("image blob could not be read: {}", error.kind()));
    }
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_THUMBNAIL_BLOB_BYTES {
        return ThumbState::Unavailable("image blob exceeds the thumbnail byte limit".to_owned());
    }
    let actual = Sha256Digest::from_bytes(&bytes);
    if actual != image.sha256 {
        return ThumbState::Unavailable("image blob content does not match its digest".to_owned());
    }
    let limits = BlobLimits {
        max_image_bytes: MAX_THUMBNAIL_BLOB_BYTES,
        max_pixels: blobs::DEFAULT_MAX_PIXELS,
    };
    if let Err(error) = blobs::validate_image(&bytes, &limits) {
        return ThumbState::Unavailable(format!(
            "image blob is not a valid PNG/JPEG/WebP image: {error}"
        ));
    }
    let Some(color_image) = crate::composer::decode_preview(&bytes) else {
        return ThumbState::Unavailable(
            "image could not be decoded within the preview budget".to_owned(),
        );
    };
    let texture = ctx.load_texture(
        format!("harutal-thumb-{}", image.sha256),
        color_image,
        egui::TextureOptions::LINEAR,
    );
    ThumbState::Loaded(texture)
}

fn render_image_attachment(ui: &mut Ui, image: &ImageRef, session_dir: Option<&Path>) {
    let caption = image_caption(image);
    match thumbnail_state(ui.ctx(), session_dir, image) {
        ThumbState::Loaded(texture) => {
            let size = thumbnail_display_size(image);
            ui.add(egui::Image::new((texture.id(), size)));
            ui.add(
                egui::Label::new(RichText::new(&caption).small().weak())
                    .selectable(true)
                    .wrap(),
            );
        }
        ThumbState::Unavailable(reason) => {
            ui.group(|ui| {
                ui.label(
                    RichText::new("Image unavailable")
                        .strong()
                        .color(WARN_COLOR),
                );
                ui.add(
                    egui::Label::new(RichText::new(reason).small())
                        .selectable(true)
                        .wrap(),
                );
                ui.add(
                    egui::Label::new(RichText::new(&caption).small().weak())
                        .selectable(true)
                        .wrap(),
                );
            });
        }
    }
}

fn image_caption(image: &ImageRef) -> String {
    let name = image.name.as_deref().map_or_else(
        || "untitled image".to_owned(),
        |name| {
            let cleaned = sanitize_untrusted_text(name, MAX_NAME_CHARS);
            if cleaned.is_empty() {
                "untitled image".to_owned()
            } else {
                cleaned
            }
        },
    );
    format!(
        "{name} · {}×{} · {} ({})",
        image.width.get(),
        image.height.get(),
        format_bytes(image.bytes.get()),
        image.media_type.as_str()
    )
}

fn thumbnail_display_size(image: &ImageRef) -> egui::Vec2 {
    let width = image.width.get() as f32;
    let height = image.height.get() as f32;
    let scale = (THUMBNAIL_MAX_WIDTH / width)
        .min(THUMBNAIL_MAX_HEIGHT / height)
        .min(1.0);
    egui::vec2((width * scale).max(1.0), (height * scale).max(1.0))
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} bytes")
    }
}

fn render_assistant_message(ui: &mut Ui, content: &[AssistantPart], shadowed: bool, seq: Seq) {
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Assistant").strong());
            if shadowed {
                ui.label(RichText::new("shadowed by compaction").small().weak());
            }
        });
        for (index, part) in content.iter().enumerate() {
            match part {
                AssistantPart::Reasoning { text } => {
                    render_reasoning(ui, text, ("reasoning", seq.0, index as u64));
                }
                AssistantPart::Text { text } => render_markdown(ui, text),
            }
        }
    });
}

fn render_reasoning(ui: &mut Ui, text: &str, id_salt: (&'static str, u64, u64)) {
    egui::CollapsingHeader::new("Reasoning")
        .default_open(false)
        .id_salt(id_salt)
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).monospace())
                    .selectable(true)
                    .wrap(),
            );
        });
}

fn render_streaming_assistant(ui: &mut Ui, reasoning: &str, text: &str) {
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Assistant").strong());
            ui.label(RichText::new("streaming…").small().weak());
        });
        if !reasoning.is_empty() {
            render_reasoning(ui, reasoning, ("reasoning-stream", 0, 0));
        }
        if !text.is_empty() {
            render_markdown(ui, text);
        } else if reasoning.is_empty() {
            ui.label(RichText::new("Waiting for output…").weak());
        }
    });
}

fn render_program_card(
    ui: &mut Ui,
    item: &UiTimelineItem,
    nested: &[usize],
    timeline: &[UiTimelineItem],
    block_summaries: &BTreeMap<BlockId, BlockSummary>,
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
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("run_code").strong().monospace());
            let (status, color) = program_status(outcome.as_ref());
            ui.label(RichText::new(status).small().strong().color(color));
            if let Some(duration) = duration {
                ui.label(
                    RichText::new(format!("· {}", format_duration(*duration)))
                        .small()
                        .weak(),
                );
            }
            if let Some(block_id) = block_id {
                ui.label(RichText::new(format!("· block {block_id}")).small().weak());
                ui.label(
                    RichText::new(format!(
                        "· {}",
                        block_tool_counts(*block_id, nested, timeline, block_summaries)
                    ))
                    .small()
                    .weak(),
                );
            }
            if *timeout > Duration::ZERO {
                ui.label(
                    RichText::new(format!("· timeout {}", format_duration(*timeout)))
                        .small()
                        .weak(),
                );
            }
            if let Some(footer) = truncated_footer(result.as_ref(), *block_id) {
                ui.label(RichText::new(footer).monospace().strong());
            }
        });
        egui::CollapsingHeader::new("Details")
            .default_open(true)
            .id_salt(("program-details", call_id.to_string()))
            .show(ui, |ui| {
                ui.label(RichText::new("Python").small().weak());
                scroll_code(ui, "program-source", code, CODE_BLOCK_MAX_HEIGHT);
                render_program_output(ui, output);
                render_program_outcome(ui, outcome.as_ref(), output);
                if let Some(result) = result {
                    render_program_result(ui, result, *block_id);
                }
            });
        for &nested_index in nested {
            if let Some(nested_item) = timeline.get(nested_index) {
                ui.indent(("nested-tools", call_id.to_string()), |ui| {
                    render_host_tool(ui, nested_item);
                });
            }
        }
    });
}

fn program_status(outcome: Option<&ProgramOutcome>) -> (&'static str, Color32) {
    match outcome {
        None => ("running", INFO_COLOR),
        Some(ProgramOutcome::Ok { .. }) => ("ok", OK_COLOR),
        Some(ProgramOutcome::Error { .. }) => ("error", ERROR_COLOR),
        Some(ProgramOutcome::Timeout) => ("timeout", ERROR_COLOR),
        Some(ProgramOutcome::Abort) => ("aborted", WARN_COLOR),
        Some(ProgramOutcome::OutputLimit) => ("output limit", ERROR_COLOR),
        Some(ProgramOutcome::WorkerExit { .. }) => ("worker exit", ERROR_COLOR),
    }
}

fn truncated_footer(result: Option<&UiToolResult>, block_id: Option<BlockId>) -> Option<String> {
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

fn block_tool_counts(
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
    format!("{total} tool calls ({breakdown})")
}

fn render_program_output(ui: &mut Ui, output: &[UiProgramOutput]) {
    if output.is_empty() {
        return;
    }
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
                    OutputStream::Stderr => ("stderr", WARN_COLOR),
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

fn render_program_outcome(
    ui: &mut Ui,
    outcome: Option<&ProgramOutcome>,
    output: &[UiProgramOutput],
) {
    match outcome {
        None => {
            ui.label(RichText::new("Program has not ended yet.").small().weak());
        }
        Some(ProgramOutcome::Ok { value }) => {
            ui.label(RichText::new("Result").small().weak());
            scroll_code(
                ui,
                "program-result-value",
                &pretty_json(value),
                CODE_BLOCK_MAX_HEIGHT,
            );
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

fn render_program_failure(ui: &mut Ui, kind: &str, message: &str, output: &[UiProgramOutput]) {
    ui.label(
        RichText::new(format!("Error kind: {kind}"))
            .strong()
            .color(ERROR_COLOR),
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

fn log_excerpt(output: &[UiProgramOutput]) -> Option<String> {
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

fn render_program_result(ui: &mut Ui, result: &UiToolResult, block_id: Option<BlockId>) {
    egui::CollapsingHeader::new(format!(
        "Model-visible result · {}",
        format_duration(result.duration)
    ))
    .default_open(false)
    .id_salt(("program-result", result.seq.0))
    .show(ui, |ui| match &result.outcome {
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
    });
}

fn render_host_tool(ui: &mut Ui, item: &UiTimelineItem) {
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
    let tool_name = call.tool_name();
    let (status, color) = match result {
        None => ("pending", WARN_COLOR),
        Some(result) => match result.outcome {
            ToolOutcome::Ok(_) => ("ok", OK_COLOR),
            ToolOutcome::Err(_) => ("error", ERROR_COLOR),
        },
    };
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("nested · {tool_name}"))
                    .monospace()
                    .strong(),
            );
            ui.label(RichText::new(status).small().color(color));
            if let Some(result) = result {
                ui.label(
                    RichText::new(format!("· {}", format_duration(result.duration)))
                        .small()
                        .weak(),
                );
            }
        });
        egui::CollapsingHeader::new("Details")
            .default_open(true)
            .id_salt(("host-tool", seq.0, call_id.to_string()))
            .show(ui, |ui| {
                ui.label(RichText::new("Arguments").small().weak());
                scroll_code(
                    ui,
                    "tool-arguments",
                    &tool_arguments_json(call),
                    CODE_BLOCK_MAX_HEIGHT,
                );
                match result {
                    None => {
                        ui.label(RichText::new("Waiting for result…").weak());
                    }
                    Some(result) => render_tool_outcome(ui, call, &result.outcome),
                }
            });
    });
}

fn tool_arguments_json(call: &HostToolCall) -> String {
    match serde_json::to_value(call) {
        Ok(value) => {
            let args = value.get("args").cloned().unwrap_or(value);
            pretty_json(&args)
        }
        Err(error) => format!("<arguments unavailable: {error}>"),
    }
}

fn render_tool_outcome(ui: &mut Ui, call: &HostToolCall, outcome: &ToolOutcome) {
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

fn render_tool_error(ui: &mut Ui, error: &ToolError) {
    let record = error.to_wire_record();
    let code = tool_error_code_text(record.code);
    ui.label(
        RichText::new(format!("Error [{code}]"))
            .strong()
            .color(ERROR_COLOR),
    );
    ui.add(
        egui::Label::new(RichText::new(record.message))
            .selectable(true)
            .wrap(),
    );
}

fn tool_error_code_text(code: ToolErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{code:?}"))
}

fn render_host_tool_output(ui: &mut Ui, call: &HostToolCall, output: &HostToolOutput) {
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
        HostToolOutput::ContextStats(stats) | HostToolOutput::ContextCompact(stats) => {
            scroll_code(
                ui,
                "context-stats",
                &pretty_json(stats),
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
    }
}

fn render_shell_output(ui: &mut Ui, call: &HostToolCall, output: &ShellExecOutput) {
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
    let exit = match output.exit_code {
        Some(code) => format!("exit code {code}"),
        None => "exit code none (signal or timeout)".to_owned(),
    };
    ui.label(
        RichText::new(format!(
            "{exit} · timeout: {}",
            if output.timed_out { "yes" } else { "no" }
        ))
        .small(),
    );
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

fn render_diff(ui: &mut Ui, diff: &str) {
    ui.label(RichText::new("Diff").small().weak());
    if diff.is_empty() {
        ui.label(RichText::new("(empty diff)").weak());
        return;
    }
    ScrollArea::vertical()
        .id_salt("tool-diff")
        .max_height(DIFF_MAX_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for line in diff.lines() {
                let color = if line.starts_with("+++") || line.starts_with("---") {
                    DIFF_HUNK_COLOR
                } else if line.starts_with('+') {
                    DIFF_ADDED_COLOR
                } else if line.starts_with('-') {
                    DIFF_REMOVED_COLOR
                } else if line.starts_with("@@") {
                    DIFF_HUNK_COLOR
                } else {
                    ui.visuals().text_color()
                };
                ui.add(
                    egui::Label::new(RichText::new(line).monospace().color(color))
                        .selectable(true)
                        .wrap(),
                );
            }
        });
}

fn render_compaction_card(ui: &mut Ui, card: &UiCompactionCard) {
    let (status_short, status_color) = match &card.status {
        UiCompactionStatus::Committed => ("committed", OK_COLOR),
        UiCompactionStatus::Failed { .. } => ("failed", ERROR_COLOR),
        UiCompactionStatus::Cancelled => ("cancelled", WARN_COLOR),
        UiCompactionStatus::Unclosed => ("unclosed (interrupted)", ERROR_COLOR),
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
    ui.group(|ui| {
        egui::CollapsingHeader::new(
            RichText::new(format!("Compaction · {trigger} · {status_short} · {range}")).strong(),
        )
        .default_open(false)
        .id_salt(("compaction", card.compaction_id.to_string()))
        .show(ui, |ui| {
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
                    ui.label(RichText::new(format!("Failure: {error}")).color(ERROR_COLOR));
                }
                UiCompactionStatus::Unclosed => {
                    ui.label(
                        RichText::new(
                            "No compaction/end was recorded; recovery treats this transaction as interrupted and it does not alter the transcript.",
                        )
                        .color(ERROR_COLOR),
                    );
                }
                UiCompactionStatus::Committed | UiCompactionStatus::Cancelled => {}
            }
            ui.label(
                RichText::new(
                    "Read-only originals for this transaction are visible in the Raw events view.",
                )
                .small()
                .weak(),
            );
        });
    });
}

fn render_prune(ui: &mut Ui, prune: &harutal_store::projection::UiCompactionPrune) {
    match &prune.action {
        PruneAction::ToolResultsDropped {
            block_id,
            replacement_text,
        } => {
            ui.label(
                RichText::new(format!(
                    "seq {} · target seq {} · tool results dropped for block {block_id}",
                    prune.seq, prune.target_seq
                ))
                .small(),
            );
            if !replacement_text.is_empty() {
                scroll_code(ui, "prune-replacement", replacement_text, 120.0);
            }
        }
        PruneAction::ImagesDropped { replacement } => {
            ui.label(
                RichText::new(format!(
                    "seq {} · target seq {} · images dropped; {} replacement part(s)",
                    prune.seq,
                    prune.target_seq,
                    replacement.len()
                ))
                .small(),
            );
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

fn render_compaction_summary(ui: &mut Ui, summary: &UiCompactionSummary) {
    ui.group(|ui| {
        ui.label(RichText::new(&summary.tag).monospace().strong());
        ui.label(
            RichText::new(format!(
                "blocks {}–{} · anchor seq {} · {} chars",
                summary.block_range.from, summary.block_range.to, summary.anchor_seq, summary.chars
            ))
            .small(),
        );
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
        scroll_code(ui, "summary-text", &summary.text, SUMMARY_TEXT_MAX_HEIGHT);
    });
}

fn render_retry(
    ui: &mut Ui,
    seq: Seq,
    attempt: NonZeroU32,
    max_attempts: NonZeroU32,
    delay: Duration,
    error: &ProviderErrorSummary,
) {
    let headline = format!(
        "Retrying request ({}/{}) · {}",
        attempt.get(),
        max_attempts.get(),
        format_retry_delay(delay)
    );
    ui.group(|ui| {
        ui.label(RichText::new(&headline).strong().color(WARN_COLOR));
        ui.add(
            egui::Label::new(RichText::new(error_summary_line(error)).small())
                .selectable(true)
                .wrap(),
        );
        egui::CollapsingHeader::new("Details")
            .default_open(false)
            .id_salt(("retry-details", seq.0))
            .show(ui, |ui| {
                let details = error_details(error);
                ui.add(
                    egui::Label::new(RichText::new(&details).monospace())
                        .selectable(true)
                        .wrap(),
                );
                copy_button(ui, &details);
            });
    });
}

fn render_request_failure(
    ui: &mut Ui,
    seq: Seq,
    attempts: NonZeroU32,
    error: &ProviderErrorSummary,
) {
    ui.group(|ui| {
        ui.label(
            RichText::new(format!(
                "Request failed after {} attempt(s)",
                attempts.get()
            ))
            .strong()
            .color(ERROR_COLOR),
        );
        ui.add(
            egui::Label::new(RichText::new(error_summary_line(error)))
                .selectable(true)
                .wrap(),
        );
        egui::CollapsingHeader::new("Details")
            .default_open(false)
            .id_salt(("failure-details", seq.0))
            .show(ui, |ui| {
                let details = error_details(error);
                ui.add(
                    egui::Label::new(RichText::new(&details).monospace())
                        .selectable(true)
                        .wrap(),
                );
                copy_button(ui, &details);
            });
        ui.label(
            RichText::new("Send your message again to retry. There is no Resume button in v1.")
                .small()
                .weak(),
        );
    });
}

fn error_summary_line(error: &ProviderErrorSummary) -> String {
    format!("{}: {}", error.kind, error.message)
}

fn error_details(error: &ProviderErrorSummary) -> String {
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

fn render_interrupted(ui: &mut Ui) {
    ui.group(|ui| {
        ui.label(RichText::new("Stream interrupted").strong().color(WARN_COLOR));
        ui.label(
            RichText::new(
                "The last turn ended without a terminal event and was closed as interrupted. It is not retried automatically.",
            )
            .small(),
        );
    });
}

fn render_runtime_reset(ui: &mut Ui, reason: ResetReason, shadowed: bool) {
    ui.group(|ui| {
        ui.label(RichText::new("Runtime reset").strong().color(WARN_COLOR));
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

fn render_reminder_audit(
    ui: &mut Ui,
    tier: ReminderTier,
    input_tokens: u64,
    effective_input_tokens: u64,
    compactable: &harutal_core::compaction::CompactableAggregate,
    summaries: &harutal_core::compaction::SummaryAggregate,
) {
    let tier = match tier {
        ReminderTier::Soft => "soft",
        ReminderTier::Hard => "hard",
        ReminderTier::Enforced => "enforced",
    };
    ui.label(
        RichText::new(format!(
            "Compaction reminder audit · {tier} · input {input_tokens}/{effective_input_tokens} tokens · compactable {} block(s) / {} chars · summaries {} / {} chars",
            compactable.count, compactable.chars, summaries.count, summaries.chars
        ))
        .small()
        .weak(),
    );
}

fn render_approval_entry(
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

fn render_diagnostic(ui: &mut Ui, diagnostic: &SessionDiagnostic) {
    match diagnostic {
        SessionDiagnostic::Error(error) => {
            ui.group(|ui| {
                ui.label(RichText::new("Error").strong().color(ERROR_COLOR));
                ui.add(
                    egui::Label::new(RichText::new(diagnostic_error_text(error)))
                        .selectable(true)
                        .wrap(),
                );
            });
        }
        SessionDiagnostic::Warning(warning) => {
            ui.group(|ui| {
                ui.label(RichText::new("Warning").strong().color(WARN_COLOR));
                ui.add(
                    egui::Label::new(RichText::new(diagnostic_warning_text(warning)))
                        .selectable(true)
                        .wrap(),
                );
            });
        }
    }
}

fn diagnostic_error_text(error: &DiagnosticError) -> String {
    match error {
        DiagnosticError::Image { error } => format!("Image: {error}"),
        DiagnosticError::Provider { error } => format!("Provider: {error}"),
        DiagnosticError::Store { message } => format!("Store: {message}"),
        DiagnosticError::Config { message } => format!("Config: {message}"),
        DiagnosticError::Runtime { message } => format!("Runtime: {message}"),
    }
}

fn diagnostic_warning_text(warning: &DiagnosticWarning) -> String {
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
            "Output limit {output_limit_tokens} is at least the context window {context_window} minus the {safety_margin_tokens}-token safety margin; no effective input budget remains."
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
        DiagnosticWarning::ProviderItemsDropped { count, reason } => {
            format!("{count} provider items were dropped: {reason}.")
        }
        DiagnosticWarning::CrashRecoveredBlock { block_id } => {
            format!("Block {block_id} was recovered by append-only crash recovery.")
        }
        DiagnosticWarning::CredentialFallback { name, message } => {
            format!("Credential `{name}` was loaded from the 0600 fallback file: {message}")
        }
        DiagnosticWarning::CredentialCleanupFailed { name, message } => {
            format!("Credential `{name}` cleanup failed: {message}")
        }
        DiagnosticWarning::RuntimeNotice { message } => message.clone(),
    }
}

fn render_provider_drop_summary(
    ui: &mut Ui,
    total: usize,
    records: usize,
    reasons: &BTreeMap<String, usize>,
) {
    ui.group(|ui| {
        ui.label(RichText::new("Warning").strong().color(WARN_COLOR));
        let detail = if records <= 1 && reasons.len() <= 1 {
            let reason = reasons.keys().next().map_or("unknown", String::as_str);
            format!("{total} provider items were dropped: {reason}.")
        } else {
            let reason_text = reasons
                .iter()
                .map(|(reason, count)| format!("{reason}: {count}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{total} provider items were dropped across {records} records ({reason_text}).")
        };
        ui.add(
            egui::Label::new(RichText::new(detail))
                .selectable(true)
                .wrap(),
        );
    });
}

fn render_load_error(ui: &mut Ui, error: &SessionLoadError, actions: &mut Vec<TimelineAction>) {
    ui.group(|ui| {
        ui.label(
            RichText::new("Session could not be loaded")
                .strong()
                .color(ERROR_COLOR),
        );
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "Log: {}",
                    sanitize_untrusted_text(&error.filename, MAX_NAME_CHARS)
                ))
                .small()
                .monospace(),
            )
            .selectable(true)
            .wrap(),
        );
        ui.add(
            egui::Label::new(RichText::new(&error.diagnostic))
                .selectable(true)
                .wrap(),
        );
        if error.repairable {
            ui.label(
                RichText::new(
                    "The log was not modified. Repair preserves the unreadable trailing bytes in events.jsonl.truncated and truncates only those trailing bytes.",
                )
                .small()
                .weak(),
            );
            if ui.button("Repair truncated log").clicked() {
                actions.push(TimelineAction::RepairTruncatedLog);
            }
        } else {
            ui.label(
                RichText::new("The log was not modified. Open the logs folder for diagnostics.")
                    .small()
                    .weak(),
            );
        }
        if ui.button("Open logs").clicked() {
            actions.push(TimelineAction::OpenLogs);
        }
    });
}

fn render_no_session(ui: &mut Ui, app: &AppViewModel) {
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

struct RawEventFlags {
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
    let flags = RawEventFlags::from_projection(projection);
    ui.label(RichText::new(format!("Raw events (read-only) · {} events", events.len())).strong());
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
                let title = if marks.is_empty() {
                    format!("seq {} · {}", envelope.seq.0, envelope.event.event_type())
                } else {
                    format!(
                        "seq {} · {} · {marks}",
                        envelope.seq.0,
                        envelope.event.event_type()
                    )
                };
                egui::CollapsingHeader::new(title)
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

fn pretty_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value)
        .unwrap_or_else(|error| format!("<value could not be rendered: {error}>"))
}

fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1_000 {
        format!("{millis} ms")
    } else {
        format!("{:.1} s", millis as f64 / 1_000.0)
    }
}

fn format_retry_delay(delay: Duration) -> String {
    let millis = delay.as_millis();
    if millis < 1_000 {
        format!("{millis}ms")
    } else if millis % 1_000 == 0 {
        format!("{}s", millis / 1_000)
    } else {
        format!("{:.1}s", millis as f64 / 1_000.0)
    }
}

fn scroll_code(ui: &mut Ui, id_salt: &str, text: &str, max_height: f32) {
    ScrollArea::vertical()
        .id_salt(id_salt)
        .max_height(max_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).monospace())
                    .selectable(true)
                    .wrap(),
            );
        });
}

fn copy_button(ui: &mut Ui, text: &str) {
    if ui
        .small_button("Copy")
        .on_hover_text("Copy to clipboard")
        .clicked()
    {
        ui.ctx().copy_text(text.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::num::NonZeroU32;
    use std::path::PathBuf;

    use egui::{Rect, pos2, vec2};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use harutal_core::compaction::{CompactableAggregate, ImageAggregate, SummaryAggregate};
    use harutal_core::content::{
        AssistantPart, ImageMediaType, ImageRef, ProgramValue, UserContentPart,
    };
    use harutal_core::error::{DiagnosticError, DiagnosticWarning, ImageError, ToolError};
    use harutal_core::events::{
        ApprovalActor, CompactionStatus, EventEnvelope, OutputStream, ProgramOutcome, PruneAction,
        ReminderTier, ResetReason, SessionEvent, ToolCallPayload, ToolOutcome, ToolResultPayload,
        TurnEndReason,
    };
    use harutal_core::ids::{
        BlockId, BlockRange, CallId, CompactionId, ModelId, RequestId, Seq, SessionId,
        Sha256Digest, StepId, ToolName, TurnId,
    };
    use harutal_core::llm::{ProviderErrorKind, ProviderErrorSummary};
    use harutal_core::policy::{ApprovalDecision, PermissionMode};
    use harutal_core::tools::{
        FsEditArgs, FsEditOutput, HostToolCall, HostToolOutput, RunCodeArgs, ShellExecArgs,
        ShellExecOutput,
    };
    use harutal_store::blobs::BlobStore;
    use harutal_store::fs::SessionDir;
    use harutal_store::projection::UiCompactionCard;

    use super::*;
    use crate::view_model::{AppViewModel, SessionLoadError, SessionUiStatus, TopBarView};

    fn session_id() -> SessionId {
        SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0))
    }

    fn turn_id() -> TurnId {
        TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 0))
    }

    fn step_id() -> StepId {
        StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 3, 0))
    }

    fn request_id() -> RequestId {
        RequestId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 4, 0))
    }

    fn compaction_id(seconds: u64) -> CompactionId {
        CompactionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, seconds, 0))
    }

    fn workspace() -> PathBuf {
        PathBuf::from("/workspace/demo")
    }

    fn ts() -> jiff::Timestamp {
        jiff::Timestamp::from_second(1_800_000_000).unwrap()
    }

    fn env(seq: u64, event: SessionEvent) -> EventEnvelope {
        EventEnvelope::new(Seq(seq), ts(), event)
    }

    fn call_id(value: &str) -> CallId {
        CallId::try_new(value.to_owned()).unwrap()
    }

    fn tool_name(value: &str) -> ToolName {
        ToolName::try_new(value.to_owned()).unwrap()
    }

    fn app_with(session: SessionViewModel) -> AppViewModel {
        let mut app = AppViewModel::new();
        app.workspace = Some(workspace());
        app.top_bar = TopBarView {
            workspace: Some(workspace()),
            provider: Some("openai".to_owned()),
            model: Some("gpt-5.2".to_owned()),
            reasoning: Some("high".to_owned()),
            permission_mode: PermissionMode::WorkspaceWrite,
            stateful_responses: false,
            provider_model_configured: true,
            last_input_tokens: Some(400_000),
            effective_input_tokens: 869_952,
            context_window: 1_000_000,
            output_limit_tokens: 128_000,
            context_percent: Some(45.98),
            status: SessionUiStatus::Idle,
            active_reminder_tier: None,
        };
        app.upsert_session(session);
        app
    }

    fn collect_shape_text(shapes: &[egui::epaint::ClippedShape]) -> String {
        let mut out = String::new();
        for clipped in shapes {
            collect_one_shape(&clipped.shape, &mut out);
        }
        out
    }

    fn collect_one_shape(shape: &egui::epaint::Shape, out: &mut String) {
        match shape {
            egui::epaint::Shape::Text(text) => {
                out.push_str(text.galley.text());
                out.push('\n');
            }
            egui::epaint::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_one_shape(shape, out);
                }
            }
            _ => {}
        }
    }

    fn render_text_with_size(
        app: &AppViewModel,
        session_dir: Option<&Path>,
        raw: &[EventEnvelope],
        size: egui::Vec2,
    ) -> String {
        let ctx = egui::Context::default();
        crate::app::install_system_fonts(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_timeline(ui, app, session_dir, raw);
            });
        });
        let text = collect_shape_text(&output.shapes);
        output.drop_without_applying_deltas();
        text
    }

    fn render_text(
        app: &AppViewModel,
        session_dir: Option<&Path>,
        raw: &[EventEnvelope],
    ) -> String {
        render_text_with_size(app, session_dir, raw, vec2(1100.0, 2400.0))
    }

    fn render_scrolled_text_with_size(
        app: &AppViewModel,
        session_dir: Option<&Path>,
        raw: &[EventEnvelope],
        size: egui::Vec2,
        wheel_frames: usize,
    ) -> String {
        let ctx = egui::Context::default();
        crate::app::install_system_fonts(&ctx);
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
            ..Default::default()
        };
        let mut text = String::new();
        for frame in 0..=wheel_frames {
            if frame > 0 {
                input.events = vec![
                    egui::Event::PointerMoved(pos2(size.x * 0.5, size.y * 0.5)),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: vec2(0.0, -400.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: egui::Modifiers::NONE,
                    },
                ];
            }
            let output = ctx.run_ui(input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_timeline(ui, app, session_dir, raw);
                });
            });
            text = collect_shape_text(&output.shapes);
            output.drop_without_applying_deltas();
        }
        text
    }

    fn user_message(seq: u64, content: Vec<UserContentPart>) -> EventEnvelope {
        env(
            seq,
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content,
            },
        )
    }

    fn sample_png() -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        bytes
    }

    #[test]
    fn empty_session_shows_hint_without_placeholder_assistant() {
        let session = SessionViewModel::from_events(session_id(), workspace(), &[]);
        assert!(session.is_empty());
        let app = app_with(session);
        let text = render_text(&app, None, &[]);
        assert!(text.contains("No messages yet"), "{text}");
        assert!(!text.contains("Assistant"), "{text}");
    }

    #[test]
    fn damaged_session_shows_filename_diagnostic_and_open_logs_action() {
        let session = SessionViewModel::from_events(session_id(), workspace(), &[]);
        let mut app = app_with(session);
        app.session_load_error = Some(SessionLoadError {
            session_id: Some(session_id()),
            filename: "events.jsonl".to_owned(),
            diagnostic: "line 3: malformed event envelope".to_owned(),
            repairable: false,
        });
        let text = render_text(&app, None, &[]);
        assert!(text.contains("Session could not be loaded"), "{text}");
        assert!(text.contains("events.jsonl"), "{text}");
        assert!(text.contains("malformed event envelope"), "{text}");
        assert!(text.contains("The log was not modified"), "{text}");

        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, actions: &mut Vec<TimelineAction>| {
                    actions.extend(show_timeline(ui, &app, None, &[]));
                },
                Vec::new(),
            );
        harness.run();
        harness.get_by_label("Open logs").click();
        harness.run();
        assert_eq!(harness.state(), &vec![TimelineAction::OpenLogs]);
    }

    #[test]
    fn repairable_load_error_shows_repair_action_and_tail_explanation() {
        let session = SessionViewModel::from_events(session_id(), workspace(), &[]);
        let mut app = app_with(session);
        app.session_load_error = Some(SessionLoadError {
            session_id: Some(session_id()),
            filename: "events.jsonl".to_owned(),
            diagnostic: "malformed trailing line 3".to_owned(),
            repairable: true,
        });
        let text = render_text(&app, None, &[]);
        assert!(text.contains("events.jsonl.truncated"), "{text}");
        assert!(text.contains("only those trailing bytes"), "{text}");

        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, actions: &mut Vec<TimelineAction>| {
                    actions.extend(show_timeline(ui, &app, None, &[]));
                },
                Vec::new(),
            );
        harness.run();
        assert!(harness.query_by_label("Open logs").is_some());
        harness.get_by_label("Repair truncated log").click();
        harness.run();
        assert_eq!(harness.state(), &vec![TimelineAction::RepairTruncatedLog]);
    }

    #[test]
    fn user_message_renders_markdown_and_bounded_thumbnail_with_safe_caption() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::new(SessionDir::new(dir.path()));
        let stored = blobs.put_atomic(&sample_png()).unwrap();
        let present = stored.image_ref(Some("evil\u{202E}shot.png".to_owned()));
        let missing = ImageRef {
            sha256: Sha256Digest::from_bytes(b"missing-image"),
            media_type: ImageMediaType::Png,
            bytes: std::num::NonZeroU64::new(10).unwrap(),
            width: std::num::NonZeroU32::new(4).unwrap(),
            height: std::num::NonZeroU32::new(3).unwrap(),
            name: Some("gone.png".to_owned()),
        };
        let events = [user_message(
            0,
            vec![
                UserContentPart::Text {
                    text: "# Hello **world**".to_owned(),
                },
                UserContentPart::Image(present),
                UserContentPart::Image(missing),
            ],
        )];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, Some(dir.path()), &events);
        assert!(text.contains("Hello"), "{text}");
        assert!(text.contains("world"), "{text}");
        assert!(text.contains("evil shot.png"), "{text}");
        assert!(!text.contains('\u{202E}'), "{text}");
        assert!(text.contains("2×2"), "{text}");
        assert!(text.contains("(png)"), "{text}");
        assert!(text.contains("Image unavailable"), "{text}");
        assert!(
            text.contains("image blob is missing from this session"),
            "{text}"
        );
        assert!(text.contains("gone.png"), "{text}");
    }

    #[test]
    fn corrupt_and_symlink_blobs_show_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        let blobs_dir = SessionDir::new(dir.path()).blobs_dir();
        std::fs::create_dir_all(&blobs_dir).unwrap();
        let corrupt_bytes = b"not an image";
        let corrupt_digest = Sha256Digest::from_bytes(corrupt_bytes);
        std::fs::write(
            SessionDir::new(dir.path()).blob_path(&corrupt_digest),
            corrupt_bytes,
        )
        .unwrap();
        let corrupt = ImageRef {
            sha256: corrupt_digest,
            media_type: ImageMediaType::Png,
            bytes: std::num::NonZeroU64::new(12).unwrap(),
            width: std::num::NonZeroU32::new(1).unwrap(),
            height: std::num::NonZeroU32::new(1).unwrap(),
            name: None,
        };
        let symlink_digest = Sha256Digest::from_bytes(b"symlink-target");
        let target = dir.path().join("outside.png");
        std::fs::write(&target, sample_png()).unwrap();
        std::os::unix::fs::symlink(
            &target,
            SessionDir::new(dir.path()).blob_path(&symlink_digest),
        )
        .unwrap();
        let symlink = ImageRef {
            sha256: symlink_digest,
            media_type: ImageMediaType::Png,
            bytes: std::num::NonZeroU64::new(70).unwrap(),
            width: std::num::NonZeroU32::new(2).unwrap(),
            height: std::num::NonZeroU32::new(2).unwrap(),
            name: Some("link.png".to_owned()),
        };
        let events = [user_message(
            0,
            vec![
                UserContentPart::Image(corrupt),
                UserContentPart::Image(symlink),
            ],
        )];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, Some(dir.path()), &events);
        assert!(text.contains("not a valid PNG/JPEG/WebP image"), "{text}");
        assert!(text.contains("image blob is not a regular file"), "{text}");
        assert!(text.contains("untitled image"), "{text}");
    }

    #[test]
    fn assistant_message_renders_markdown_code_and_collapsed_reasoning() {
        let events = [env(
            0,
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![
                    AssistantPart::Reasoning {
                        text: "private chain of thought".to_owned(),
                    },
                    AssistantPart::Text {
                        text: "Final **answer**\n\n```rust\nfn main() {}\n```".to_owned(),
                    },
                ],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        )];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, None, &events);
        assert!(text.contains("Assistant"), "{text}");
        assert!(text.contains("Final"), "{text}");
        assert!(text.contains("answer"), "{text}");
        assert!(text.contains("fn main()"), "{text}");
        assert!(text.contains("Reasoning"), "{text}");
        assert!(!text.contains("private chain of thought"), "{text}");
    }

    #[test]
    fn streaming_assistant_mutates_only_the_active_row() {
        let events = [user_message(
            0,
            vec![UserContentPart::Text {
                text: "committed message".to_owned(),
            }],
        )];
        let mut session = SessionViewModel::from_events(session_id(), workspace(), &events);
        session.streaming_text = "partial one".to_owned();
        session.streaming_reasoning = "live thought".to_owned();
        let mut app = app_with(session);
        let first = render_text(&app, None, &events);
        assert!(first.contains("committed message"), "{first}");
        assert!(first.contains("partial one"), "{first}");
        assert!(first.contains("streaming…"), "{first}");
        assert!(first.contains("Reasoning"), "{first}");
        assert!(!first.contains("live thought"), "{first}");
        app.active_session_mut().unwrap().streaming_text = "partial two".to_owned();
        let second = render_text(&app, None, &events);
        assert!(second.contains("committed message"), "{second}");
        assert!(second.contains("partial two"), "{second}");
        assert!(!second.contains("partial one"), "{second}");
    }

    #[test]
    fn program_card_renders_source_outputs_duration_result_footer_and_nested_tools() {
        let outer = call_id("outer-1");
        let edit_call = HostToolCall::FsEdit(FsEditArgs {
            path: "src/lib.rs".to_owned(),
            old_string: Some("old".to_owned()),
            new_string: Some("new".to_owned()),
            replace_all: None,
            edits: None,
            expected_sha256: None,
        });
        let shell_call = HostToolCall::ShellExec(ShellExecArgs {
            command: "echo hi".to_owned(),
            cwd: None,
            timeout_ms: Some(5_000),
        });
        let mut tools = BTreeMap::new();
        tools.insert(tool_name("fs.edit"), 1);
        tools.insert(tool_name("shell.exec"), 1);
        let events = [
            env(
                0,
                SessionEvent::ToolCall {
                    call_id: outer.clone(),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::RunCode(RunCodeArgs {
                        code: "print('hi')".to_owned(),
                        timeout: Some(Duration::from_secs(30)),
                    }),
                },
            ),
            env(
                1,
                SessionEvent::ProgramStart {
                    call_id: outer.clone(),
                    code: "print('hi')".to_owned(),
                    timeout: Duration::from_secs(30),
                },
            ),
            env(
                2,
                SessionEvent::ProgramOutput {
                    call_id: outer.clone(),
                    stream: OutputStream::Stdout,
                    text: "hi\n".to_owned(),
                },
            ),
            env(
                3,
                SessionEvent::ProgramEnd {
                    call_id: outer.clone(),
                    outcome: ProgramOutcome::Ok {
                        value: Some(ProgramValue::Int(7)),
                    },
                    duration: Duration::from_millis(1_500),
                },
            ),
            env(
                4,
                SessionEvent::ToolCall {
                    call_id: call_id("nested-1"),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::HostTool {
                        parent_call_id: outer.clone(),
                        call: edit_call,
                    },
                },
            ),
            env(
                5,
                SessionEvent::ToolResult {
                    call_id: call_id("nested-1"),
                    outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                        FsEditOutput {
                            replacements: 1,
                            diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n"
                                .to_owned(),
                            first_changed_line: Some(1),
                            sha256: Sha256Digest::from_bytes(b"edited"),
                        },
                    ))),
                    duration: Duration::from_millis(20),
                },
            ),
            env(
                6,
                SessionEvent::ToolCall {
                    call_id: call_id("nested-2"),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::HostTool {
                        parent_call_id: outer.clone(),
                        call: shell_call,
                    },
                },
            ),
            env(
                7,
                SessionEvent::ToolResult {
                    call_id: call_id("nested-2"),
                    outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(
                        HostToolOutput::ShellExec(ShellExecOutput {
                            exit_code: Some(0),
                            stdout: "hi\n".to_owned(),
                            stderr: String::new(),
                            timed_out: false,
                        }),
                    )),
                    duration: Duration::from_millis(30),
                },
            ),
            env(
                8,
                SessionEvent::ToolResult {
                    call_id: outer,
                    outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                        text: "[truncated: 4 lines / 400 bytes omitted]\n[block b0]".to_owned(),
                    }),
                    duration: Duration::from_millis(2_000),
                },
            ),
            env(
                9,
                SessionEvent::BlockCompleted {
                    block_id: BlockId::new(0),
                    first_seq: Seq(0),
                    last_seq: Seq(9),
                    chars: 1_000,
                    tool_results: 1,
                    tools,
                    preview: "run_code".to_owned(),
                },
            ),
        ];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, None, &events);
        assert!(text.contains("run_code"), "{text}");
        assert!(text.contains("ok"), "{text}");
        assert!(text.contains("1.5 s"), "{text}");
        assert!(text.contains("block b0"), "{text}");
        assert!(
            text.contains("2 tool calls (fs.edit ×1, shell.exec ×1)"),
            "{text}"
        );
        assert!(text.contains("[block b0]"), "{text}");
        assert!(text.contains("print('hi')"), "{text}");
        assert!(text.contains("[stdout]"), "{text}");
        assert!(text.contains("Result"), "{text}");
        assert!(text.contains('7'), "{text}");
        assert!(text.contains("nested · fs.edit"), "{text}");
        assert!(text.contains("nested · shell.exec"), "{text}");
        assert!(text.contains("Arguments"), "{text}");
        assert!(text.contains("-old"), "{text}");
        assert!(text.contains("+new"), "{text}");
        assert!(text.contains("Command: echo hi"), "{text}");
        assert!(text.contains("Cwd: (workspace default)"), "{text}");
        assert!(text.contains("exit code 0"), "{text}");
        assert!(text.contains("timeout: no"), "{text}");
    }

    #[test]
    fn compaction_markers_and_raw_event_view_show_ranges_summaries_and_failures() {
        let committed = compaction_id(10);
        let failed = compaction_id(11);
        let unclosed = compaction_id(12);
        let events = [
            env(
                0,
                SessionEvent::CompactionStart {
                    compaction_id: committed,
                    trigger: CompactionTrigger::ManualComplete,
                },
            ),
            env(
                1,
                SessionEvent::CompactionPrune {
                    compaction_id: committed,
                    target_seq: Seq(0),
                    action: PruneAction::ToolResultsDropped {
                        block_id: BlockId::new(0),
                        replacement_text: "[tool results dropped for b0]".to_owned(),
                    },
                },
            ),
            env(
                2,
                SessionEvent::CompactionSummary {
                    compaction_id: committed,
                    block_range: BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap(),
                    anchor_seq: Seq(2),
                    shadowed_seqs: vec![Seq(0), Seq(1)],
                    text: "summary text body".to_owned(),
                    chars: 17,
                    chars_freed: Some(420),
                    model: Some(ModelId::try_new("gpt-5.2".to_owned()).unwrap()),
                },
            ),
            env(
                3,
                SessionEvent::CompactionEnd {
                    compaction_id: committed,
                    status: CompactionStatus::Ok,
                },
            ),
            env(
                4,
                SessionEvent::CompactionStart {
                    compaction_id: failed,
                    trigger: CompactionTrigger::Threshold,
                },
            ),
            env(
                5,
                SessionEvent::CompactionEnd {
                    compaction_id: failed,
                    status: CompactionStatus::Failed {
                        error: "summary too large".to_owned(),
                    },
                },
            ),
            env(
                6,
                SessionEvent::CompactionStart {
                    compaction_id: unclosed,
                    trigger: CompactionTrigger::Overflow,
                },
            ),
        ];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let collapsed = render_text(&app, None, &events);
        assert!(
            collapsed.contains("Compaction · manual complete · committed · seq 0–3"),
            "{collapsed}"
        );
        assert!(
            collapsed.contains("Compaction · threshold · failed · seq 4–5"),
            "{collapsed}"
        );
        assert!(
            collapsed.contains("Compaction · overflow · unclosed (interrupted) · seq 6–?"),
            "{collapsed}"
        );

        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        harness.run();
        harness
            .get_by_label_contains("Compaction · manual complete · committed")
            .click();
        harness.run();
        let expanded = collect_shape_text(&harness.output().shapes);
        assert!(expanded.contains("[summary b0–b1]"), "{expanded}");
        assert!(expanded.contains("blocks b0–b1"), "{expanded}");
        assert!(expanded.contains("17 chars"), "{expanded}");
        assert!(expanded.contains("freed 420 chars"), "{expanded}");
        assert!(expanded.contains("model: gpt-5.2"), "{expanded}");
        assert!(expanded.contains("summary text body"), "{expanded}");
        assert!(
            expanded.contains("[tool results dropped for b0]"),
            "{expanded}"
        );
        harness
            .get_by_label_contains("Compaction · threshold · failed")
            .click();
        harness.run();
        let expanded_failed = collect_shape_text(&harness.output().shapes);
        assert!(
            expanded_failed.contains("Failure: summary too large"),
            "{expanded_failed}"
        );

        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let raw = session.raw_events();
        let ctx = egui::Context::default();
        crate::app::install_system_fonts(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1100.0, 900.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                show_raw_events(ui, raw, &session.projection);
            });
        });
        let raw_text = collect_shape_text(&output.shapes);
        output.drop_without_applying_deltas();
        assert!(
            raw_text.contains("Raw events (read-only) · 7 events"),
            "{raw_text}"
        );
        assert!(raw_text.contains("shadowed"), "{raw_text}");
        assert!(raw_text.contains("failed compaction"), "{raw_text}");
        assert!(raw_text.contains("unclosed compaction"), "{raw_text}");
    }

    #[test]
    fn retry_failure_diagnostics_reminder_and_interrupted_render_sanitized_entries() {
        let summary = ProviderErrorSummary {
            kind: ProviderErrorKind::RateLimit { retry_after: None },
            message: "slow down".to_owned(),
            status_code: Some(429),
            provider_request_id: Some("req-1".to_owned()),
        };
        let approval_id = harutal_core::ids::ApprovalId::new_v7(uuid::Timestamp::from_unix(
            uuid::NoContext,
            5,
            0,
        ));
        let events = [
            env(
                0,
                SessionEvent::RequestRetry {
                    request_id: request_id(),
                    attempt: NonZeroU32::new(2).unwrap(),
                    max_attempts: NonZeroU32::new(3).unwrap(),
                    delay: Duration::from_secs(4),
                    error: summary.clone(),
                },
            ),
            env(
                1,
                SessionEvent::RequestFailed {
                    request_id: request_id(),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    attempts: NonZeroU32::new(3).unwrap(),
                    error: summary,
                },
            ),
            env(
                2,
                SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    DiagnosticWarning::ContextWindowBelowBaseline {
                        context_window: 500_000,
                        baseline: 1_000_000,
                    },
                )),
            ),
            env(
                3,
                SessionEvent::Diagnostic(SessionDiagnostic::Error(DiagnosticError::Runtime {
                    message: "worker crashed".to_owned(),
                })),
            ),
            env(
                4,
                SessionEvent::CompactionReminder {
                    tier: ReminderTier::Soft,
                    message: "reminder".to_owned(),
                    input_tokens: 400_000,
                    effective_input_tokens: 869_952,
                    images: ImageAggregate::default(),
                    compactable: CompactableAggregate::default(),
                    summaries: SummaryAggregate::default(),
                },
            ),
            env(
                5,
                SessionEvent::RuntimeReset {
                    reason: ResetReason::AppRestart,
                },
            ),
            env(
                6,
                SessionEvent::ApprovalRequested {
                    approval_id,
                    call_id: call_id("nested-approval"),
                    call: HostToolCall::ShellExec(ShellExecArgs {
                        command: "rm -rf build".to_owned(),
                        cwd: None,
                        timeout_ms: None,
                    }),
                    grant_key: harutal_core::policy::SessionGrantKey::shell_exec(
                        "rm -rf build",
                        "/workspace/demo",
                    ),
                    reason: Some("deletes build output".to_owned()),
                },
            ),
            env(
                7,
                SessionEvent::ApprovalDecided {
                    approval_id,
                    decision: ApprovalDecision::Once,
                    decided_by: ApprovalActor::User,
                },
            ),
            env(
                8,
                SessionEvent::TurnEnd {
                    turn_id: turn_id(),
                    reason: TurnEndReason::Interrupted,
                },
            ),
        ];
        let mut session = SessionViewModel::from_events(session_id(), workspace(), &events);
        session.interrupted = true;
        let app = app_with(session);
        let text = render_text(&app, None, &events);
        assert!(text.contains("Retrying request (2/3) · 4s"), "{text}");
        assert!(text.contains("rate_limit: slow down"), "{text}");
        assert!(text.contains("Request failed after 3 attempt(s)"), "{text}");
        assert!(text.contains("Send your message again to retry"), "{text}");
        assert!(text.contains("There is no Resume button in v1"), "{text}");
        assert!(
            text.contains("Context window 500000 is below the 1000000-token baseline"),
            "{text}"
        );
        assert!(text.contains("Runtime: worker crashed"), "{text}");
        assert!(text.contains("Compaction reminder audit · soft"), "{text}");
        assert!(text.contains("Runtime reset"), "{text}");
        assert!(text.contains("Approval"), "{text}");
        assert!(text.contains("shell.exec"), "{text}");
        assert!(text.contains("allowed once (user)"), "{text}");
        assert!(text.contains("Stream interrupted"), "{text}");
    }

    #[test]
    fn instructions_notice_names_loaded_files() {
        let events = [env(
            0,
            SessionEvent::InstructionsSnapshot {
                sha256: Sha256Digest::from_bytes(b"instructions"),
                files: vec![
                    PathBuf::from("/workspace/demo/AGENTS.md"),
                    PathBuf::from("/workspace/demo/AGENTS.local.md"),
                ],
                text: "# Rules".to_owned(),
            },
        )];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, None, &events);
        assert!(text.contains("Project instructions"), "{text}");
        assert!(
            text.contains("Loaded: /workspace/demo/AGENTS.md, /workspace/demo/AGENTS.local.md"),
            "{text}"
        );
        assert!(text.contains("Show instructions"), "{text}");
    }

    #[test]
    fn virtualization_renders_only_visible_rows() {
        let events: Vec<EventEnvelope> = (0..60)
            .map(|index| {
                user_message(
                    index,
                    vec![UserContentPart::Text {
                        text: format!("message {index}"),
                    }],
                )
            })
            .collect();
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text_with_size(&app, None, &events, vec2(900.0, 400.0));
        assert!(text.contains("message 0"), "{text}");
        assert!(text.contains("message 1"), "{text}");
        assert!(!text.contains("message 59"), "{text}");
    }

    #[test]
    fn scrolled_timeline_renders_multiple_visible_rows() {
        let events: Vec<EventEnvelope> = (0..60)
            .map(|index| {
                user_message(
                    index,
                    vec![UserContentPart::Text {
                        text: format!("message {index}"),
                    }],
                )
            })
            .collect();
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_scrolled_text_with_size(&app, None, &events, vec2(900.0, 400.0), 8);
        let rendered: Vec<usize> = text
            .lines()
            .filter_map(|line| line.strip_prefix("message "))
            .filter_map(|index| index.parse::<usize>().ok())
            .collect();
        assert!(
            !rendered.contains(&0),
            "timeline should have scrolled away from the first message: {rendered:?}"
        );
        assert!(
            rendered.len() >= 2,
            "scrolled timeline should render multiple visible rows, not only the first: {rendered:?}"
        );
    }

    #[test]
    fn retry_delay_and_duration_formatting_is_deterministic() {
        assert_eq!(format_retry_delay(Duration::from_secs(4)), "4s");
        assert_eq!(format_retry_delay(Duration::from_millis(2_500)), "2.5s");
        assert_eq!(format_retry_delay(Duration::from_millis(250)), "250ms");
        assert_eq!(format_duration(Duration::from_millis(350)), "350 ms");
        assert_eq!(format_duration(Duration::from_millis(1_500)), "1.5 s");
        assert_eq!(format_bytes(512), "512 bytes");
        assert_eq!(format_bytes(2_048), "2.0 KiB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MiB");
    }

    #[test]
    fn consecutive_provider_drop_warnings_render_one_summary() {
        let warning = |count, reason: &str| {
            SessionEvent::Diagnostic(harutal_core::error::SessionDiagnostic::Warning(
                DiagnosticWarning::ProviderItemsDropped {
                    count,
                    reason: reason.to_owned(),
                },
            ))
        };
        let events = vec![
            env(0, warning(2, "shadowed")),
            env(1, warning(1, "origin_mismatch")),
            env(2, warning(1, "origin_mismatch")),
        ];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text_with_size(&app, None, &events, vec2(900.0, 400.0));
        assert_eq!(text.matches("Warning").count(), 1, "{text}");
        assert!(
            text.contains(
                "4 provider items were dropped across 3 records (origin_mismatch: 2, shadowed: 2)."
            ),
            "{text}"
        );
    }

    #[test]
    fn compaction_card_helper_renders_failed_status() {
        let card = UiCompactionCard {
            compaction_id: compaction_id(20),
            trigger: CompactionTrigger::Overflow,
            status: UiCompactionStatus::Failed {
                error: "boom".to_owned(),
            },
            start_seq: Seq(0),
            end_seq: Some(Seq(1)),
            prunes: Vec::new(),
            summaries: Vec::new(),
        };
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui(|ui| render_compaction_card(ui, &card));
        harness.run();
        let text = collect_shape_text(&harness.output().shapes);
        assert!(
            text.contains("Compaction · overflow · failed · seq 0–1"),
            "{text}"
        );
    }

    #[test]
    fn raw_events_toggle_reveals_verbatim_event_rows() {
        let events = [user_message(
            0,
            vec![UserContentPart::Text {
                text: "hello".to_owned(),
            }],
        )];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        harness.run();
        let before = collect_shape_text(&harness.output().shapes);
        assert!(!before.contains("seq 0 · user/message"), "{before}");
        harness
            .get_by_label_contains("Raw events (read-only)")
            .click();
        harness.run();
        let after = collect_shape_text(&harness.output().shapes);
        assert!(after.contains("seq 0 · user/message"), "{after}");
    }

    #[test]
    fn tool_error_and_image_errors_render_typed_codes() {
        let dir = tempfile::tempdir().unwrap();
        let missing = ImageError::MissingBlob {
            digest: Sha256Digest::from_bytes(b"absent"),
        };
        let events = [
            env(
                0,
                SessionEvent::ToolResult {
                    call_id: call_id("nested"),
                    outcome: ToolOutcome::Err(ToolError::PermissionDenied {
                        tool: tool_name("shell.exec"),
                        reason: "read-only mode".to_owned(),
                    }),
                    duration: Duration::from_millis(5),
                },
            ),
            env(
                1,
                SessionEvent::Diagnostic(SessionDiagnostic::Error(DiagnosticError::Image {
                    error: missing,
                })),
            ),
        ];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, Some(dir.path()), &events);
        assert!(text.contains("Image:"), "{text}");
        assert!(text.contains("is missing"), "{text}");
    }
}
