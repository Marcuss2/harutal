//! Text and image message composition, validation, and immediate Stop control.
//!
//! The composer owns no policy, credentials, or session history: it validates user input
//! against `[limits]` and the active model's `image_input` capability, produces a typed
//! [`SendRequest`] for the session actor, and maps any active work to an immediate Stop.
//! Image validation delegates to `harutal-store::blobs` (the single validation owner) and
//! rejected inputs never become user messages.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{Cursor, Read as _};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use egui::{
    Color32, ColorImage, Context, CornerRadius, Event, ImeEvent, Key, Margin, Modifiers, RichText,
    Sense, Stroke, Ui,
};
use egui_phosphor::regular as icon;
use harutal_agent::protocol::SourceReattachment;
use harutal_agent::{SessionStatus, UserImageAttachment};
use harutal_config::schema::LimitsConfig;
use harutal_core::content::ImageMediaType;
use harutal_core::error::ImageError;
use harutal_core::ids::{ModelId, ProviderId, ReasoningLevel, SessionId, Sha256Digest};
use harutal_core::policy::PermissionMode;
use harutal_store::blobs::{BlobLimits, DEFAULT_MAX_PIXELS, ImageMetadata, validate_image};
use image::ImageEncoder as _;

use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, VectorIcon};
use crate::paradox_tooltip::{ParadoxTooltipState, TipId};

/// Maximum decoded allocation for an inline composer thumbnail preview.
const PREVIEW_MAX_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum edge length of a composer preview thumbnail in pixels.
pub const PREVIEW_MAX_EDGE: u32 = 256;
/// Maximum characters of an untrusted attachment name shown in the composer.
const MAX_DISPLAY_NAME_CHARS: usize = 64;
/// Pixel count at or below which a clipboard paste is PNG-encoded on the UI thread.
///
/// PNG encoding is the expensive step (hundreds of milliseconds for a screenshot without
/// optimizations), so only trivially small pastes run inline. Larger pastes are encoded on a
/// worker thread while the composer shows an `Encoding image…` chip and holds Send.
const SYNC_PASTE_MAX_PIXELS: u64 = 1_000_000;
/// Pixel count at or below which a staged attachment decodes its thumbnail on the UI thread.
///
/// Larger attachments decode their 256 px preview on a worker thread while the chip shows
/// `Decoding preview…`, so attaching a 4K screenshot never stalls a frame.
const INLINE_PREVIEW_MAX_PIXELS: u64 = 1_000_000;
/// Fraction of the viewport height the draft text area may grow to before it scrolls.
///
/// A pasted document must never size the composer card: the card lives in a bottom panel, so an
/// unbounded `TextEdit` grows the panel past the central pane and pushes the timeline out of the
/// window. The draft area therefore scrolls once it reaches this cap.
const DRAFT_MAX_HEIGHT_FRACTION: f32 = 0.30;
/// Smallest cap for the draft area so short viewports still show a usable number of rows.
const DRAFT_MAX_HEIGHT_FLOOR: f32 = 120.0;
/// Largest cap for the draft area so tall viewports do not devote the pane to the draft.
const DRAFT_MAX_HEIGHT_CEILING: f32 = 320.0;

/// Reason shown when the active model does not accept image input.
pub const IMAGE_INPUT_DISABLED_REASON: &str =
    "Image input is disabled for the active model. Enable image_input for this model in Settings.";
/// Reason shown when no provider/model is configured.
pub const NO_PROVIDER_MODEL_REASON: &str =
    "Configure a provider and model in Settings to send messages.";
/// Reason shown while work is active.
pub const WORK_ACTIVE_REASON: &str = "Stop the active work before composing another message.";
/// Reason shown when the session is closed.
pub const SESSION_CLOSED_REASON: &str = "This session is closed.";
/// Reason shown when output reserve plus safety margin leaves no effective input budget.
pub const NO_INPUT_BUDGET_REASON: &str = "No effective input budget: output reserve plus safety margin fills the context window. Lower agent.output_limit_tokens or raise the model's context_window / max_output_tokens in Settings before sending.";

/// A composer validation or state error shown inline; rejected input is never sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerError {
    /// A typed image validation error from `harutal-core`.
    Image(ImageError),
    /// The active model has `image_input = false`; enable it in Settings.
    CapabilityUnsupported,
    /// A picked, dropped, or pasted image could not be read or encoded.
    Unreadable(String),
    /// The message has neither text nor images.
    Empty,
    /// Work is active; press Stop before sending another message.
    Busy,
    /// No provider/model is configured.
    NoProviderModel,
    /// The session is closed.
    SessionClosed,
}

impl ComposerError {
    /// Returns the stable uppercase error code for inline diagnostics.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Image(error) => error.code(),
            Self::CapabilityUnsupported => "CAPABILITY_UNSUPPORTED",
            Self::Unreadable(_) => "IMAGE_UNREADABLE",
            Self::Empty => "EMPTY_MESSAGE",
            Self::Busy => "WORK_ACTIVE",
            Self::NoProviderModel => "NO_PROVIDER_MODEL",
            Self::SessionClosed => "SESSION_CLOSED",
        }
    }

    /// Returns `true` when the error belongs inline in the composer.
    #[must_use]
    pub fn is_inline(&self) -> bool {
        matches!(
            self,
            Self::Image(_) | Self::CapabilityUnsupported | Self::Unreadable(_)
        )
    }
}

impl fmt::Display for ComposerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Image(error) => fmt::Display::fmt(error, formatter),
            Self::CapabilityUnsupported => formatter.write_str(
                "the selected model does not accept image input; enable image_input in Settings",
            ),
            Self::Unreadable(reason) => write!(formatter, "could not read image: {reason}"),
            Self::Empty => formatter.write_str("the message is empty"),
            Self::Busy => formatter
                .write_str("work is already active; press Stop before sending another message"),
            Self::NoProviderModel => formatter.write_str(NO_PROVIDER_MODEL_REASON),
            Self::SessionClosed => formatter.write_str(SESSION_CLOSED_REASON),
        }
    }
}

impl std::error::Error for ComposerError {}

impl From<ImageError> for ComposerError {
    fn from(error: ImageError) -> Self {
        Self::Image(error)
    }
}

/// Image limits derived from `[limits]` plus the fixed 40,000,000 pixel cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComposerImageLimits {
    /// Maximum bytes for one image (`limits.max_image_bytes`).
    pub max_image_bytes: u64,
    /// Maximum images per user message (`limits.max_images_per_message`).
    pub max_images_per_message: u32,
    /// Maximum combined image bytes per user message (`limits.max_message_image_bytes`).
    pub max_message_image_bytes: u64,
    /// Maximum pixels per image (fixed 40,000,000 cap).
    pub max_pixels: u64,
}

impl From<&LimitsConfig> for ComposerImageLimits {
    fn from(limits: &LimitsConfig) -> Self {
        Self {
            max_image_bytes: limits.max_image_bytes,
            max_images_per_message: limits.max_images_per_message,
            max_message_image_bytes: limits.max_message_image_bytes,
            max_pixels: DEFAULT_MAX_PIXELS,
        }
    }
}

impl ComposerImageLimits {
    /// Builds the `harutal-store` blob validation limits for one image.
    #[must_use]
    pub fn blob_limits(self) -> BlobLimits {
        BlobLimits {
            max_image_bytes: self.max_image_bytes,
            max_pixels: self.max_pixels,
        }
    }

    /// Returns the per-message image count limit as `usize`.
    #[must_use]
    pub fn max_images(self) -> usize {
        usize::try_from(self.max_images_per_message).unwrap_or(usize::MAX)
    }
}

/// Any session work that keeps Send switched to Stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkState {
    /// No active work; the composer is editable and the button sends.
    Idle,
    /// A turn/request is streaming.
    Streaming,
    /// A request is waiting to retry.
    RetryWait,
    /// A Python program is executing.
    ProgramRunning,
    /// A shell process is executing.
    ShellRunning,
    /// The root session is waiting at zero token cost for running descendant subagents.
    WaitingForChildren,
    /// A host approval prompt is pending.
    AwaitingApproval,
    /// Automatic or full compaction is active.
    Compacting,
    /// Provider model discovery is running.
    ModelDiscovery,
    /// The session is closed.
    Closed,
}

impl WorkState {
    /// Returns `true` when any work is active and Send becomes Stop.
    #[must_use]
    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Idle | Self::Closed)
    }

    /// Returns the short status text shown in the bottom bar.
    #[must_use]
    pub const fn status_label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Streaming => "streaming",
            Self::RetryWait => "retrying",
            Self::ProgramRunning | Self::ShellRunning => "running",
            Self::WaitingForChildren => "waiting on subagents",
            Self::AwaitingApproval => "awaiting approval",
            Self::Compacting => "compacting",
            Self::ModelDiscovery => "discovering models",
            Self::Closed => "closed",
        }
    }

    /// Maps the actor's high-level status into a composer work state.
    #[must_use]
    pub const fn from_session_status(status: SessionStatus) -> Self {
        match status {
            SessionStatus::Idle => Self::Idle,
            SessionStatus::RunningTurn => Self::Streaming,
            SessionStatus::WaitingForChildren { .. } => Self::WaitingForChildren,
            SessionStatus::AwaitingApproval => Self::AwaitingApproval,
            SessionStatus::Compacting => Self::Compacting,
            SessionStatus::Closed => Self::Closed,
        }
    }
}

/// Why the composer cannot send right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisabledReason {
    /// No provider/model is configured; open Settings.
    NoProviderModel,
    /// The session is closed.
    SessionClosed,
}

/// The primary composer action for the current environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerMode {
    /// Idle and configured: the primary button sends the message.
    Send,
    /// Any work is active: the primary button stops it immediately.
    Stop,
    /// The composer is disabled for the stated reason.
    Disabled(DisabledReason),
}

/// Why image attachment controls are disabled, if they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageAttachGate {
    /// Attach controls are enabled.
    Enabled,
    /// No provider/model is configured.
    NoProviderModel,
    /// The active model has `image_input = false`.
    CapabilityDisabled,
    /// Work is active; stop it first.
    WorkActive,
    /// The session is closed.
    SessionClosed,
}

impl ImageAttachGate {
    /// Returns the short user-facing reason for a disabled gate.
    #[must_use]
    pub const fn reason(self) -> Option<&'static str> {
        match self {
            Self::Enabled => None,
            Self::NoProviderModel => Some(NO_PROVIDER_MODEL_REASON),
            Self::CapabilityDisabled => Some(IMAGE_INPUT_DISABLED_REASON),
            Self::WorkActive => Some(WORK_ACTIVE_REASON),
            Self::SessionClosed => Some(SESSION_CLOSED_REASON),
        }
    }
}

