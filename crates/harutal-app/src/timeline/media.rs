//! Bounded local image thumbnails and markdown rendering helpers.

use super::*;

#[derive(Clone)]
pub(super) enum ThumbState {
    Loaded(egui::TextureHandle),
    Unavailable(String),
}

pub(super) type ThumbCache = HashMap<(Sha256Digest, Option<std::path::PathBuf>), ThumbState>;

pub(super) const THUMBNAIL_CACHE_LIMIT: usize = 64;

pub(super) fn thumbnail_state(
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

/// Renders one compact single-line collapsible row (label + spaced preview).
pub(super) fn compact_row<R>(
    ui: &mut Ui,
    id_salt: impl egui::AsIdSalt,
    header: egui::text::LayoutJob,
    open: Option<bool>,
    add_body: impl FnOnce(&mut Ui) -> R,
) -> egui::CollapsingResponse<R> {
    let response = egui::CollapsingHeader::new(header)
        .default_open(false)
        .open(open)
        .id_salt(id_salt)
        .wrap_mode(egui::TextWrapMode::Truncate)
        .show(ui, add_body);
    if response.header_response.clicked() {
        mark_collapse_toggle(ui);
    }
    response
}

/// Builds a single styled `LayoutJob` (`label` followed by spaced detail atoms) so narrow
/// viewports truncate the trailing detail instead of collapsing the leading label (`Think`,
/// `run_code`) into `...`.
pub(super) fn row_atoms(label: &str, details: &[(&str, Color32)]) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let label_font = egui::FontId::proportional(11.5);
    let detail_font = egui::FontId::proportional(11.5);
    job.append(
        label,
        0.0,
        egui::TextFormat {
            font_id: label_font,
            color: Color32::PLACEHOLDER,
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
