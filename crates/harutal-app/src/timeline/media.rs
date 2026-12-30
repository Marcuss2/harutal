//! Bounded local image thumbnails and markdown rendering helpers.

use super::*;

#[derive(Clone)]
pub(crate) enum ThumbState {
    Loaded(egui::TextureHandle),
    Unavailable(String),
}

pub(super) type ThumbCache = HashMap<(Sha256Digest, Option<std::path::PathBuf>), ThumbState>;

pub(super) const THUMBNAIL_CACHE_LIMIT: usize = 64;

/// Loads, validates (symlink, size cap, SHA-256, image format), and caches an image texture for
/// the timeline or lightbox so rendering never performs uncached per-frame `fs::read`.
pub(crate) fn validated_image_texture(
    ctx: &egui::Context,
    session_dir: Option<&Path>,
    image: &ImageRef,
    inline_bytes: Option<&[u8]>,
) -> ThumbState {
    let cache_id = egui::Id::unique("harutal_thumbnail_cache");
    let key = (image.sha256, session_dir.map(Path::to_path_buf));
    if let Some(cached) = ctx.data(|data| {
        let cache = data.get_temp::<ThumbCache>(cache_id)?;
        cache.get(&key).cloned()
    }) {
        return cached;
    }
    let state = if let Some(bytes) = inline_bytes {
        let limits = BlobLimits {
            max_image_bytes: MAX_THUMBNAIL_BLOB_BYTES,
            max_pixels: blobs::DEFAULT_MAX_PIXELS,
        };
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_THUMBNAIL_BLOB_BYTES {
            ThumbState::Unavailable("image exceeds the preview byte limit".to_owned())
        } else if Sha256Digest::from_bytes(bytes) != image.sha256 {
            ThumbState::Unavailable("image content does not match its digest".to_owned())
        } else if let Err(error) = blobs::validate_image(bytes, &limits) {
            ThumbState::Unavailable(format!("image is not a valid PNG/JPEG/WebP image: {error}"))
        } else if let Some(color_image) = crate::composer::decode_preview(bytes) {
            let texture = ctx.load_texture(
                format!("harutal-thumb-{}", image.sha256),
                color_image,
                egui::TextureOptions::LINEAR,
            );
            ThumbState::Loaded(texture)
        } else {
            ThumbState::Unavailable(
                "image could not be decoded within the preview budget".to_owned(),
            )
        }
    } else {
        load_thumbnail(ctx, session_dir, image)
    };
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

pub(super) fn thumbnail_state(
    ctx: &egui::Context,
    session_dir: Option<&Path>,
    image: &ImageRef,
) -> ThumbState {
    validated_image_texture(ctx, session_dir, image, None)
}

pub(super) fn load_thumbnail(
    ctx: &egui::Context,
    session_dir: Option<&Path>,
    image: &ImageRef,
) -> ThumbState {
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

pub(super) fn render_image_attachment(
    ui: &mut Ui,
    image: &ImageRef,
    session_dir: Option<&Path>,
    actions: &mut Vec<TimelineAction>,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    match thumbnail_state(ui.ctx(), session_dir, image) {
        ThumbState::Loaded(texture) => {
            let size = thumbnail_display_size(image);
            let img_resp = ui
                .add(egui::Image::new((texture.id(), size)).sense(Sense::click()))
                .on_hover_text("Click to inspect full image");
            if img_resp.clicked() {
                actions.push(TimelineAction::OpenImageLightbox(image.clone()));
            }
            render_image_meta_row(ui, image, &theme);
        }
        ThumbState::Unavailable(reason) => {
            egui::Frame::new()
                .fill(theme.warn_soft)
                .stroke(Stroke::new(1.0, theme.warn_border))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("Image unavailable")
                            .strong()
                            .color(theme.warn),
                    );
                    ui.add(
                        egui::Label::new(RichText::new(reason).small())
                            .selectable(true)
                            .wrap(),
                    );
                    render_image_meta_row(ui, image, &theme);
                });
        }
    }
}

pub(super) fn render_image_meta_row(ui: &mut Ui, image: &ImageRef, theme: &HarutalTheme) {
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
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.add(egui::Label::new(RichText::new(&name).small().color(theme.fg_sec)).selectable(true));
        for chip in [
            format!("{}×{}", image.width.get(), image.height.get()),
            format_bytes(image.bytes.get()),
            image.media_type.as_str().to_owned(),
        ] {
            egui::Frame::new()
                .fill(theme.code_bg)
                .stroke(Stroke::new(1.0, theme.hairline))
                .corner_radius(CornerRadius::same(3))
                .inner_margin(Margin::symmetric(5, 1))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(chip)
                            .small()
                            .monospace()
                            .color(theme.fg_muted),
                    );
                });
        }
    });
}