/// Everything the composer needs to validate and route input, with no config lookups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComposerEnvironment {
    /// Whether a provider and model are configured.
    pub provider_model_configured: bool,
    /// Resolved `image_input` capability of the active model.
    pub image_input: bool,
    /// Remaining effective input budget `E = max(0, W - O - B)` for the active route.
    pub effective_input_tokens: u64,
    /// Image limits from `[limits]` plus the fixed pixel cap.
    pub limits: ComposerImageLimits,
    /// Current session work state.
    pub work: WorkState,
}

impl ComposerEnvironment {
    /// Returns the primary button mode: active work always becomes Stop.
    #[must_use]
    pub const fn primary_mode(&self) -> ComposerMode {
        if self.work.is_active() {
            return ComposerMode::Stop;
        }
        if matches!(self.work, WorkState::Closed) {
            return ComposerMode::Disabled(DisabledReason::SessionClosed);
        }
        if !self.provider_model_configured {
            return ComposerMode::Disabled(DisabledReason::NoProviderModel);
        }
        ComposerMode::Send
    }

    /// Returns whether the draft may be submitted right now.
    ///
    /// While the root is waiting for subagents the primary button is Stop, but the user can
    /// still send a steering message that wakes the root immediately.
    #[must_use]
    pub const fn can_submit(&self) -> bool {
        matches!(self.primary_mode(), ComposerMode::Send)
            || matches!(self.work, WorkState::WaitingForChildren)
    }

    /// Returns whether image attach controls are enabled and why not.
    #[must_use]
    pub const fn image_attach_gate(&self) -> ImageAttachGate {
        if matches!(self.work, WorkState::Closed) {
            return ImageAttachGate::SessionClosed;
        }
        if self.work.is_active() {
            return ImageAttachGate::WorkActive;
        }
        if !self.provider_model_configured {
            return ImageAttachGate::NoProviderModel;
        }
        if !self.image_input {
            return ImageAttachGate::CapabilityDisabled;
        }
        ImageAttachGate::Enabled
    }
}

/// A validated pending image attachment ready to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingImage {
    name: Option<String>,
    bytes: Vec<u8>,
    metadata: ImageMetadata,
    /// Content digest computed once at attach time and reused for preview cache keys, so no
    /// frame re-hashes the image bytes.
    digest: Sha256Digest,
}

impl PendingImage {
    fn new(name: Option<String>, bytes: Vec<u8>, metadata: ImageMetadata) -> Self {
        let digest = Sha256Digest::from_bytes(&bytes);
        Self {
            name,
            bytes,
            metadata,
            digest,
        }
    }

    /// Returns the content digest of the validated image bytes.
    #[must_use]
    pub fn digest(&self) -> Sha256Digest {
        self.digest
    }

    /// Returns the untrusted display-only filename, if one was supplied.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Returns the validated raw image bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the validated image metadata.
    #[must_use]
    pub fn metadata(&self) -> ImageMetadata {
        self.metadata
    }

    /// Returns the validated media type.
    #[must_use]
    pub fn media_type(&self) -> ImageMediaType {
        self.metadata.media_type
    }

    /// Returns the image width in pixels.
    #[must_use]
    pub fn width(&self) -> NonZeroU32 {
        self.metadata.width
    }

    /// Returns the image height in pixels.
    #[must_use]
    pub fn height(&self) -> NonZeroU32 {
        self.metadata.height
    }

    /// Returns the exact image byte length.
    #[must_use]
    pub fn byte_len(&self) -> NonZeroU64 {
        self.metadata.bytes
    }

    /// Returns a sanitized, bounded display name for the preview.
    #[must_use]
    pub fn display_name(&self) -> String {
        match self.name.as_deref() {
            Some(raw) if !raw.trim().is_empty() => sanitize_display_name(raw),
            _ => "pasted image".to_owned(),
        }
    }

    /// Returns a human-readable byte size label.
    #[must_use]
    pub fn size_label(&self) -> String {
        format_byte_size(self.metadata.bytes.get())
    }

    /// Returns the `width×height` dimensions label.
    #[must_use]
    pub fn dimensions_label(&self) -> String {
        format!("{}×{}", self.metadata.width, self.metadata.height)
    }

    /// Returns the display format label (`PNG`, `JPEG`, or `WebP`).
    #[must_use]
    pub fn format_label(&self) -> &'static str {
        match self.metadata.media_type {
            ImageMediaType::Png => "PNG",
            ImageMediaType::Jpeg => "JPEG",
            ImageMediaType::Webp => "WebP",
        }
    }

    /// Returns the full preview caption: name, size, dimensions, and format.
    #[must_use]
    pub fn preview_caption(&self) -> String {
        format!(
            "{} ({}, {}, {})",
            self.display_name(),
            self.size_label(),
            self.dimensions_label(),
            self.format_label()
        )
    }

    /// Builds the actor attachment payload.
    #[must_use]
    pub fn to_attachment(&self) -> UserImageAttachment {
        UserImageAttachment {
            name: self.name.clone(),
            bytes: self.bytes.clone(),
        }
    }
}

fn sanitize_display_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= MAX_DISPLAY_NAME_CHARS {
        return trimmed.to_owned();
    }
    let mut bounded: String = trimmed.chars().take(MAX_DISPLAY_NAME_CHARS).collect();
    bounded.push('…');
    bounded
}

/// Formats a byte count with binary units for preview captions.
#[must_use]
pub fn format_byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else if bytes < GIB {
        format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
    } else {
        format!("{:.1} GiB", bytes as f64 / 1_073_741_824.0)
    }
}

/// A local image candidate from a picker or drop before reading and validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalImageCandidate {
    name: Option<String>,
    path: Option<PathBuf>,
    encoded_bytes: Option<Vec<u8>>,
}

impl LocalImageCandidate {
    /// Creates a candidate from a local file path; the filename is display-only.
    #[must_use]
    pub fn from_path(path: PathBuf) -> Self {
        let name = path
            .file_name()
            .map(|file_name| file_name.to_string_lossy().into_owned());
        Self {
            name,
            path: Some(path),
            encoded_bytes: None,
        }
    }

    /// Creates a candidate from already-encoded image bytes (clipboard or paste).
    #[must_use]
    pub fn from_encoded(name: Option<String>, bytes: Vec<u8>) -> Self {
        Self {
            name,
            path: None,
            encoded_bytes: Some(bytes),
        }
    }

    /// Returns the untrusted display-only filename.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Returns the local file path, if this candidate reads from disk.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Returns the encoded bytes, if this candidate already carries them.
    #[must_use]
    pub fn encoded_bytes(&self) -> Option<&[u8]> {
        self.encoded_bytes.as_deref()
    }
}

/// Converts egui dropped-file handles into local image candidates without reading bytes.
#[must_use]
pub fn dropped_file_candidates(files: &[egui::DroppedFileHandle]) -> Vec<LocalImageCandidate> {
    files
        .iter()
        .map(|file| LocalImageCandidate::from_path(file.path().to_path_buf()))
        .collect()
}

/// Reads at most `max_bytes + 1` bytes from a local image file so oversized files are
/// rejected without unbounded allocation.
///
/// # Errors
///
/// Returns [`ComposerError::Unreadable`] on I/O failure or [`ImageError::TooLarge`] when the
/// file exceeds `max_bytes`.
pub fn read_image_file_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, ComposerError> {
    let file = std::fs::File::open(path).map_err(|error| {
        ComposerError::Unreadable(format!("could not open {}: {error}", path.display()))
    })?;
    if let Ok(metadata) = file.metadata()
        && metadata.len() > max_bytes
    {
        return Err(ComposerError::Image(ImageError::TooLarge {
            bytes: metadata.len(),
            max_bytes,
        }));
    }
    let limit = max_bytes.saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).map_err(|error| {
        ComposerError::Unreadable(format!("could not read {}: {error}", path.display()))
    })?;
    let read_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if read_len > max_bytes {
        return Err(ComposerError::Image(ImageError::TooLarge {
            bytes: read_len,
            max_bytes,
        }));
    }
    Ok(bytes)
}

fn invalid_image(reason: &str) -> ComposerError {
    ComposerError::Image(ImageError::Invalid {
        reason: reason.to_owned(),
    })
}

fn check_pixel_limit(width: u32, height: u32, max_pixels: u64) -> Result<(), ComposerError> {
    if width == 0 || height == 0 {
        return Err(invalid_image("image dimensions are zero"));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > max_pixels {
        return Err(invalid_image(&format!(
            "image has {pixels} pixels, exceeding the {max_pixels} pixel limit"
        )));
    }
    Ok(())
}

fn rgba_buffer_len(width: u32, height: u32) -> Option<usize> {
    let width = usize::try_from(width).ok()?;
    let height = usize::try_from(height).ok()?;
    width.checked_mul(height)?.checked_mul(4)
}

/// Encodes unmultiplied RGBA pixels as PNG bytes for clipboard/paste attachments.
///
/// # Errors
///
/// Returns [`ComposerError::Image`] when the buffer length or dimensions are invalid, or
/// [`ComposerError::Unreadable`] when PNG encoding fails.
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, ComposerError> {
    let Some(expected) = rgba_buffer_len(width, height) else {
        return Err(invalid_image(
            "image dimensions overflow the RGBA buffer size",
        ));
    };
    if expected != rgba.len() {
        return Err(invalid_image(
            "RGBA buffer length does not match the image dimensions",
        ));
    }
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|error| {
            ComposerError::Unreadable(format!("could not encode image as PNG: {error}"))
        })?;
    Ok(png)
}

/// Encodes an egui [`ColorImage`] (clipboard paste event) as PNG bytes within `limits`.
///
/// # Errors
///
/// Returns [`ComposerError::Image`] when dimensions are invalid or exceed the pixel cap, or
/// [`ComposerError::Unreadable`] when PNG encoding fails.
pub fn encode_color_image_png(
    image: &ColorImage,
    limits: &ComposerImageLimits,
) -> Result<Vec<u8>, ComposerError> {
    let [width, height] = image.resolution();
    let width = u32::try_from(width)
        .map_err(|_conversion_error| invalid_image("image width does not fit in 32 bits"))?;
    let height = u32::try_from(height)
        .map_err(|_conversion_error| invalid_image("image height does not fit in 32 bits"))?;
    check_pixel_limit(width, height, limits.max_pixels)?;
    let rgba: Vec<u8> = image
        .pixels()
        .iter()
        .flat_map(|pixel| pixel.to_srgba_unmultiplied())
        .collect();
    encode_rgba_to_png(width, height, &rgba)
}