pub(super) fn thumbnail_display_size(image: &ImageRef) -> egui::Vec2 {
    let width = image.width.get() as f32;
    let height = image.height.get() as f32;
    let scale = (THUMBNAIL_MAX_WIDTH / width)
        .min(THUMBNAIL_MAX_HEIGHT / height)
        .min(1.0);
    egui::vec2((width * scale).max(1.0), (height * scale).max(1.0))
}

pub(super) fn format_bytes(bytes: u64) -> String {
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

/// Tight group frame used for timeline blocks so each entry stays compact.
pub(super) fn card_frame(ui: &Ui) -> egui::Frame {
    egui::Frame::group(ui.style()).inner_margin(egui::Margin::symmetric(6, 3))
}

/// Collapses whitespace and bounds a preview string to `max_chars` Unicode characters.
pub(super) fn single_line_preview(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }
    let mut preview: String = collapsed.chars().take(max_chars).collect();
    if collapsed.chars().count() > max_chars {
        preview.push('…');
    }
    preview
}

/// Returns the first non-blank line of `text`, trimmed, or the empty string.
pub(super) fn first_non_blank_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// Returns the tail of the latest non-blank line for a live reasoning preview.
///
/// Internal whitespace runs on that line collapse to single spaces, and when the line is
/// longer than `max_chars` Unicode characters only the trailing `max_chars` are kept behind a
/// leading `…` so live progress stays readable as the line scrolls off the left edge.
pub(super) fn latest_line_tail_preview(text: &str, max_chars: usize) -> String {
    let Some(line) = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
    else {
        return String::new();
    };
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = collapsed.chars().count();
    if count <= max_chars {
        return collapsed;
    }
    let skip = count - max_chars;
    let mut preview = String::from("…");
    preview.extend(collapsed.chars().skip(skip));
    preview
}

/// egui temporary-memory key recording that a timeline collapsible header was clicked.
pub(super) fn collapse_toggle_id() -> egui::Id {
    egui::Id::unique("harutal_timeline_collapse_toggle")
}

/// Records that a timeline collapsible header was clicked on this frame.
pub(super) fn mark_collapse_toggle(ui: &Ui) {
    ui.ctx()
        .data_mut(|data| data.insert_temp(collapse_toggle_id(), true));
}

/// Reads and clears the collapsible-toggle flag for the current frame.
pub(super) fn take_collapse_toggle(ctx: &egui::Context) -> bool {
    ctx.data_mut(|data| {
        data.remove_temp::<bool>(collapse_toggle_id())
            .unwrap_or(false)
    })
}

/// Result of rendering the clickable content of a custom caretless block header.
pub(super) struct BlockHeaderAction {
    /// Whether the header content itself was clicked.
    pub(super) clicked: bool,
    /// Whether the click was handled by an inner control (for example `Inspector ↗`) and must
    /// not toggle the block.
    pub(super) suppress_toggle: bool,
}

/// Response returned by a caretless collapsible block.
pub(super) struct BlockResponse {
    /// Whether the block is open after this frame's click handling.
    pub(super) open: bool,
}

/// Renders a single-line caretless collapsible block backed by [`egui::collapsing_header::CollapsingState`].
///
/// The whole block (header plus expanded body) gets a subtle hover highlight and the block
/// reference appears right-aligned as plain muted monospace text on hover. Clicking the header
/// toggles collapse; clicking the right-aligned block label copies the block id without
/// toggling.
pub(super) fn caretless_block(
    ui: &mut Ui,
    state_id: egui::Id,
    block: Option<RowBlock>,
    default_open: bool,
    open_override: Option<bool>,
    header: egui::text::LayoutJob,
    add_body: impl FnOnce(&mut Ui),
) -> BlockResponse {
    caretless_block_impl(
        ui,
        state_id,
        block,
        default_open,
        open_override,
        true,
        |ui| {
            let response = ui
                .add(egui::Label::new(header).sense(Sense::click()).truncate())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            BlockHeaderAction {
                clicked: response.clicked(),
                suppress_toggle: false,
            }
        },
        add_body,
    )
}