/// Decodes a bounded thumbnail preview for a validated image.
///
/// Returns `None` when the image cannot be decoded within the preview allocation budget; the
/// attachment itself remains valid and the composer shows a placeholder.
#[must_use]
pub fn decode_preview(bytes: &[u8]) -> Option<ColorImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(PREVIEW_MAX_EDGE * 128);
    limits.max_image_height = Some(PREVIEW_MAX_EDGE * 128);
    limits.max_alloc = Some(PREVIEW_MAX_ALLOC_BYTES);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    let thumbnail = if decoded.width() > PREVIEW_MAX_EDGE || decoded.height() > PREVIEW_MAX_EDGE {
        decoded.thumbnail(PREVIEW_MAX_EDGE, PREVIEW_MAX_EDGE)
    } else {
        decoded
    };
    let rgba = thumbnail.to_rgba8();
    let (width, height) = rgba.dimensions();
    let resolution = [usize::try_from(width).ok()?, usize::try_from(height).ok()?];
    Some(ColorImage::from_rgba_unmultiplied(
        resolution,
        rgba.as_raw(),
    ))
}

/// Downsamples a clipboard [`ColorImage`] to a bounded preview without encoding or decoding.
///
/// A paste event already carries decoded pixels, so the composer preview never has to decode
/// the PNG it just encoded. Each destination pixel averages a bounded strided sample of the
/// source rect, keeping the work small even for a 4K screenshot.
#[must_use]
pub fn preview_from_color_image(image: &ColorImage) -> ColorImage {
    let [width, height] = image.resolution();
    if width == 0 || height == 0 {
        return image.clone();
    }
    let max_edge = usize::try_from(PREVIEW_MAX_EDGE).unwrap_or(usize::MAX);
    if width <= max_edge && height <= max_edge {
        return image.clone();
    }
    let scale = (max_edge as f32 / width as f32).min(max_edge as f32 / height as f32);
    let target_w = ((width as f32 * scale).round() as usize).clamp(1, max_edge);
    let target_h = ((height as f32 * scale).round() as usize).clamp(1, max_edge);
    let source = image.pixels();
    let mut pixels = Vec::with_capacity(target_w * target_h);
    for ty in 0..target_h {
        let y0 = ty * height / target_h;
        let y1 = (((ty + 1) * height / target_h).max(y0 + 1)).min(height);
        let step_y = ((y1 - y0) / 4).max(1);
        for tx in 0..target_w {
            let x0 = tx * width / target_w;
            let x1 = (((tx + 1) * width / target_w).max(x0 + 1)).min(width);
            let step_x = ((x1 - x0) / 4).max(1);
            let mut red = 0u32;
            let mut green = 0u32;
            let mut blue = 0u32;
            let mut alpha = 0u32;
            let mut count = 0u32;
            for y in (y0..y1).step_by(step_y) {
                let row = y * width;
                for x in (x0..x1).step_by(step_x) {
                    let [r, g, b, a] = source[row + x].to_srgba_unmultiplied();
                    red += u32::from(r);
                    green += u32::from(g);
                    blue += u32::from(b);
                    alpha += u32::from(a);
                    count += 1;
                }
            }
            let count = count.max(1);
            pixels.push(Color32::from_rgba_unmultiplied(
                u8::try_from(red / count).unwrap_or(u8::MAX),
                u8::try_from(green / count).unwrap_or(u8::MAX),
                u8::try_from(blue / count).unwrap_or(u8::MAX),
                u8::try_from(alpha / count).unwrap_or(u8::MAX),
            ));
        }
    }
    ColorImage::new([target_w, target_h], pixels)
}

/// Stages a clipboard-pasted image, encoding large images on a worker thread.
///
/// Small images (under [`SYNC_PASTE_MAX_PIXELS`]) encode in microseconds and attach inline so
/// the chip appears in the same frame; screenshots and other large pastes go to a worker so the
/// UI thread never blocks on PNG encoding.
fn attach_pasted_image(
    services: &mut ComposerServices,
    state: &mut ComposerState,
    env: &ComposerEnvironment,
    owner: Option<SessionId>,
    image: &Arc<ColorImage>,
    context: &Context,
) {
    let [width, height] = image.resolution();
    let pixels = u64::try_from(width.saturating_mul(height)).unwrap_or(u64::MAX);
    if pixels <= SYNC_PASTE_MAX_PIXELS {
        let before = state.attachments().len();
        let _outcome = state.attach_paste_image(image, env);
        if state.attachments().len() > before
            && let Some(attachment) = state.attachments().last()
        {
            services.prime_preview(attachment.digest(), preview_from_color_image(image));
        }
        return;
    }
    if let Err(error) = state.ensure_stageable(env) {
        state.record_error(&error);
        return;
    }
    services.start_paste_encode(context, owner, Arc::clone(image), env.limits);
}

/// PNG-encodes a clipboard image and builds its thumbnail (worker-thread body).
fn prepare_paste(
    image: &ColorImage,
    limits: &ComposerImageLimits,
) -> Result<PreparedPaste, ComposerError> {
    let preview = preview_from_color_image(image);
    let bytes = encode_color_image_png(image, limits)?;
    Ok(PreparedPaste { bytes, preview })
}

/// Picks local image files chosen by the user.
pub trait ImagePicker {
    /// Opens the native picker and returns selected paths; empty when cancelled.
    fn pick_images(&mut self) -> Vec<PathBuf>;
}

/// Native file picker backed by `rfd` with PNG/JPEG/WebP filters.
#[derive(Debug, Clone)]
pub struct RfdImagePicker {
    runtime: tokio::runtime::Handle,
}

impl RfdImagePicker {
    /// Creates a picker that opens the portal dialog on `runtime`.
    #[must_use]
    pub fn new(runtime: tokio::runtime::Handle) -> Self {
        Self { runtime }
    }
}

impl ImagePicker for RfdImagePicker {
    fn pick_images(&mut self) -> Vec<PathBuf> {
        crate::portal::with_portal_runtime(&self.runtime, || {
            rfd::FileDialog::new()
                .add_filter("Images (PNG, JPEG, WebP)", &["png", "jpg", "jpeg", "webp"])
                .pick_files()
                .unwrap_or_default()
        })
    }
}

/// A normalized keyboard shortcut handled by the composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerKey {
    /// Plain Enter sends when idle.
    Enter,
    /// Shift+Enter inserts a newline.
    ShiftEnter,
    /// Escape stops any active work without confirmation.
    Escape,
}

/// What the composer does for one keyboard shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerKeyAction {
    /// Send the validated message.
    Send,
    /// Insert a newline into the draft.
    InsertNewline,
    /// Stop active work immediately.
    Stop,
    /// Do nothing.
    None,
}

/// A validated user message ready for the session actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendRequest {
    /// User text (Markdown; may be empty for an image-only message).
    pub text: String,
    /// Raw validated user images.
    pub images: Vec<UserImageAttachment>,
    /// Explicit source reattachments included in `text`, recorded as audit events.
    pub reattachments: Vec<SourceReattachment>,
}

/// A staged review comment or `context.recall` reference chip attached above the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedRef {
    /// Short single-line label shown inside the chip.
    pub label: String,
    /// Verbatim text prepended to the outgoing message on send.
    pub prompt_text: String,
    /// Structured source reattachment provenance, when this chip reattaches a user source.
    pub source: Option<SourceReattachment>,
}

/// Mutable composer state: draft text, pending images, staged refs, inline error, and IME state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComposerState {
    draft: String,
    attachments: Vec<PendingImage>,
    /// Staged diff-review comments or recall snippets displayed as removable chips above the box.
    pub staged_refs: Vec<StagedRef>,
    /// Universal composer `/` palette state (skills and draft-start built-in commands).
    pub(crate) slash_palette: crate::slash_palette::SlashPaletteState,
    inline_error: Option<ComposerError>,
    ime_composing: bool,
    focus_requested: bool,
}

impl ComposerState {
    /// Creates an empty composer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current Markdown draft.
    #[must_use]
    pub fn draft(&self) -> &str {
        &self.draft
    }

    /// Returns mutable access to the draft for the text edit widget.
    pub fn draft_mut(&mut self) -> &mut String {
        &mut self.draft
    }

    /// Replaces the draft (used to restore per-session drafts).
    pub fn set_draft(&mut self, draft: impl Into<String>) {
        self.draft = draft.into();
    }

    /// Returns the validated pending image attachments.
    #[must_use]
    pub fn attachments(&self) -> &[PendingImage] {
        &self.attachments
    }

    /// Returns the current inline validation error, if any.
    #[must_use]
    pub fn inline_error(&self) -> Option<&ComposerError> {
        self.inline_error.as_ref()
    }

    /// Clears the inline error.
    pub fn clear_inline_error(&mut self) {
        self.inline_error = None;
    }

    /// Returns `true` when there is sendable text, a staged ref, or at least one image.
    #[must_use]
    pub fn has_content(&self) -> bool {
        !self.draft.trim().is_empty()
            || !self.attachments.is_empty()
            || !self.staged_refs.is_empty()
    }

    /// Appends a staged chip (diff review comment or `context.recall` snippet) above the composer.
    pub fn push_staged_ref(&mut self, label: impl Into<String>, prompt_text: impl Into<String>) {
        self.staged_refs.push(StagedRef {
            label: label.into(),
            prompt_text: prompt_text.into(),
            source: None,
        });
    }

    /// Stages one explicit user source reattachment with exact quote text and provenance.
    pub fn push_staged_source(
        &mut self,
        label: impl Into<String>,
        prompt_text: impl Into<String>,
        reattachment: SourceReattachment,
    ) {
        self.staged_refs.push(StagedRef {
            label: label.into(),
            prompt_text: prompt_text.into(),
            source: Some(reattachment),
        });
    }

    /// Requests keyboard focus for the text edit on the next frame.
    pub fn request_focus(&mut self) {
        self.focus_requested = true;
    }

    /// Returns whether an IME composition is currently active.
    #[must_use]
    pub fn is_ime_composing(&self) -> bool {
        self.ime_composing
    }

    /// Removes and returns the attachment at `index`.
    pub fn remove_attachment(&mut self, index: usize) -> Option<PendingImage> {
        if index >= self.attachments.len() {
            return None;
        }
        Some(self.attachments.remove(index))
    }

    /// Observes one egui event to track IME composition so Enter never sends mid-composition.
    pub fn observe_ime(&mut self, event: &Event) {
        if let Event::Ime(ime) = event {
            match ime {
                ImeEvent::Preedit { text, .. } => self.ime_composing = !text.is_empty(),
                ImeEvent::Commit(_) => self.ime_composing = false,
                _ => {}
            }
        }
    }

    /// Maps a normalized shortcut to its composer action, honoring IME and work state.
    #[must_use]
    pub fn shortcut_action(
        &self,
        key: ComposerKey,
        env: &ComposerEnvironment,
    ) -> ComposerKeyAction {
        match key {
            ComposerKey::Escape => {
                if env.work.is_active() {
                    ComposerKeyAction::Stop
                } else {
                    ComposerKeyAction::None
                }
            }
            ComposerKey::ShiftEnter => {
                if env.can_submit() {
                    ComposerKeyAction::InsertNewline
                } else {
                    ComposerKeyAction::None
                }
            }
            ComposerKey::Enter => {
                if self.ime_composing {
                    return ComposerKeyAction::None;
                }
                if env.can_submit() {
                    ComposerKeyAction::Send
                } else {
                    ComposerKeyAction::None
                }
            }
        }
    }

    /// Validates and attaches every candidate in order, keeping valid ones and returning the
    /// first error; rejected candidates never become attachments.
    ///
    /// # Errors
    ///
    /// Returns the first validation error and stores it as the inline error.
    pub fn attach_candidates(
        &mut self,
        candidates: Vec<LocalImageCandidate>,
        env: &ComposerEnvironment,
    ) -> Result<(), ComposerError> {
        if candidates.is_empty() {
            return Ok(());
        }
        let mut first_error: Option<ComposerError> = None;
        let mut attached_any = false;
        for candidate in candidates {
            match self.attach_one(candidate, env) {
                Ok(()) => attached_any = true,
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if let Some(error) = first_error {
            self.record_error(&error);
            Err(error)
        } else {
            if attached_any {
                self.inline_error = None;
            }
            Ok(())
        }
    }

    /// Attaches dropped files from egui without calling their unbounded `bytes()` method.
    ///
    /// # Errors
    ///
    /// Returns the first validation error and stores it as the inline error.
    pub fn attach_dropped_files(
        &mut self,
        files: &[egui::DroppedFileHandle],
        env: &ComposerEnvironment,
    ) -> Result<(), ComposerError> {
        if files.is_empty() {
            return Ok(());
        }
        if let Err(error) = ensure_can_attach(env) {
            self.record_error(&error);
            return Err(error);
        }
        let candidates = dropped_file_candidates(files);
        self.attach_candidates(candidates, env)
    }

    /// Opens the injected picker (when image attach is enabled) and attaches selected files.
    ///
    /// # Errors
    ///
    /// Returns the first validation error and stores it as the inline error.
    pub fn attach_from_picker(
        &mut self,
        picker: &mut dyn ImagePicker,
        env: &ComposerEnvironment,
    ) -> Result<(), ComposerError> {
        if let Err(error) = ensure_can_attach(env) {
            self.record_error(&error);
            return Err(error);
        }
        let paths = picker.pick_images();
        if paths.is_empty() {
            return Ok(());
        }
        let candidates = paths
            .into_iter()
            .map(LocalImageCandidate::from_path)
            .collect();
        self.attach_candidates(candidates, env)
    }

    /// Encodes and attaches an egui clipboard paste event image.
    ///
    /// # Errors
    ///
    /// Returns the first validation error and stores it as the inline error.
    pub fn attach_paste_image(
        &mut self,
        image: &ColorImage,
        env: &ComposerEnvironment,
    ) -> Result<(), ComposerError> {
        if let Err(error) = ensure_can_attach(env) {
            self.record_error(&error);
            return Err(error);
        }
        let bytes = match encode_color_image_png(image, &env.limits) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.record_error(&error);
                return Err(error);
            }
        };
        let candidate = LocalImageCandidate::from_encoded(None, bytes);
        self.attach_candidates(vec![candidate], env)
    }

    /// Rejects an attachment before any expensive work when capability, work state, or the
    /// per-message image count already rule it out.
    fn ensure_stageable(&self, env: &ComposerEnvironment) -> Result<(), ComposerError> {
        ensure_can_attach(env)?;
        let max_images = env.limits.max_images();
        if self.attachments.len() >= max_images {
            return Err(ComposerError::Image(ImageError::TooMany {
                count: self.attachments.len().saturating_add(1),
                max_count: max_images,
            }));
        }
        Ok(())
    }

    /// Re-validates capability, image count, per-image limits, and total bytes, then returns
    /// the message payload and clears the composer on success.
    ///
    /// # Errors
    ///
    /// Returns a typed error; validation errors are stored inline and the draft, attachments,
    /// and inline error are left untouched for rejected input.
    pub fn submit(&mut self, env: &ComposerEnvironment) -> Result<SendRequest, ComposerError> {
        match env.primary_mode() {
            ComposerMode::Stop if !matches!(env.work, WorkState::WaitingForChildren) => {
                return Err(ComposerError::Busy);
            }
            ComposerMode::Stop | ComposerMode::Send => {}
            ComposerMode::Disabled(DisabledReason::NoProviderModel) => {
                return Err(ComposerError::NoProviderModel);
            }
            ComposerMode::Disabled(DisabledReason::SessionClosed) => {
                return Err(ComposerError::SessionClosed);
            }
        }
        if !self.has_content() {
            return Err(ComposerError::Empty);
        }
        if let Err(error) = validate_for_send(&self.attachments, env) {
            self.record_error(&error);
            return Err(error);
        }
        let mut text = if self.staged_refs.is_empty() {
            self.draft.clone()
        } else {
            let mut parts: Vec<String> = self
                .staged_refs
                .iter()
                .map(|r| r.prompt_text.clone())
                .collect();
            let draft_trimmed = self.draft.trim();
            if !draft_trimmed.is_empty() {
                parts.push(draft_trimmed.to_owned());
            }
            parts.join("\n\n")
        };
        if text.is_empty() && !self.draft.is_empty() {
            text = self.draft.clone();
        }
        let request = SendRequest {
            text,
            images: self
                .attachments
                .iter()
                .map(PendingImage::to_attachment)
                .collect(),
            reattachments: self
                .staged_refs
                .iter()
                .filter_map(|staged| staged.source.clone())
                .collect(),
        };
        self.draft.clear();
        self.attachments.clear();
        self.staged_refs.clear();
        self.inline_error = None;
        Ok(request)
    }

    fn attach_one(
        &mut self,
        candidate: LocalImageCandidate,
        env: &ComposerEnvironment,
    ) -> Result<(), ComposerError> {
        ensure_can_attach(env)?;
        let max_images = env.limits.max_images();
        if self.attachments.len() >= max_images {
            return Err(ComposerError::Image(ImageError::TooMany {
                count: self.attachments.len().saturating_add(1),
                max_count: max_images,
            }));
        }
        let bytes = if let Some(bytes) = candidate.encoded_bytes {
            bytes
        } else if let Some(path) = candidate.path {
            read_image_file_bounded(&path, env.limits.max_image_bytes)?
        } else {
            return Err(ComposerError::Unreadable(
                "image source has neither a path nor encoded bytes".to_owned(),
            ));
        };
        let metadata =
            validate_image(&bytes, &env.limits.blob_limits()).map_err(ComposerError::Image)?;
        let mut total_bytes = metadata.bytes.get();
        for attachment in &self.attachments {
            total_bytes = total_bytes.saturating_add(attachment.metadata.bytes.get());
        }
        if total_bytes > env.limits.max_message_image_bytes {
            return Err(ComposerError::Image(ImageError::MessageTooLarge {
                bytes: total_bytes,
                max_bytes: env.limits.max_message_image_bytes,
            }));
        }
        self.attachments
            .push(PendingImage::new(candidate.name, bytes, metadata));
        Ok(())
    }

    fn record_error(&mut self, error: &ComposerError) {
        if error.is_inline() {
            self.inline_error = Some(error.clone());
        }
    }
}

fn ensure_can_attach(env: &ComposerEnvironment) -> Result<(), ComposerError> {
    match env.image_attach_gate() {
        ImageAttachGate::Enabled => Ok(()),
        ImageAttachGate::CapabilityDisabled => Err(ComposerError::CapabilityUnsupported),
        ImageAttachGate::NoProviderModel => Err(ComposerError::NoProviderModel),
        ImageAttachGate::WorkActive => Err(ComposerError::Busy),
        ImageAttachGate::SessionClosed => Err(ComposerError::SessionClosed),
    }
}

fn validate_for_send(
    attachments: &[PendingImage],
    env: &ComposerEnvironment,
) -> Result<(), ComposerError> {
    if attachments.is_empty() {
        return Ok(());
    }
    if !env.image_input {
        return Err(ComposerError::CapabilityUnsupported);
    }
    let max_images = env.limits.max_images();
    if attachments.len() > max_images {
        return Err(ComposerError::Image(ImageError::TooMany {
            count: attachments.len(),
            max_count: max_images,
        }));
    }
    let mut total_bytes: u64 = 0;
    for attachment in attachments {
        validate_image(&attachment.bytes, &env.limits.blob_limits())
            .map_err(ComposerError::Image)?;
        total_bytes = total_bytes.saturating_add(attachment.metadata.bytes.get());
    }
    if total_bytes > env.limits.max_message_image_bytes {
        return Err(ComposerError::Image(ImageError::MessageTooLarge {
            bytes: total_bytes,
            max_bytes: env.limits.max_message_image_bytes,
        }));
    }
    Ok(())
}

/// Result of PNG-encoding a clipboard paste on a worker thread.
struct PreparedPaste {
    /// Encoded PNG bytes ready for validation and staging.
    bytes: Vec<u8>,
    /// Thumbnail built straight from the clipboard pixels, so the chip never decodes the PNG.
    preview: ColorImage,
}

/// Outcome slot shared with the paste-encoding worker thread.
type PasteSlot = Arc<Mutex<Option<Result<PreparedPaste, ComposerError>>>>;

/// Outcome slot shared with a thumbnail-decoding worker thread.
type PreviewSlot = Arc<Mutex<Option<Option<ColorImage>>>>;

/// What the composer can show for one staged attachment's thumbnail this frame.
enum PreviewState {
    /// The decoded thumbnail is uploaded and ready to draw.
    Ready(egui::TextureHandle),
    /// A worker thread is still decoding the thumbnail.
    Pending,
    /// The image could not be decoded within the preview budget.
    Unavailable,
}