/// Renders a caretless collapsible block with custom clickable header content.
pub(super) fn caretless_block_with_header<H>(
    ui: &mut Ui,
    state_id: egui::Id,
    block: Option<RowBlock>,
    default_open: bool,
    open_override: Option<bool>,
    add_header: H,
    add_body: impl FnOnce(&mut Ui),
) -> BlockResponse
where
    H: FnOnce(&mut Ui) -> BlockHeaderAction,
{
    caretless_block_impl(
        ui,
        state_id,
        block,
        default_open,
        open_override,
        true,
        add_header,
        add_body,
    )
}
#[expect(
    clippy::too_many_arguments,
    reason = "Caretless block helper needs state, block span, defaults, override, header, and body closures."
)]
fn caretless_block_impl<H>(
    ui: &mut Ui,
    state_id: egui::Id,
    block: Option<RowBlock>,
    default_open: bool,
    open_override: Option<bool>,
    render_body: bool,
    add_header: H,
    add_body: impl FnOnce(&mut Ui),
) -> BlockResponse
where
    H: FnOnce(&mut Ui) -> BlockHeaderAction,
{
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
        ui.ctx(),
        state_id,
        default_open,
    );
    if let Some(open) = open_override {
        state.set_open(open);
    }
    let hover_id = state_id.with("hover-rect");
    let pointer = ui.ctx().pointer_interact_pos();
    let hovered_prev = ui
        .ctx()
        .data(|data| data.get_temp::<Rect>(hover_id))
        .zip(pointer)
        .is_some_and(|(rect, pos)| rect.contains(pos));
    let full_width = ui.available_width();
    let label_width = block.map_or(0.0, |block| {
        ui.painter()
            .layout_no_wrap(block.label(), egui::FontId::monospace(11.0), theme.fg_muted)
            .size()
            .x
    });
    let reserve = if label_width > 0.0 {
        label_width + 12.0
    } else {
        0.0
    };
    let content_w = (full_width - reserve).max(40.0);
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let (header_rect, _) = ui.allocate_exact_size(egui::vec2(full_width, 22.0), Sense::hover());
    let header_interact_id = state_id.with("header-click");
    let header_interact = ui
        .interact(header_rect, header_interact_id, Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let header_scope = ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(header_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            ui.set_min_size(egui::vec2(full_width, 22.0));
            ui.spacing_mut().item_spacing.x = 0.0;
            let action = ui
                .allocate_ui_with_layout(
                    egui::vec2(content_w, 22.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_min_width(content_w);
                        ui.set_max_width(content_w);
                        add_header(ui)
                    },
                )
                .inner;
            let label_response = if reserve > 0.0 {
                ui.allocate_ui_with_layout(
                    egui::vec2(reserve, 22.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add_space((reserve - label_width).max(0.0));
                        if hovered_prev && let Some(block) = block {
                            Some(
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(block.label())
                                            .monospace()
                                            .size(11.0)
                                            .color(theme.fg_muted),
                                    )
                                    .sense(Sense::click()),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(block.copy_hint()),
                            )
                        } else {
                            None
                        }
                    },
                )
                .inner
            } else {
                None
            };
            (action, label_response)
        },
    );
    let (action, label_response) = header_scope.inner;
    let pointer_copy = hovered_prev
        && label_response.as_ref().is_some_and(|response| {
            header_interact.clicked()
                && header_interact
                    .interact_pointer_pos()
                    .is_some_and(|pos| response.rect.contains(pos))
        });
    let copy_clicked = pointer_copy
        || label_response
            .as_ref()
            .is_some_and(|response| response.clicked());
    if copy_clicked && let Some(block) = block {
        ui.ctx().copy_text(block.copy_text());
    }
    if !copy_clicked && !action.suppress_toggle && (action.clicked || header_interact.clicked()) {
        state.toggle(ui);
        mark_collapse_toggle(ui);
    }
    let open = state.is_open();
    let body_rect = if render_body && open {
        Some(ui.push_id(state_id.with("body"), add_body).response.rect)
    } else {
        None
    };
    state.store(ui.ctx());
    let bottom = body_rect.map_or_else(
        || header_rect.bottom(),
        |rect| rect.bottom().max(header_rect.bottom()),
    );
    let block_rect = Rect::from_min_max(
        egui::pos2(ui.max_rect().left(), header_rect.top()),
        egui::pos2(ui.max_rect().right(), bottom),
    );
    let hovered_now = ui
        .ctx()
        .pointer_interact_pos()
        .is_some_and(|pos| block_rect.contains(pos));
    if hovered_now {
        ui.painter().set(
            bg_idx,
            egui::Shape::rect_filled(block_rect, CornerRadius::same(4), theme.block_hover_surface),
        );
    }
    ui.ctx()
        .data_mut(|data| data.insert_temp(hover_id, block_rect));
    if hovered_now != hovered_prev {
        ui.ctx().request_repaint();
    }
    BlockResponse { open }
}