/// One clipboard paste whose encoding is still running on a worker thread.
struct PendingPaste {
    /// Composer it was pasted into; results are dropped when another composer renders.
    owner: Option<SessionId>,
    /// Slot the worker fills when the encode finishes.
    slot: PasteSlot,
}

/// Injected OS services and cached preview textures for the composer panel.
pub struct ComposerServices {
    picker: Box<dyn ImagePicker>,
    previews: BTreeMap<Sha256Digest, egui::TextureHandle>,
    preview_failures: BTreeSet<Sha256Digest>,
    /// Decoded previews supplied by a source that already had the pixels (clipboard paste).
    primed_previews: BTreeMap<Sha256Digest, ColorImage>,
    /// Clipboard pastes still being encoded off the UI thread.
    pending_pastes: Vec<PendingPaste>,
    /// Thumbnail decodes running on worker threads, keyed by image digest.
    pending_previews: BTreeMap<Sha256Digest, PreviewSlot>,
}

impl ComposerServices {
    /// Builds services with an injected file picker.
    #[must_use]
    pub fn new(picker: Box<dyn ImagePicker>) -> Self {
        Self {
            picker,
            previews: BTreeMap::new(),
            preview_failures: BTreeSet::new(),
            primed_previews: BTreeMap::new(),
            pending_pastes: Vec::new(),
            pending_previews: BTreeMap::new(),
        }
    }

    /// Builds the native `rfd` picker service, which opens its portal dialog on `runtime`.
    #[must_use]
    pub fn native(runtime: &tokio::runtime::Handle) -> Self {
        Self::new(Box::new(RfdImagePicker::new(runtime.clone())))
    }

    /// Returns the thumbnail state for one staged attachment, decoding large images on a
    /// worker thread instead of blocking the frame.
    fn preview_state(&mut self, context: &Context, attachment: &PendingImage) -> PreviewState {
        let digest = attachment.digest();
        if let Some(texture) = self.previews.get(&digest) {
            return PreviewState::Ready(texture.clone());
        }
        if self.preview_failures.contains(&digest) {
            return PreviewState::Unavailable;
        }
        if let Some(preview) = self.primed_previews.remove(&digest) {
            return self.upload_preview(context, digest, preview);
        }
        if let Some(slot) = self.pending_previews.get(&digest) {
            let ready = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
            return match ready {
                None => PreviewState::Pending,
                Some(Some(preview)) => {
                    self.pending_previews.remove(&digest);
                    self.upload_preview(context, digest, preview)
                }
                Some(None) => {
                    self.pending_previews.remove(&digest);
                    self.preview_failures.insert(digest);
                    PreviewState::Unavailable
                }
            };
        }
        let pixels = u64::from(attachment.width().get()) * u64::from(attachment.height().get());
        if pixels > INLINE_PREVIEW_MAX_PIXELS {
            self.start_preview_decode(context, digest, attachment.bytes.clone());
            return PreviewState::Pending;
        }
        if let Some(preview) = decode_preview(&attachment.bytes) {
            self.upload_preview(context, digest, preview)
        } else {
            self.preview_failures.insert(digest);
            PreviewState::Unavailable
        }
    }

    fn upload_preview(
        &mut self,
        context: &Context,
        digest: Sha256Digest,
        preview: ColorImage,
    ) -> PreviewState {
        let texture = context.load_texture(
            format!("harutal-composer-preview-{digest}"),
            preview,
            egui::TextureOptions::LINEAR,
        );
        self.previews.insert(digest, texture.clone());
        PreviewState::Ready(texture)
    }

    fn start_preview_decode(&mut self, context: &Context, digest: Sha256Digest, bytes: Vec<u8>) {
        let slot: PreviewSlot = Arc::new(Mutex::new(None));
        let worker_slot = Arc::clone(&slot);
        let worker_context = context.clone();
        std::thread::spawn(move || {
            let decoded = decode_preview(&bytes);
            *worker_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(decoded);
            worker_context.request_repaint();
        });
        self.pending_previews.insert(digest, slot);
    }

    fn retain_previews(&mut self, attachments: &[PendingImage]) {
        let live: BTreeSet<Sha256Digest> = attachments.iter().map(PendingImage::digest).collect();
        self.previews.retain(|digest, _| live.contains(digest));
        self.preview_failures.retain(|digest| live.contains(digest));
        self.primed_previews
            .retain(|digest, _| live.contains(digest));
        self.pending_previews
            .retain(|digest, _| live.contains(digest));
    }

    /// Stores an already-decoded preview for a staged image so the next frame uploads a texture
    /// without decoding the encoded bytes again (clipboard paste already holds the pixels).
    fn prime_preview(&mut self, digest: Sha256Digest, preview: ColorImage) {
        self.primed_previews.insert(digest, preview);
    }

    /// Starts PNG-encoding a large clipboard paste on a worker thread.
    ///
    /// The worker writes the encoded bytes and thumbnail into a slot and requests a repaint;
    /// the next frame's [`Self::poll_paste_results`] stages the attachment.
    fn start_paste_encode(
        &mut self,
        context: &Context,
        owner: Option<SessionId>,
        image: Arc<ColorImage>,
        limits: ComposerImageLimits,
    ) {
        let slot: PasteSlot = Arc::new(Mutex::new(None));
        let worker_slot = Arc::clone(&slot);
        let worker_context = context.clone();
        std::thread::spawn(move || {
            let outcome = prepare_paste(&image, &limits);
            *worker_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
            worker_context.request_repaint();
        });
        self.pending_pastes.push(PendingPaste { owner, slot });
    }

    /// Stages every finished background paste for `owner` and returns how many are still
    /// encoding.
    ///
    /// Pastes that were started for a different composer are discarded: the session they
    /// belonged to is no longer on screen, and attaching them here would leak an image into
    /// the wrong draft.
    fn poll_paste_results(
        &mut self,
        owner: Option<SessionId>,
        state: &mut ComposerState,
        env: &ComposerEnvironment,
    ) -> usize {
        let mut still_pending = Vec::new();
        for job in std::mem::take(&mut self.pending_pastes) {
            if job.owner != owner {
                continue;
            }
            let ready = job
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            match ready {
                None => still_pending.push(job),
                Some(Ok(prepared)) => {
                    let digest = Sha256Digest::from_bytes(&prepared.bytes);
                    if state
                        .attach_candidates(
                            vec![LocalImageCandidate::from_encoded(None, prepared.bytes)],
                            env,
                        )
                        .is_ok()
                    {
                        self.primed_previews.insert(digest, prepared.preview);
                    }
                }
                Some(Err(error)) => state.record_error(&error),
            }
        }
        self.pending_pastes = still_pending;
        self.pending_pastes.len()
    }

    /// Returns whether a background paste encode is still in flight for this composer.
    #[must_use]
    pub fn has_pending_paste(&self) -> bool {
        !self.pending_pastes.is_empty()
    }

    /// Returns how many background paste encodes are in flight.
    fn pending_count(&self) -> usize {
        self.pending_pastes.len()
    }

    /// Registers an unfinished paste job with no worker thread (tests only).
    #[cfg(test)]
    fn push_pending_for_test(&mut self, owner: Option<SessionId>) {
        self.pending_pastes.push(PendingPaste {
            owner,
            slot: Arc::new(Mutex::new(None)),
        });
    }
}

/// One selectable `(provider, model)` entry for the inline composer model selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerModelOption {
    /// Owning provider key.
    pub provider: ProviderId,
    /// Effective provider display name (used to disambiguate when multiple providers exist).
    pub provider_name: String,
    /// Wire model id.
    pub model: ModelId,
    /// Effective local display name: the user alias, else the wire-id tail.
    pub display_name: String,
}

/// Optional integrated footer controls rendered inside the composer box.
pub struct ComposerFooterControls<'a> {
    /// Active session permission mode.
    pub permission_mode: PermissionMode,
    /// Active provider key, when configured.
    pub active_provider: Option<&'a ProviderId>,
    /// Active wire model id, when configured.
    pub active_model: Option<&'a ModelId>,
    /// Configured models available to pick directly from the composer.
    pub model_options: &'a [ComposerModelOption],
    /// Active reasoning effort level (`None` = model default).
    pub active_reasoning: Option<&'a ReasoningLevel>,
    /// Supported reasoning effort levels for the active model (empty hides the selector).
    pub reasoning_levels: &'a [ReasoningLevel],
    /// Paradox nested tooltip controller.
    pub tooltips: Option<&'a mut ParadoxTooltipState>,
    /// Number of pending skill suggestions shown on the compact middle-slot footer pill.
    pub skill_suggestions_count: usize,
    /// Whether the anchored Skill Suggestion popover is currently open.
    pub skill_suggestions_open: bool,
    /// Latest skills catalog snapshot offered by the universal `/` palette.
    pub skills_catalog: Option<&'a harutal_core::skills::SkillsCatalogView>,
    /// Whether `/compact` is currently available for this session.
    pub can_compact_session: bool,
}

/// Actions the composer requests from the application shell for one frame.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComposerOutput {
    /// A validated message to send to the session actor.
    pub send: Option<SendRequest>,
    /// Immediate Stop requested by the Stop button or Escape.
    pub stop: bool,
    /// The user asked to open Settings.
    pub open_settings: bool,
    /// The user asked to open Settings directly on the Models tab.
    pub open_models_settings: bool,
    /// The user asked to open the Compaction budget preview to recover from zero input budget.
    pub open_budget_settings: bool,
    /// The user selected a different permission mode from inside the composer box.
    pub permission_change: Option<PermissionMode>,
    /// The user selected a different `(provider, model)` from inside the composer box.
    pub model_change: Option<(ProviderId, ModelId)>,
    /// The user selected a different reasoning level (`None` = model default) from inside the box.
    pub reasoning_change: Option<Option<ReasoningLevel>>,
    /// The user clicked an attached image thumbnail to inspect it full-size.
    pub preview_attachment: Option<PendingImage>,
    /// The user clicked the composer bottom-bar Skill Suggestion pill.
    pub toggle_skill_suggestions: bool,
    /// Screen rect of the rendered Skill Suggestion pill (used to anchor its popover).
    pub skill_suggestions_pill_rect: Option<egui::Rect>,
    /// Immediate built-in command triggered via the universal `/` palette.
    pub slash_command: Option<crate::slash_palette::SlashBuiltinCommand>,
}

fn is_plain_key_press(event: &Event, key: Key) -> bool {
    matches!(
        event,
        Event::Key {
            key: event_key,
            pressed: true,
            repeat: false,
            modifiers,
            ..
        } if *event_key == key && *modifiers == Modifiers::NONE
    )
}

fn consume_plain_key(ui: &Ui, key: Key) -> bool {
    ui.input_mut(|input| {
        let mut consumed = false;
        input.events.retain(|event| {
            if !consumed && is_plain_key_press(event, key) {
                consumed = true;
                false
            } else {
                true
            }
        });
        consumed
    })
}

fn consume_plain_key_allow_repeat(ui: &Ui, key: Key) -> bool {
    ui.input_mut(|input| {
        let mut consumed = false;
        input.events.retain(|event| {
            if !consumed
                && matches!(
                    event,
                    Event::Key {
                        key: event_key,
                        pressed: true,
                        modifiers,
                        ..
                    } if *event_key == key && *modifiers == Modifiers::NONE
                )
            {
                consumed = true;
                false
            } else {
                true
            }
        });
        consumed
    })
}

fn set_text_edit_cursor(ctx: &egui::Context, id: egui::Id, cursor_char: usize) {
    let mut edit_state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    edit_state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::one(
            egui::text::CCursor::new(cursor_char),
        )));
    edit_state.store(ctx, id);
}

/// Renders the composer panel and applies attachment, send, and Stop actions.
///
/// The composer handles plain Enter (send when focused), Shift+Enter (newline via the text
/// edit), and Escape (Stop while work is active). IME preedit/commit events never trigger
/// Enter-to-send. Dropped files and clipboard image paste events attach through the same
/// validation path as the picker; rejected inputs stay inline and never become messages.
pub fn show(
    ui: &mut Ui,
    state: &mut ComposerState,
    env: &ComposerEnvironment,
    services: &mut ComposerServices,
) -> ComposerOutput {
    show_with_footer(ui, state, env, None, services, None)
}