/// Renders a non-collapsible block (assistant prose) with whole-block hover highlight and a
/// right-aligned copyable block reference reserved in the right gutter.
pub(super) fn prose_block(ui: &mut Ui, block: Option<RowBlock>, add_content: impl FnOnce(&mut Ui)) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let hover_id = ui.make_persistent_id("prose-block-hover");
    let pointer = ui.ctx().pointer_interact_pos();
    let hovered_prev = ui
        .ctx()
        .data(|data| data.get_temp::<Rect>(hover_id))
        .zip(pointer)
        .is_some_and(|(rect, pos)| rect.contains(pos));
    let full_width = ui.available_width();
    let label_width = block.map_or(0.0, |block| {
        ui.painter()
            .layout_no_wrap(block.label(), egui::FontId::monospace(11.0), theme.fg_muted)
            .size()
            .x
    });
    let reserve = if label_width > 0.0 {
        label_width + 12.0
    } else {
        0.0
    };
    let content_w = (full_width - reserve).max(40.0);
    // Breathing room above the block so the whole-block hover band (and the resting response
    // surface) reads as its own message instead of butting into the row above it.
    ui.add_space(MESSAGE_BLOCK_TOP_MARGIN);
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let top = ui.cursor().top();
    let row_response = ui.allocate_ui_with_layout(
        egui::vec2(full_width, 0.0),
        egui::Layout::left_to_right(egui::Align::Min),
        |ui| {
            ui.set_width(full_width);
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.allocate_ui_with_layout(
                egui::vec2(content_w, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_width(content_w);
                    ui.set_max_width(content_w);
                    egui::Frame::new()
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| add_content(ui));
                },
            );
            if reserve > 0.0
                && let Some(block) = block
            {
                let label_response = ui
                    .allocate_ui_with_layout(
                        egui::vec2(reserve, 22.0),
                        egui::Layout::left_to_right(egui::Align::Min),
                        |ui| {
                            ui.add_space((reserve - label_width).max(0.0));
                            if hovered_prev {
                                Some(
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(block.label())
                                                .monospace()
                                                .size(11.0)
                                                .color(theme.fg_muted),
                                        )
                                        .sense(Sense::click()),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(block.copy_hint()),
                                )
                            } else {
                                None
                            }
                        },
                    )
                    .inner;
                if let Some(response) = label_response
                    && response.clicked()
                {
                    ui.ctx().copy_text(block.copy_text());
                }
            }
        },
    );
    let bottom = row_response.response.rect.bottom().max(top + 1.0);
    let block_rect = Rect::from_min_max(
        egui::pos2(ui.max_rect().left(), top),
        egui::pos2(ui.max_rect().right(), bottom),
    );
    let hovered_now = ui
        .ctx()
        .pointer_interact_pos()
        .is_some_and(|pos| block_rect.contains(pos));
    let fill = if hovered_now {
        theme.block_hover_surface
    } else {
        theme.response_surface
    };
    ui.painter().set(
        bg_idx,
        egui::Shape::rect_filled(block_rect, CornerRadius::same(4), fill),
    );
    ui.ctx()
        .data_mut(|data| data.insert_temp(hover_id, block_rect));
    if hovered_now != hovered_prev {
        ui.ctx().request_repaint();
    }
}

/// Renders one compact single-line collapsible row (label + spaced preview).
pub(super) fn compact_row(
    ui: &mut Ui,
    id_salt: impl egui::AsIdSalt,
    header: egui::text::LayoutJob,
    open: Option<bool>,
    add_body: impl FnOnce(&mut Ui),
) -> BlockResponse {
    let state_id = ui.make_persistent_id("compact-row").with(id_salt);
    caretless_block(ui, state_id, None, false, open, header, add_body)
}

/// Builds a single styled `LayoutJob` (`label` followed by spaced detail atoms) so narrow
/// viewports truncate the trailing detail instead of collapsing the leading label (`Think`,
/// `run_code`) into `...`.
pub(super) fn row_atoms(label: &str, details: &[(&str, Color32)]) -> egui::text::LayoutJob {
    row_atoms_with_label_color(label, Color32::PLACEHOLDER, details)
}

/// Builds a single styled `LayoutJob` with an explicit label color.
pub(super) fn row_atoms_with_label_color(
    label: &str,
    label_color: Color32,
    details: &[(&str, Color32)],
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let label_font = egui::FontId::proportional(11.5);
    let detail_font = egui::FontId::proportional(11.5);
    job.append(
        label,
        0.0,
        egui::TextFormat {
            font_id: label_font,
            color: label_color,
            ..Default::default()
        },
    );
    for (detail, color) in details {
        if detail.is_empty() {
            continue;
        }
        job.append(
            detail,
            8.0,
            egui::TextFormat {
                font_id: detail_font.clone(),
                color: *color,
                ..Default::default()
            },
        );
    }
    job
}