/// Renders the unified blueprint composer card with optional integrated instrument footer.
///
/// `owner` is the session whose composer is being rendered. Background image encodes are
/// matched against it so a paste that finishes after the user switched sessions never lands in
/// the wrong draft.
pub fn show_with_footer(
    ui: &mut Ui,
    state: &mut ComposerState,
    env: &ComposerEnvironment,
    owner: Option<SessionId>,
    services: &mut ComposerServices,
    mut footer: Option<ComposerFooterControls<'_>>,
) -> ComposerOutput {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let mut output = ComposerOutput::default();
    let pending_pastes = services.poll_paste_results(owner, state, env);
    let frame_events: Vec<Event> = ui.input(|input| input.events.clone());
    for event in &frame_events {
        state.observe_ime(event);
    }
    let ime_event_this_frame = frame_events
        .iter()
        .any(|event| matches!(event, Event::Ime(_)));
    let dropped_files = ui.input(|input| input.raw.dropped_files.clone());
    if !dropped_files.is_empty() {
        let _outcome = state.attach_dropped_files(&dropped_files, env);
    }
    let mode = env.primary_mode();
    let gate = env.image_attach_gate();
    let send_enabled = matches!(mode, ComposerMode::Send)
        || (matches!(mode, ComposerMode::Stop)
            && matches!(env.work, WorkState::WaitingForChildren));
    // Allow drafting the next message while work is running; Enter only sends when idle.
    let draft_editable = matches!(mode, ComposerMode::Send | ComposerMode::Stop);
    let context = ui.ctx().clone();
    let text_edit_id = ui.make_persistent_id("harutal-composer-text");
    let focused_before = ui.memory(|m| m.has_focus(text_edit_id));
    let pointer_in_palette = state.slash_palette.last_rect.is_some_and(|rect| {
        let pos = ui.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()));
        pos.is_some_and(|p| rect.contains(p))
            && ui.input(|i| {
                i.pointer.any_pressed() || i.pointer.any_down() || i.pointer.any_released()
            })
    });
    let slash_catalog = footer.as_ref().and_then(|f| f.skills_catalog);
    let can_compact_session = footer.as_ref().is_some_and(|f| f.can_compact_session);
    let mut slash_keyboard_navigated = false;
    let mut slash_consumed_enter = false;
    let mut slash_consumed_escape = false;
    if draft_editable && focused_before && !ime_event_this_frame {
        let pre_cursor_char = egui::TextEdit::load_state(ui.ctx(), text_edit_id)
            .and_then(|s| s.cursor.char_range())
            .map_or_else(|| state.draft().chars().count(), |r| r.primary.index.into());
        if let Some(trigger) =
            crate::slash_palette::detect_slash_trigger(state.draft(), pre_cursor_char)
        {
            let items = crate::slash_palette::build_slash_items(
                slash_catalog,
                can_compact_session,
                trigger.at_draft_start,
            );
            let matches = crate::slash_palette::filter_slash_items(items, &trigger.query);
            state.slash_palette.sync_trigger(&trigger, matches.len());
            if !state.slash_palette.is_dismissed(&trigger) && !matches.is_empty() {
                if consume_plain_key_allow_repeat(ui, Key::ArrowDown) {
                    state.slash_palette.move_down(matches.len());
                    slash_keyboard_navigated = true;
                } else if consume_plain_key_allow_repeat(ui, Key::ArrowUp) {
                    state.slash_palette.move_up(matches.len());
                    slash_keyboard_navigated = true;
                } else if consume_plain_key(ui, Key::Tab) || consume_plain_key(ui, Key::Enter) {
                    let chosen = matches[state.slash_palette.selected_index]
                        .item
                        .action
                        .clone();
                    let (new_cursor, cmd) = crate::slash_palette::apply_slash_selection(
                        state.draft_mut(),
                        &trigger,
                        &chosen,
                    );
                    set_text_edit_cursor(ui.ctx(), text_edit_id, new_cursor);
                    state.slash_palette.clear_active();
                    state.request_focus();
                    if let Some(builtin) = cmd {
                        output.slash_command = Some(builtin);
                    }
                    slash_consumed_enter = true;
                } else if consume_plain_key(ui, Key::Escape) {
                    state.slash_palette.dismissed_slash_char = Some(trigger.slash_char);
                    slash_consumed_escape = true;
                }
            }
        }
    }
    let card_stroke = if focused_before {
        Stroke::new(1.0, theme.accent)
    } else {
        Stroke::new(1.0, theme.border_strong)
    };

    // Staged review-comment / recall chips directly above the composer card.
    if !state.staged_refs.is_empty() {
        let mut remove_ref: Option<usize> = None;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
            for (idx, staged) in state.staged_refs.iter().enumerate() {
                egui::Frame::new()
                    .fill(theme.accent_soft)
                    .stroke(Stroke::new(1.0, theme.accent))
                    .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                    .inner_margin(Margin::symmetric(8, 3))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            ui.label(
                                RichText::new(&staged.label)
                                    .monospace()
                                    .small()
                                    .color(theme.fg),
                            )
                            .on_hover_text(staged.prompt_text.clone());
                            if ui
                                .add(
                                    theme
                                        .quiet_button("×", false)
                                        .with_accessible_label("Remove staged reference")
                                        .min_size(egui::vec2(16.0, 16.0)),
                                )
                                .clicked()
                            {
                                remove_ref = Some(idx);
                            }
                        });
                    });
            }
        });
        if let Some(idx) = remove_ref {
            state.staged_refs.remove(idx);
        }
        ui.add_space(5.0);
    }

    let mut post_has_focus = false;
    let mut post_cursor_char = state.draft().chars().count();
    let card_resp = egui::Frame::new()
        .fill(theme.view_bg)
        .stroke(card_stroke)
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::same(0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;

            // Body section: staged image previews, conditional privacy notice, text area, inline errors.
            egui::Frame::new()
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;

                    if !state.attachments.is_empty() || pending_pastes > 0 {
                        let mut remove_index: Option<usize> = None;
                        let mut preview_attachment: Option<PendingImage> = None;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
                            for (index, attachment) in state.attachments.iter().enumerate() {
                                egui::Frame::new()
                                    .fill(theme.view_alt)
                                    .stroke(Stroke::new(1.0, theme.border))
                                    .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                                    .inner_margin(Margin::symmetric(8, 6))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            match services.preview_state(&context, attachment) {
                                                PreviewState::Ready(texture) => {
                                                    let size = texture.resolution_vec2();
                                                    let max_edge = 44.0_f32;
                                                    let scale = (max_edge / size.x.max(1.0))
                                                        .min(max_edge / size.y.max(1.0))
                                                        .min(1.0);
                                                    let display_size = size * scale;
                                                    let image_response = ui
                                                        .add(
                                                            egui::Image::from_texture(
                                                                egui::load::SizedTexture::new(
                                                                    texture.id(),
                                                                    display_size,
                                                                ),
                                                            )
                                                            .sense(Sense::click())
                                                            .alt_text("Inspect attached image"),
                                                        )
                                                        .on_hover_text(
                                                            "Click to inspect full image",
                                                        )
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        );
                                                    if image_response.clicked() {
                                                        preview_attachment =
                                                            Some(attachment.clone());
                                                    }
                                                }
                                                PreviewState::Pending => {
                                                    ui.label(
                                                        RichText::new("Decoding preview…")
                                                            .small()
                                                            .italics()
                                                            .color(theme.fg_muted),
                                                    );
                                                }
                                                PreviewState::Unavailable => {
                                                    ui.label(
                                                        RichText::new("Preview unavailable")
                                                            .small()
                                                            .italics(),
                                                    );
                                                }
                                            }
                                            ui.vertical(|ui| {
                                                ui.spacing_mut().item_spacing.y = 1.0;
                                                ui.label(
                                                    RichText::new(attachment.display_name())
                                                        .small()
                                                        .strong()
                                                        .color(theme.fg),
                                                );
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0;
                                                    ui.label(
                                                        RichText::new(attachment.size_label())
                                                            .small()
                                                            .color(theme.fg_muted),
                                                    );
                                                    ui.label(
                                                        RichText::new(
                                                            attachment.dimensions_label(),
                                                        )
                                                        .small()
                                                        .monospace()
                                                        .color(theme.fg_muted),
                                                    );
                                                    egui::Frame::new()
                                                        .fill(theme.code_bg)
                                                        .stroke(Stroke::new(1.0, theme.hairline))
                                                        .corner_radius(CornerRadius::same(3))
                                                        .inner_margin(Margin::symmetric(4, 0))
                                                        .show(ui, |ui| {
                                                            ui.label(
                                                                RichText::new(
                                                                    attachment.format_label(),
                                                                )
                                                                .small()
                                                                .monospace()
                                                                .color(theme.fg_muted),
                                                            );
                                                        });
                                                });
                                            });
                                            if ui.add(theme.quiet_button("Remove", false)).clicked()
                                            {
                                                remove_index = Some(index);
                                            }
                                        });
                                    });
                            }
                            for _ in 0..pending_pastes {
                                egui::Frame::new()
                                    .fill(theme.view_alt)
                                    .stroke(Stroke::new(1.0, theme.border))
                                    .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                                    .inner_margin(Margin::symmetric(8, 6))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new("Encoding image…")
                                                .small()
                                                .color(theme.fg_muted),
                                        );
                                    });
                            }
                        });
                        if let Some(index) = remove_index {
                            let _removed = state.remove_attachment(index);
                        }
                        if let Some(attachment) = preview_attachment {
                            output.preview_attachment = Some(attachment);
                        }
                        services.retain_previews(&state.attachments);
                    }

                    if matches!(gate, ImageAttachGate::CapabilityDisabled) {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(IMAGE_INPUT_DISABLED_REASON)
                                    .small()
                                    .color(theme.warn),
                            );
                            if ui.add(theme.quiet_button("Open Settings", false)).clicked() {
                                output.open_settings = true;
                            }
                        });
                    }

                    if env.provider_model_configured && env.effective_input_tokens == 0 {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(NO_INPUT_BUDGET_REASON)
                                    .small()
                                    .color(theme.danger),
                            );
                            if ui
                                .add(theme.quiet_button("Open budget settings", false))
                                .clicked()
                            {
                                output.open_budget_settings = true;
                            }
                        });
                    }

                    let hint = if matches!(mode, ComposerMode::Stop) {
                        "Draft next message… (Esc stops active work)"
                    } else {
                        "Message Harutal… (Enter to send, Shift+Enter for new line)"
                    };
                    // The draft area scrolls once it reaches its cap: an unbounded `TextEdit`
                    // would grow the composer card (and with it the bottom panel) to the full
                    // height of a pasted document and push the timeline out of the window.
                    let draft_max_height = (context.content_rect().height()
                        * DRAFT_MAX_HEIGHT_FRACTION)
                        .clamp(DRAFT_MAX_HEIGHT_FLOOR, DRAFT_MAX_HEIGHT_CEILING);
                    let text_output = ui
                        .add_enabled_ui(draft_editable, |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("harutal-composer-draft")
                                .max_height(draft_max_height)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    egui::TextEdit::multiline(state.draft_mut())
                                        .id(text_edit_id)
                                        .frame(egui::Frame::NONE)
                                        .hint_text(hint)
                                        .desired_width(f32::INFINITY)
                                        .desired_rows(2)
                                        .return_key(egui::KeyboardShortcut::new(
                                            Modifiers::SHIFT,
                                            Key::Enter,
                                        ))
                                        .show(ui)
                                })
                                .inner
                        })
                        .inner;
                    let response = text_output.response;
                    post_cursor_char = text_output
                        .cursor_range
                        .map_or_else(|| state.draft().chars().count(), |r| r.primary.index.into());
                    if send_enabled && state.focus_requested {
                        response.request_focus();
                        state.focus_requested = false;
                    }
                    let has_focus = response.has_focus();
                    post_has_focus = has_focus;

                    if send_enabled && has_focus {
                        for event in &frame_events {
                            if let Event::PasteImage(image) = event {
                                let before = services.pending_count();
                                attach_pasted_image(services, state, env, owner, image, &context);
                                if services.pending_count() > before {
                                    // Repaint so the `Encoding image…` chip appears right away
                                    // instead of only when the worker finishes.
                                    ui.ctx().request_repaint();
                                }
                            }
                        }
                    }

                    if let Some(error) = state.inline_error() {
                        ui.colored_label(theme.danger, format!("{}: {error}", error.code()));
                    }

                    // Handle keyboard Enter / Escape submission right here.
                    match mode {
                        ComposerMode::Send => {
                            let enter_pressed = send_enabled
                                && has_focus
                                && !ime_event_this_frame
                                && !slash_consumed_enter
                                && state.shortcut_action(ComposerKey::Enter, env)
                                    == ComposerKeyAction::Send
                                && consume_plain_key(ui, Key::Enter);
                            // A pasted image still encoding is part of the message the user
                            // just composed, so Enter waits for it instead of sending without.
                            let send_blocked = pending_pastes > 0 || services.has_pending_paste();
                            if enter_pressed
                                && !send_blocked
                                && let Ok(request) = state.submit(env)
                            {
                                output.send = Some(request);
                            }
                        }
                        ComposerMode::Stop => {
                            if matches!(env.work, WorkState::WaitingForChildren) {
                                let enter_pressed = send_enabled
                                    && has_focus
                                    && !ime_event_this_frame
                                    && !slash_consumed_enter
                                    && state.shortcut_action(ComposerKey::Enter, env)
                                        == ComposerKeyAction::Send
                                    && consume_plain_key(ui, Key::Enter);
                                let send_blocked =
                                    pending_pastes > 0 || services.has_pending_paste();
                                if enter_pressed
                                    && !send_blocked
                                    && let Ok(request) = state.submit(env)
                                {
                                    output.send = Some(request);
                                }
                            }
                            let escape_pressed = !slash_consumed_escape
                                && state.shortcut_action(ComposerKey::Escape, env)
                                    == ComposerKeyAction::Stop
                                && consume_plain_key(ui, Key::Escape);
                            if escape_pressed {
                                output.stop = true;
                            }
                        }
                        ComposerMode::Disabled(reason) => {
                            ui.horizontal_wrapped(|ui| match reason {
                                DisabledReason::NoProviderModel => {
                                    ui.label(
                                        RichText::new(NO_PROVIDER_MODEL_REASON)
                                            .small()
                                            .color(theme.warn),
                                    );
                                    if ui.add(theme.quiet_button("Open Settings", false)).clicked()
                                    {
                                        output.open_settings = true;
                                    }
                                }
                                DisabledReason::SessionClosed => {
                                    ui.label(
                                        RichText::new(SESSION_CLOSED_REASON)
                                            .small()
                                            .color(theme.fg_muted),
                                    );
                                }
                            });
                        }
                    }
                });

            // Unified instrument footer bar (recessed `view_alt` with 1 px top hairline).
            let hairline_rect = ui
                .allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover())
                .0;
            ui.painter().line_segment(
                [
                    egui::pos2(hairline_rect.left(), hairline_rect.center().y),
                    egui::pos2(hairline_rect.right(), hairline_rect.center().y),
                ],
                Stroke::new(1.0, theme.hairline),
            );

            egui::Frame::new()
                .fill(theme.view_alt)
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    let footer_w = ui.available_width();
                    ui.set_min_width(footer_w);
                    ui.spacing_mut().button_padding = egui::vec2(7.0, 4.0);
                    let gate_enabled = matches!(gate, ImageAttachGate::Enabled);
                    // A paste that is still encoding is part of the message being composed.
                    let send_blocked = pending_pastes > 0 || services.has_pending_paste();
                    let wide_perm = footer.as_ref().is_some_and(|controls| {
                        controls.permission_mode == PermissionMode::DangerFullAccess
                    });
                    let has_suggestions = footer
                        .as_ref()
                        .is_some_and(|controls| controls.skill_suggestions_count > 0);
                    // Switch cleanly to 2 rows whenever narrow width, `danger-full-access`, or the
                    // Skill Suggestion pill would crowd the right-side model/reasoning/Send controls.
                    let two_row_footer = footer_w < 560.0
                        || (wide_perm && footer_w < 640.0)
                        || (has_suggestions && footer_w < 780.0);

                    if two_row_footer {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                            render_composer_left_controls(
                                ui,
                                &theme,
                                state,
                                env,
                                services,
                                gate,
                                gate_enabled,
                                footer.as_mut(),
                                &mut output,
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if let Some(controls) = footer.as_mut() {
                                render_composer_route_controls(ui, &theme, controls, &mut output);
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    render_composer_primary_button(
                                        ui,
                                        &theme,
                                        mode,
                                        state,
                                        env,
                                        send_blocked,
                                        &mut output,
                                    );
                                },
                            );
                        });
                    } else {
                        // Wide single-row box footer: user-controlled inputs only
                        // (left: attach + access level; right: model + reasoning + Send/Stop).
                        ui.allocate_ui_with_layout(
                            egui::vec2(footer_w, 28.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_min_width(footer_w);
                                ui.spacing_mut().item_spacing.x = 6.0;
                                render_composer_left_controls(
                                    ui,
                                    &theme,
                                    state,
                                    env,
                                    services,
                                    gate,
                                    gate_enabled,
                                    footer.as_mut(),
                                    &mut output,
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        render_composer_primary_button(
                                            ui,
                                            &theme,
                                            mode,
                                            state,
                                            env,
                                            send_blocked,
                                            &mut output,
                                        );
                                        if let Some(controls) = footer.as_mut() {
                                            render_composer_route_controls_rtl(
                                                ui,
                                                &theme,
                                                controls,
                                                &mut output,
                                            );
                                        }
                                    },
                                );
                            },
                        );
                    }
                });
        });

    let keep_palette = draft_editable
        && !ime_event_this_frame
        && !slash_consumed_enter
        && (post_has_focus || pointer_in_palette);
    if keep_palette {
        if let Some(trigger) =
            crate::slash_palette::detect_slash_trigger(state.draft(), post_cursor_char)
        {
            let items = crate::slash_palette::build_slash_items(
                slash_catalog,
                can_compact_session,
                trigger.at_draft_start,
            );
            let matches = crate::slash_palette::filter_slash_items(items, &trigger.query);
            state.slash_palette.sync_trigger(&trigger, matches.len());
            if !state.slash_palette.is_dismissed(&trigger) && !matches.is_empty() {
                if let Some(action) = crate::slash_palette::show_slash_palette(
                    ui.ctx(),
                    &theme,
                    ui.ctx().content_rect(),
                    card_resp.response.rect,
                    &mut state.slash_palette,
                    &trigger.query,
                    &matches,
                    slash_keyboard_navigated,
                ) {
                    let (new_cursor, cmd) = crate::slash_palette::apply_slash_selection(
                        state.draft_mut(),
                        &trigger,
                        &action,
                    );
                    set_text_edit_cursor(ui.ctx(), text_edit_id, new_cursor);
                    state.slash_palette.clear_active();
                    state.request_focus();
                    if let Some(builtin) = cmd {
                        output.slash_command = Some(builtin);
                    }
                }
            } else {
                state.slash_palette.last_rect = None;
                state.slash_palette.pointer_interacting = false;
            }
        } else {
            state.slash_palette.clear_active();
        }
    } else if !post_has_focus {
        state.slash_palette.clear_active();
    }

    output
}

#[expect(
    clippy::too_many_arguments,
    reason = "Shared left-controls helper avoids duplicating attach and access-level controls between wide and narrow layouts."
)]
fn render_composer_left_controls(
    ui: &mut Ui,
    theme: &HarutalTheme,
    state: &mut ComposerState,
    env: &ComposerEnvironment,
    services: &mut ComposerServices,
    gate: ImageAttachGate,
    gate_enabled: bool,
    footer: Option<&mut ComposerFooterControls<'_>>,
    output: &mut ComposerOutput,
) {
    let attach = ui
        .add_enabled(
            gate_enabled,
            theme
                .quiet_button("Attach images", false)
                .icon_only(icon::PAPERCLIP)
                .with_accessible_label("Attach images")
                .min_size(egui::vec2(26.0, 26.0)),
        )
        .on_hover_text("Attach images (or drop / paste)");
    if attach.clicked() {
        let _outcome = state.attach_from_picker(services.picker.as_mut(), env);
    }
    if !gate_enabled && let Some(reason) = gate.reason() {
        let _tooltip = attach.on_disabled_hover_text(reason);
    }

    if let Some(controls) = footer {
        let selected = controls.permission_mode;
        let combo_resp = egui::ComboBox::from_id_salt("harutal_composer_perm")
            .selected_text(permission_label(selected))
            .show_ui(ui, |ui| {
                for candidate in [
                    PermissionMode::ReadOnly,
                    PermissionMode::WorkspaceWrite,
                    PermissionMode::DangerFullAccess,
                ] {
                    let option =
                        ui.selectable_label(selected == candidate, permission_label(candidate));
                    // The danger explanation belongs to picking a mode: hovering the closed
                    // selector only states the current mode, so the card never pops up while
                    // the user is working.
                    if candidate == PermissionMode::DangerFullAccess
                        && let Some(tips) = controls.tooltips.as_deref_mut()
                    {
                        tips.register_trigger_beside(&option, TipId::DangerMode);
                    }
                    if option.clicked() {
                        output.permission_change = Some(candidate);
                    }
                }
            })
            .response;
        combo_resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::ComboBox,
                true,
                format!("Permission: {}", permission_label(selected)),
            )
        });
        if let Some(tips) = controls.tooltips.as_deref_mut()
            && combo_resp.clicked()
        {
            tips.close_all();
        }
        if controls.skill_suggestions_count > 0 {
            let count = controls.skill_suggestions_count;
            let pill_label = if count == 1 {
                "1 skill suggestion".to_owned()
            } else {
                format!("{count} skill suggestions")
            };
            let pill_resp = ui
                .add(
                    theme
                        .quiet_button(pill_label, controls.skill_suggestions_open)
                        .with_icon(icon::SPARKLE)
                        .with_accessible_label("Skill suggestions")
                        .min_size(egui::vec2(0.0, 24.0)),
                )
                .on_hover_text(if count == 1 {
                    "Review pending skill suggestion"
                } else {
                    "Review pending skill suggestions"
                });
            output.skill_suggestions_pill_rect = Some(pill_resp.rect);
            if pill_resp.clicked() {
                output.toggle_skill_suggestions = true;
            }
        }
    }
}

/// Renders the inline model and reasoning level selectors left-to-right (narrow stacked row).
fn render_composer_route_controls(
    ui: &mut Ui,
    theme: &HarutalTheme,
    controls: &mut ComposerFooterControls<'_>,
    output: &mut ComposerOutput,
) {
    render_composer_model_combo(ui, theme, controls, output);
    render_composer_reasoning_combo(ui, controls, output);
}

/// Renders the inline model and reasoning level selectors inside a right-to-left row so they
/// appear left-to-right as `[model ▾] [reasoning ▾] [Send]` flush against the primary button.
fn render_composer_route_controls_rtl(
    ui: &mut Ui,
    theme: &HarutalTheme,
    controls: &mut ComposerFooterControls<'_>,
    output: &mut ComposerOutput,
) {
    render_composer_reasoning_combo(ui, controls, output);
    render_composer_model_combo(ui, theme, controls, output);
}

fn render_composer_model_combo(
    ui: &mut Ui,
    theme: &HarutalTheme,
    controls: &mut ComposerFooterControls<'_>,
    output: &mut ComposerOutput,
) {
    let display_text = controls
        .active_model
        .and_then(|model| {
            controls
                .model_options
                .iter()
                .find(|option| {
                    option.model == *model
                        && controls
                            .active_provider
                            .is_none_or(|provider| option.provider == *provider)
                })
                .map(|option| option.display_name.clone())
        })
        .or_else(|| {
            controls
                .active_model
                .map(|model| short_model_name(model.as_ref()))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Select model".to_owned());
    let multi_provider = {
        let mut distinct = BTreeSet::new();
        for option in controls.model_options {
            distinct.insert(option.provider.as_ref());
        }
        distinct.len() > 1
    };
    let text_w = ui
        .painter()
        .layout_no_wrap(
            display_text.clone(),
            egui::FontId::monospace(theme.meta_px()),
            theme.fg,
        )
        .size()
        .x;
    let upper_w = ui.available_width().clamp(96.0, 250.0);
    let combo_w = (text_w + 34.0).clamp(96.0, upper_w);
    let model_options = controls.model_options;
    let active_provider = controls.active_provider;
    let active_model = controls.active_model;
    let mut tips = controls.tooltips.as_deref_mut();
    let combo_resp = egui::ComboBox::from_id_salt("harutal_composer_model")
        .width(combo_w)
        .truncate()
        .selected_text(RichText::new(&display_text).monospace().small())
        .show_ui(ui, |ui| {
            if model_options.is_empty() {
                ui.label(
                    RichText::new("No models configured yet.")
                        .small()
                        .color(theme.fg_muted),
                );
            } else {
                for option in model_options {
                    let is_selected = active_provider == Some(&option.provider)
                        && active_model == Some(&option.model);
                    let label = if multi_provider {
                        format!("{} / {}", option.provider_name, option.display_name)
                    } else {
                        option.display_name.clone()
                    };
                    let option_resp =
                        ui.selectable_label(is_selected, RichText::new(label).monospace().small());
                    // The picker itself has no hover card; the ResponseState explanation opens
                    // beside the hovered option so it never covers the menu being picked from.
                    if let Some(tips) = tips.as_deref_mut() {
                        tips.register_trigger_beside(&option_resp, TipId::ResponseState);
                    }
                    if option_resp.clicked() && !is_selected {
                        if let Some(tips) = tips.as_deref_mut() {
                            tips.close_all();
                        }
                        output.model_change = Some((option.provider.clone(), option.model.clone()));
                    }
                }
            }
            ui.separator();
            if ui
                .selectable_label(false, RichText::new("Configure models…").small())
                .clicked()
            {
                output.open_models_settings = true;
            }
        })
        .response;
    let a11y_model = match (active_provider, active_model) {
        (Some(provider), Some(model)) => format!("Model: {provider} / {model}"),
        (_, Some(model)) => format!("Model: {model}"),
        _ => "Model: none selected".to_owned(),
    };
    combo_resp.widget_info(move || {
        egui::WidgetInfo::labeled(egui::Role::ComboBox, true, a11y_model.clone())
    });
    if combo_resp.clicked()
        && let Some(tips) = tips
    {
        tips.close_all();
    }
}

fn render_composer_reasoning_combo(
    ui: &mut Ui,
    controls: &ComposerFooterControls<'_>,
    output: &mut ComposerOutput,
) {
    if controls.reasoning_levels.is_empty() {
        return;
    }
    let selected = controls.active_reasoning;
    let selected_label = selected.map_or("default", ReasoningLevel::as_ref);
    let text_w = ui
        .painter()
        .layout_no_wrap(
            selected_label.to_owned(),
            egui::FontId::proportional(11.5),
            ui.visuals().text_color(),
        )
        .size()
        .x;
    let combo_w = (text_w + 32.0).clamp(64.0, 110.0);
    let combo_resp = egui::ComboBox::from_id_salt("harutal_composer_reasoning")
        .width(combo_w)
        .selected_text(RichText::new(selected_label).small())
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(selected.is_none(), "(model default)")
                .clicked()
                && selected.is_some()
            {
                output.reasoning_change = Some(None);
            }
            for level in controls.reasoning_levels {
                let is_selected = selected == Some(level);
                if ui.selectable_label(is_selected, level.as_ref()).clicked() && !is_selected {
                    output.reasoning_change = Some(Some(level.clone()));
                }
            }
        })
        .response;
    combo_resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::ComboBox,
            true,
            format!("Reasoning: {selected_label}"),
        )
    });
}

fn short_model_name(wire_id: &str) -> &str {
    harutal_config::schema::short_model_id(wire_id)
}

fn render_composer_primary_button(
    ui: &mut Ui,
    theme: &HarutalTheme,
    mode: ComposerMode,
    state: &mut ComposerState,
    env: &ComposerEnvironment,
    send_blocked: bool,
    output: &mut ComposerOutput,
) {
    match mode {
        ComposerMode::Send => {
            let can_send = state.has_content() && !send_blocked;
            let btn = if can_send {
                theme.primary_button("Send")
            } else {
                theme.disabled_primary_button("Send")
            }
            .with_vector_icon(VectorIcon::Send);
            let send_clicked = ui
                .add_enabled(can_send, btn.min_size(egui::vec2(84.0, 26.0)))
                .clicked();
            if send_clicked
                && output.send.is_none()
                && let Ok(request) = state.submit(env)
            {
                output.send = Some(request);
            }
        }
        ComposerMode::Stop => {
            let stop_clicked = ui
                .add(
                    theme
                        .danger_button("Stop")
                        .with_icon(icon::STOP)
                        .min_size(egui::vec2(88.0, 26.0)),
                )
                .clicked();
            if stop_clicked {
                output.stop = true;
            }
        }
        ComposerMode::Disabled(_) => {
            let _disabled_send = ui.add_enabled(
                false,
                theme
                    .disabled_primary_button("Send")
                    .with_vector_icon(VectorIcon::Send)
                    .min_size(egui::vec2(84.0, 26.0)),
            );
        }
    }
}

fn permission_label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::WorkspaceWrite => "workspace-write",
        PermissionMode::DangerFullAccess => "danger-full-access",
    }
}

#[cfg(test)]
mod tests;
