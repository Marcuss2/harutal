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

use egui::{
    ColorImage, Context, CornerRadius, Event, ImeEvent, Key, Margin, Modifiers, RichText, Sense,
    Stroke, Ui,
};
use egui_phosphor::regular as icon;
use harutal_agent::{SessionStatus, UserImageAttachment};
use harutal_config::schema::LimitsConfig;
use harutal_core::content::ImageMediaType;
use harutal_core::error::ImageError;
use harutal_core::ids::Sha256Digest;
use harutal_core::policy::PermissionMode;
use harutal_store::blobs::{BlobLimits, DEFAULT_MAX_PIXELS, ImageMetadata, validate_image};

use crate::context_meter::{
    ContextMeterAction, ContextMeterModel, ContextMeterState, show_compact_context_meter,
};
use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, VectorIcon};
use crate::paradox_tooltip::{ParadoxTooltipState, TipId};

/// Maximum decoded allocation for an inline composer thumbnail preview.
const PREVIEW_MAX_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum edge length of a composer preview thumbnail in pixels.
pub const PREVIEW_MAX_EDGE: u32 = 256;
/// Maximum characters of an untrusted attachment name shown in the composer.
const MAX_DISPLAY_NAME_CHARS: usize = 64;

/// Notice shown when images can be attached: images leave the device when sent.
pub const PROVIDER_IMAGE_NOTICE: &str = "Attached images are sent to the configured provider when you send the message; they leave this device.";
/// Warning shown with image attachments about secrets in screenshots.
pub const SCREENSHOT_SECRET_WARNING: &str =
    "Avoid including secrets (API keys, tokens, passwords, personal data) in screenshots.";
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

/// A composer validation or state error shown inline; rejected input is never sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerError {
    /// A typed image validation error from `harutal-core`.
    Image(ImageError),
    /// The active model has `image_input = false`; enable it in Settings.
    CapabilityUnsupported,
    /// A picked, dropped, or pasted image could not be read or encoded.
    Unreadable(String),
    /// The clipboard contained no image.
    NoClipboardImage,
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
            Self::NoClipboardImage => "NO_CLIPBOARD_IMAGE",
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
            Self::Image(_)
                | Self::CapabilityUnsupported
                | Self::Unreadable(_)
                | Self::NoClipboardImage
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
            Self::NoClipboardImage => {
                formatter.write_str("the clipboard does not contain an image")
            }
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
}

impl PendingImage {
    fn new(name: Option<String>, bytes: Vec<u8>, metadata: ImageMetadata) -> Self {
        Self {
            name,
            bytes,
            metadata,
        }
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
    let buffer = image::RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| invalid_image("image dimensions do not match the RGBA buffer"))?;
    let mut cursor = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(buffer)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .map_err(|error| {
            ComposerError::Unreadable(format!("could not encode image as PNG: {error}"))
        })?;
    Ok(cursor.into_inner())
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

/// Picks local image files chosen by the user.
pub trait ImagePicker {
    /// Opens the native picker and returns selected paths; empty when cancelled.
    fn pick_images(&mut self) -> Vec<PathBuf>;
}

/// Native file picker backed by `rfd` with PNG/JPEG/WebP filters.
#[derive(Debug, Clone, Copy, Default)]
pub struct RfdImagePicker;

impl ImagePicker for RfdImagePicker {
    fn pick_images(&mut self) -> Vec<PathBuf> {
        rfd::FileDialog::new()
            .add_filter("Images (PNG, JPEG, WebP)", &["png", "jpg", "jpeg", "webp"])
            .pick_files()
            .unwrap_or_default()
    }
}

/// Image content read from the system clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardImage {
    /// Encoded PNG/JPEG/WebP bytes.
    Encoded(Vec<u8>),
    /// Raw unmultiplied RGBA pixels (as supplied by `arboard`).
    Rgba {
        /// Image width in pixels.
        width: usize,
        /// Image height in pixels.
        height: usize,
        /// Row-major RGBA bytes.
        bytes: Vec<u8>,
    },
}

/// Reads image content from the system clipboard.
pub trait ImageClipboard {
    /// Reads one image from the clipboard; `Ok(None)` when no image is available.
    ///
    /// # Errors
    ///
    /// Returns [`ComposerError::Unreadable`] when the clipboard cannot be accessed.
    fn read_image(&mut self) -> Result<Option<ClipboardImage>, ComposerError>;
}

/// System clipboard backed by `arboard` image data.
#[derive(Debug, Clone, Copy, Default)]
pub struct ArboardImageClipboard;

impl ImageClipboard for ArboardImageClipboard {
    fn read_image(&mut self) -> Result<Option<ClipboardImage>, ComposerError> {
        let mut clipboard = arboard::Clipboard::new().map_err(|error| {
            ComposerError::Unreadable(format!("clipboard unavailable: {error}"))
        })?;
        match clipboard.get_image() {
            Ok(image) => Ok(Some(ClipboardImage::Rgba {
                width: image.width,
                height: image.height,
                bytes: image.bytes.into_owned(),
            })),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(error) => Err(ComposerError::Unreadable(format!(
                "clipboard read failed: {error}"
            ))),
        }
    }
}

fn clipboard_content_to_encoded(
    content: ClipboardImage,
    limits: ComposerImageLimits,
) -> Result<Vec<u8>, ComposerError> {
    match content {
        ClipboardImage::Encoded(bytes) => Ok(bytes),
        ClipboardImage::Rgba {
            width,
            height,
            bytes,
        } => {
            let width = u32::try_from(width).map_err(|_conversion_error| {
                invalid_image("clipboard image width does not fit in 32 bits")
            })?;
            let height = u32::try_from(height).map_err(|_conversion_error| {
                invalid_image("clipboard image height does not fit in 32 bits")
            })?;
            check_pixel_limit(width, height, limits.max_pixels)?;
            encode_rgba_to_png(width, height, &bytes)
        }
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
}

/// Mutable composer state: draft text, pending images, inline error, and IME state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComposerState {
    draft: String,
    attachments: Vec<PendingImage>,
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

    /// Returns `true` when there is sendable text or at least one image.
    #[must_use]
    pub fn has_content(&self) -> bool {
        !self.draft.trim().is_empty() || !self.attachments.is_empty()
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
                if matches!(env.primary_mode(), ComposerMode::Send) {
                    ComposerKeyAction::InsertNewline
                } else {
                    ComposerKeyAction::None
                }
            }
            ComposerKey::Enter => {
                if self.ime_composing {
                    return ComposerKeyAction::None;
                }
                if matches!(env.primary_mode(), ComposerMode::Send) {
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

    /// Reads one image from the injected clipboard and attaches it.
    ///
    /// # Errors
    ///
    /// Returns the first validation error and stores it as the inline error.
    pub fn attach_from_clipboard(
        &mut self,
        clipboard: &mut dyn ImageClipboard,
        env: &ComposerEnvironment,
    ) -> Result<(), ComposerError> {
        if let Err(error) = ensure_can_attach(env) {
            self.record_error(&error);
            return Err(error);
        }
        let content = match clipboard.read_image() {
            Ok(Some(content)) => content,
            Ok(None) => {
                let error = ComposerError::NoClipboardImage;
                self.record_error(&error);
                return Err(error);
            }
            Err(error) => {
                self.record_error(&error);
                return Err(error);
            }
        };
        let bytes = match clipboard_content_to_encoded(content, env.limits) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.record_error(&error);
                return Err(error);
            }
        };
        let candidate = LocalImageCandidate::from_encoded(None, bytes);
        self.attach_candidates(vec![candidate], env)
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

    /// Re-validates capability, image count, per-image limits, and total bytes, then returns
    /// the message payload and clears the composer on success.
    ///
    /// # Errors
    ///
    /// Returns a typed error; validation errors are stored inline and the draft, attachments,
    /// and inline error are left untouched for rejected input.
    pub fn submit(&mut self, env: &ComposerEnvironment) -> Result<SendRequest, ComposerError> {
        match env.primary_mode() {
            ComposerMode::Stop => return Err(ComposerError::Busy),
            ComposerMode::Disabled(DisabledReason::NoProviderModel) => {
                return Err(ComposerError::NoProviderModel);
            }
            ComposerMode::Disabled(DisabledReason::SessionClosed) => {
                return Err(ComposerError::SessionClosed);
            }
            ComposerMode::Send => {}
        }
        if !self.has_content() {
            return Err(ComposerError::Empty);
        }
        if let Err(error) = validate_for_send(&self.attachments, env) {
            self.record_error(&error);
            return Err(error);
        }
        let request = SendRequest {
            text: self.draft.clone(),
            images: self
                .attachments
                .iter()
                .map(PendingImage::to_attachment)
                .collect(),
        };
        self.draft.clear();
        self.attachments.clear();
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

/// Injected OS services and cached preview textures for the composer panel.
pub struct ComposerServices {
    picker: Box<dyn ImagePicker>,
    clipboard: Box<dyn ImageClipboard>,
    previews: BTreeMap<Sha256Digest, egui::TextureHandle>,
    preview_failures: BTreeSet<Sha256Digest>,
}

impl ComposerServices {
    /// Builds services with an injected picker and clipboard.
    #[must_use]
    pub fn new(picker: Box<dyn ImagePicker>, clipboard: Box<dyn ImageClipboard>) -> Self {
        Self {
            picker,
            clipboard,
            previews: BTreeMap::new(),
            preview_failures: BTreeSet::new(),
        }
    }

    /// Builds the native `rfd` picker and `arboard` clipboard services.
    #[must_use]
    pub fn native() -> Self {
        Self::new(Box::new(RfdImagePicker), Box::new(ArboardImageClipboard))
    }

    fn preview_texture(
        &mut self,
        context: &Context,
        attachment: &PendingImage,
    ) -> Option<egui::TextureHandle> {
        let digest = Sha256Digest::from_bytes(&attachment.bytes);
        if let Some(texture) = self.previews.get(&digest) {
            return Some(texture.clone());
        }
        if self.preview_failures.contains(&digest) {
            return None;
        }
        let Some(preview) = decode_preview(&attachment.bytes) else {
            self.preview_failures.insert(digest);
            return None;
        };
        let texture = context.load_texture(
            format!("harutal-composer-preview-{digest}"),
            preview,
            egui::TextureOptions::LINEAR,
        );
        self.previews.insert(digest, texture.clone());
        Some(texture)
    }

    fn retain_previews(&mut self, attachments: &[PendingImage]) {
        let live: BTreeSet<Sha256Digest> = attachments
            .iter()
            .map(|attachment| Sha256Digest::from_bytes(&attachment.bytes))
            .collect();
        self.previews.retain(|digest, _| live.contains(digest));
        self.preview_failures.retain(|digest| live.contains(digest));
    }
}

/// Optional integrated footer instrument controls rendered inside the unified composer card.
pub struct ComposerFooterControls<'a> {
    /// Active session permission mode.
    pub permission_mode: PermissionMode,
    /// Persistent context meter popover state.
    pub meter_state: &'a mut ContextMeterState,
    /// Exact context meter model for the active session, when available.
    pub meter_model: Option<&'a ContextMeterModel>,
    /// Compact active model/reasoning summary.
    pub model_label: &'a str,
    /// Paradox nested tooltip controller.
    pub tooltips: Option<&'a mut ParadoxTooltipState>,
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
    /// The user selected a different permission mode from the composer footer.
    pub permission_change: Option<PermissionMode>,
    /// Action emitted by the integrated context meter popover.
    pub meter_action: Option<ContextMeterAction>,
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
    show_with_footer(ui, state, env, services, None)
}

/// Renders the unified blueprint composer card with optional integrated instrument footer.
pub fn show_with_footer(
    ui: &mut Ui,
    state: &mut ComposerState,
    env: &ComposerEnvironment,
    services: &mut ComposerServices,
    mut footer: Option<ComposerFooterControls<'_>>,
) -> ComposerOutput {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let mut output = ComposerOutput::default();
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
    let send_enabled = matches!(mode, ComposerMode::Send);
    // Allow drafting the next message while work is running; Enter only sends when idle.
    let draft_editable = matches!(mode, ComposerMode::Send | ComposerMode::Stop);
    let context = ui.ctx().clone();
    let text_edit_id = ui.make_persistent_id("harutal-composer-text");
    let focused_before = ui.memory(|m| m.has_focus(text_edit_id));
    let card_stroke = if focused_before {
        Stroke::new(1.0, theme.accent)
    } else {
        Stroke::new(1.0, theme.border_strong)
    };

    egui::Frame::new()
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

                    if !state.attachments.is_empty() {
                        let mut remove_index: Option<usize> = None;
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
                                            if let Some(texture) =
                                                services.preview_texture(&context, attachment)
                                            {
                                                let size = texture.resolution_vec2();
                                                let max_edge = 44.0_f32;
                                                let scale = (max_edge / size.x.max(1.0))
                                                    .min(max_edge / size.y.max(1.0))
                                                    .min(1.0);
                                                let display_size = size * scale;
                                                ui.add(egui::Image::from_texture(
                                                    egui::load::SizedTexture::new(
                                                        texture.id(),
                                                        display_size,
                                                    ),
                                                ));
                                            } else {
                                                ui.label(
                                                    RichText::new("Preview unavailable")
                                                        .small()
                                                        .italics(),
                                                );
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
                                            if ui
                                                .add(theme.quiet_button("Remove", false))
                                                .clicked()
                                            {
                                                remove_index = Some(index);
                                            }
                                        });
                                    });
                            }
                        });
                        if let Some(index) = remove_index {
                            let _removed = state.remove_attachment(index);
                        }
                        services.retain_previews(&state.attachments);

                        // Conditional privacy strip: shown ONLY while at least one image is staged.
                        if !state.attachments.is_empty() {
                            egui::Frame::new()
                                .fill(theme.warn_soft)
                                .stroke(Stroke::new(1.0, theme.warn_border))
                                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                                .inner_margin(Margin::symmetric(8, 5))
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!(
                                                "{PROVIDER_IMAGE_NOTICE} {SCREENSHOT_SECRET_WARNING}"
                                            ))
                                            .small()
                                            .color(theme.warn),
                                        )
                                        .wrap(),
                                    );
                                });
                        }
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

                    let hint = if matches!(mode, ComposerMode::Stop) {
                        "Draft next message… (Esc stops active work)"
                    } else {
                        "Message Harutal… (Enter to send, Shift+Enter for new line)"
                    };
                    let response = ui
                        .add_enabled_ui(draft_editable, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(state.draft_mut())
                                    .id(text_edit_id)
                                    .frame(egui::Frame::NONE)
                                    .hint_text(hint)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(2)
                                    .return_key(egui::KeyboardShortcut::new(
                                        Modifiers::SHIFT,
                                        Key::Enter,
                                    )),
                            )
                        })
                        .inner;
                    if send_enabled && state.focus_requested {
                        response.request_focus();
                        state.focus_requested = false;
                    }
                    let has_focus = response.has_focus();

                    if send_enabled && has_focus {
                        for event in &frame_events {
                            if let Event::PasteImage(image) = event {
                                let _outcome = state.attach_paste_image(image, env);
                            }
                        }
                    }

                    if let Some(error) = state.inline_error() {
                        ui.colored_label(
                            theme.danger,
                            format!("{}: {error}", error.code()),
                        );
                    }

                    // Handle keyboard Enter / Escape submission right here.
                    match mode {
                        ComposerMode::Send => {
                            let enter_pressed = send_enabled
                                && has_focus
                                && !ime_event_this_frame
                                && state.shortcut_action(ComposerKey::Enter, env)
                                    == ComposerKeyAction::Send
                                && consume_plain_key(ui, Key::Enter);
                            if enter_pressed && let Ok(request) = state.submit(env) {
                                output.send = Some(request);
                            }
                        }
                        ComposerMode::Stop => {
                            let escape_pressed = state.shortcut_action(ComposerKey::Escape, env)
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
                                    if ui
                                        .add(theme.quiet_button("Open Settings", false))
                                        .clicked()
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
            let hairline_rect =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover()).0;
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
                    let wide_perm = footer.as_ref().is_some_and(|controls| {
                        controls.permission_mode == PermissionMode::DangerFullAccess
                    });
                    // Switch cleanly to 2 rows whenever left controls (especially
                    // `danger-full-access`) would crowd the right-aligned Send/Stop button.
                    let two_row_footer = footer_w < 580.0 || (wide_perm && footer_w < 680.0);

                    if two_row_footer {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                            render_composer_attach_and_controls(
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
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let btn_reserve = 104.0_f32;
                            if let Some(controls) = footer.as_mut()
                                && !controls.model_label.is_empty()
                            {
                                let max_label_w = (ui.available_width() - btn_reserve).max(40.0);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(max_label_w, 26.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        let model_resp = ui.add(
                                            egui::Label::new(
                                                RichText::new(controls.model_label)
                                                    .monospace()
                                                    .small()
                                                    .color(theme.fg_muted),
                                            )
                                            .sense(Sense::hover())
                                            .truncate(),
                                        );
                                        if let Some(tips) = controls.tooltips.as_deref_mut() {
                                            tips.register_trigger(
                                                &model_resp,
                                                TipId::ResponseState,
                                            );
                                        }
                                    },
                                );
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                render_composer_primary_button(
                                    ui,
                                    &theme,
                                    mode,
                                    state,
                                    env,
                                    &mut output,
                                );
                            });
                        });
                    } else {
                        // Wide single-row footer: left controls bounded strictly inside `left_w`
                        // so they can never collide with the dedicated right Send/Stop slot.
                        let btn_slot_w = 100.0_f32;
                        let left_w = (footer_w - btn_slot_w - 8.0).max(120.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.allocate_ui_with_layout(
                                egui::vec2(left_w, 26.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_max_width(left_w);
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    render_composer_attach_and_controls(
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
                                    if let Some(controls) = footer.as_mut()
                                        && !controls.model_label.is_empty()
                                        && ui.available_width() > 56.0
                                    {
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let model_resp = ui.add(
                                                    egui::Label::new(
                                                        RichText::new(controls.model_label)
                                                            .monospace()
                                                            .small()
                                                            .color(theme.fg_muted),
                                                    )
                                                    .sense(Sense::hover())
                                                    .truncate(),
                                                );
                                                if let Some(tips) = controls.tooltips.as_deref_mut()
                                                {
                                                    tips.register_trigger(
                                                        &model_resp,
                                                        TipId::ResponseState,
                                                    );
                                                }
                                            },
                                        );
                                    }
                                },
                            );

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                render_composer_primary_button(
                                    ui,
                                    &theme,
                                    mode,
                                    state,
                                    env,
                                    &mut output,
                                );
                            });
                        });
                    }
                });
        });

    output
}

#[expect(
    clippy::too_many_arguments,
    reason = "Shared footer helper avoids duplicating attach, permission, and meter controls between wide and narrow composer layouts."
)]
fn render_composer_attach_and_controls(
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
    let attach = ui.add_enabled(
        gate_enabled,
        theme
            .quiet_button("Attach images", false)
            .with_icon(icon::PAPERCLIP),
    );
    if attach.clicked() {
        let _outcome = state.attach_from_picker(services.picker.as_mut(), env);
    }
    if !gate_enabled && let Some(reason) = gate.reason() {
        let _tooltip = attach.on_disabled_hover_text(reason);
    }

    let paste = ui.add_enabled(
        gate_enabled,
        theme
            .quiet_button("Paste image", false)
            .with_icon(icon::CLIPBOARD),
    );
    if paste.clicked() {
        let _outcome = state.attach_from_clipboard(services.clipboard.as_mut(), env);
    }
    if !gate_enabled && let Some(reason) = gate.reason() {
        let _tooltip = paste.on_disabled_hover_text(reason);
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
                    if ui
                        .selectable_label(selected == candidate, permission_label(candidate))
                        .clicked()
                    {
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
        if let Some(tips) = controls.tooltips.as_deref_mut() {
            if combo_resp.clicked() {
                tips.close_all();
            } else if selected == PermissionMode::DangerFullAccess {
                tips.register_trigger(&combo_resp, TipId::DangerMode);
            }
        }

        if let Some(model) = controls.meter_model
            && let Some(action) = show_compact_context_meter(
                ui,
                controls.meter_state,
                model,
                controls.tooltips.as_deref_mut(),
            )
        {
            output.meter_action = Some(action);
        }
    }
}

fn render_composer_primary_button(
    ui: &mut Ui,
    theme: &HarutalTheme,
    mode: ComposerMode,
    state: &mut ComposerState,
    env: &ComposerEnvironment,
    output: &mut ComposerOutput,
) {
    match mode {
        ComposerMode::Send => {
            let can_send = state.has_content();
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
mod tests {
    use std::cell::Cell;
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;

    use super::*;

    fn encoded_png(width: u32, height: u32) -> Vec<u8> {
        let buffer = image::RgbaImage::from_pixel(width, height, image::Rgba([255, 0, 0, 255]));
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(buffer)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(b"IDAT-PAYLOAD");
        bytes
    }

    fn jpeg_header(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.push(0x03);
        bytes.extend_from_slice(&[0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        bytes
    }

    fn webp_header(width: u16, height: u16) -> Vec<u8> {
        let mut data = vec![0x00, 0x00, 0x00, 0x9D, 0x01, 0x2A];
        data.extend_from_slice(&width.to_le_bytes());
        data.extend_from_slice(&height.to_le_bytes());
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        let riff_size = 4 + 8 + u32::try_from(data.len()).unwrap();
        bytes.extend_from_slice(&riff_size.to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(b"VP8 ");
        bytes.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
        bytes.extend_from_slice(&data);
        bytes
    }

    fn default_limits() -> ComposerImageLimits {
        ComposerImageLimits::from(&LimitsConfig::default())
    }

    fn env() -> ComposerEnvironment {
        ComposerEnvironment {
            provider_model_configured: true,
            image_input: true,
            limits: default_limits(),
            work: WorkState::Idle,
        }
    }

    fn env_with(limits: ComposerImageLimits) -> ComposerEnvironment {
        ComposerEnvironment { limits, ..env() }
    }

    fn temp_file(bytes: &[u8], name: &str) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        (temp, path)
    }

    fn candidate(bytes: Vec<u8>, name: &str) -> LocalImageCandidate {
        LocalImageCandidate::from_encoded(Some(name.to_owned()), bytes)
    }

    struct FakePicker {
        paths: Vec<PathBuf>,
        calls: Rc<Cell<usize>>,
    }

    impl ImagePicker for FakePicker {
        fn pick_images(&mut self) -> Vec<PathBuf> {
            self.calls.set(self.calls.get() + 1);
            std::mem::take(&mut self.paths)
        }
    }

    struct FakeClipboard {
        response: Result<Option<ClipboardImage>, ComposerError>,
        calls: Rc<Cell<usize>>,
    }

    impl ImageClipboard for FakeClipboard {
        fn read_image(&mut self) -> Result<Option<ClipboardImage>, ComposerError> {
            self.calls.set(self.calls.get() + 1);
            self.response.clone()
        }
    }

    #[derive(Debug)]
    struct FakeDroppedFile {
        path: PathBuf,
        bytes_called: Arc<AtomicBool>,
    }

    impl egui::DroppedFile for FakeDroppedFile {
        fn path(&self) -> &Path {
            &self.path
        }

        fn bytes(&self) -> Result<Vec<u8>, String> {
            self.bytes_called.store(true, Ordering::SeqCst);
            Err("dropped file bytes() must not be called".to_owned())
        }
    }

    fn test_services() -> ComposerServices {
        ComposerServices::new(
            Box::new(FakePicker {
                paths: Vec::new(),
                calls: Rc::new(Cell::new(0)),
            }),
            Box::new(FakeClipboard {
                response: Ok(None),
                calls: Rc::new(Cell::new(0)),
            }),
        )
    }

    fn harness(app: TestApp) -> Harness<'static, TestApp> {
        let harness = Harness::builder().allow_missing_glyphs().build_ui_state(
            |ui, state: &mut TestApp| {
                let output = show(ui, &mut state.composer, &state.env, &mut state.services);
                state.outputs.push(output);
            },
            app,
        );
        crate::app::install_system_fonts(&harness.ctx);
        harness
    }

    fn last_send(state: &TestApp) -> Option<SendRequest> {
        state
            .outputs
            .iter()
            .rev()
            .find_map(|output| output.send.clone())
    }

    fn last_stop(state: &TestApp) -> bool {
        state.outputs.iter().any(|output| output.stop)
    }

    fn last_open_settings(state: &TestApp) -> bool {
        state.outputs.iter().any(|output| output.open_settings)
    }

    struct TestApp {
        composer: ComposerState,
        env: ComposerEnvironment,
        services: ComposerServices,
        outputs: Vec<ComposerOutput>,
    }

    impl TestApp {
        fn new(composer: ComposerState, env: ComposerEnvironment) -> Self {
            Self {
                composer,
                env,
                services: test_services(),
                outputs: Vec::new(),
            }
        }
    }

    #[test]
    fn limits_map_from_config_with_fixed_pixel_cap() {
        let config = LimitsConfig {
            max_image_bytes: 123,
            max_images_per_message: 2,
            max_message_image_bytes: 456,
            ..LimitsConfig::default()
        };
        let limits = ComposerImageLimits::from(&config);
        assert_eq!(limits.max_image_bytes, 123);
        assert_eq!(limits.max_images_per_message, 2);
        assert_eq!(limits.max_message_image_bytes, 456);
        assert_eq!(limits.max_pixels, DEFAULT_MAX_PIXELS);
        assert_eq!(limits.max_images(), 2);
        let blob_limits = limits.blob_limits();
        assert_eq!(blob_limits.max_image_bytes, 123);
        assert_eq!(blob_limits.max_pixels, DEFAULT_MAX_PIXELS);
    }

    #[test]
    fn byte_size_labels_are_human_readable() {
        assert_eq!(format_byte_size(0), "0 B");
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(1024), "1.0 KiB");
        assert_eq!(format_byte_size(1536), "1.5 KiB");
        assert_eq!(format_byte_size(1_048_576), "1.0 MiB");
        assert_eq!(format_byte_size(10_485_760), "10.0 MiB");
        assert_eq!(format_byte_size(1_073_741_824), "1.0 GiB");
    }

    #[test]
    fn preview_caption_sanitizes_and_formats_metadata() {
        let bytes = png_header(640, 480);
        let env = env();
        let mut composer = ComposerState::new();
        composer
            .attach_candidates(vec![candidate(bytes, "shot\n\tname.png")], &env)
            .unwrap();
        let image = &composer.attachments()[0];
        assert_eq!(image.display_name(), "shot  name.png");
        assert_eq!(image.dimensions_label(), "640×480");
        assert_eq!(image.format_label(), "PNG");
        assert!(image.size_label().ends_with(" B"), "small fixture is bytes");
        assert_eq!(
            image.preview_caption(),
            format!("shot  name.png ({}, 640×480, PNG)", image.size_label())
        );
        assert_eq!(image.byte_len().get(), image.bytes().len() as u64);
        assert_eq!(image.width().get(), 640);
        assert_eq!(image.height().get(), 480);
        assert_eq!(image.media_type(), ImageMediaType::Png);
    }

    #[test]
    fn long_untrusted_names_are_truncated() {
        let long = format!("{}.png", "a".repeat(200));
        let mut composer = ComposerState::new();
        composer
            .attach_candidates(vec![candidate(encoded_png(2, 1), &long)], &env())
            .unwrap();
        let name = composer.attachments()[0].display_name();
        assert_eq!(name.chars().count(), MAX_DISPLAY_NAME_CHARS + 1);
        assert!(name.ends_with('…'), "truncated name ends with ellipsis");
    }

    #[test]
    fn accepts_png_jpeg_and_webp_by_magic_bytes_not_extension() {
        let env = env();
        let mut composer = ComposerState::new();
        composer
            .attach_candidates(
                vec![
                    candidate(png_header(2, 1), "a.txt"),
                    candidate(jpeg_header(3, 2), "b.bin"),
                    candidate(webp_header(4, 5), "c.svg"),
                ],
                &env,
            )
            .unwrap();
        assert_eq!(composer.attachments().len(), 3);
        assert_eq!(composer.attachments()[0].media_type(), ImageMediaType::Png);
        assert_eq!(composer.attachments()[1].media_type(), ImageMediaType::Jpeg);
        assert_eq!(composer.attachments()[2].media_type(), ImageMediaType::Webp);
        assert_eq!(composer.attachments()[2].format_label(), "WebP");
        assert!(composer.inline_error().is_none(), "no inline error");
    }

    #[test]
    fn rejects_svg_gif_and_corrupt_images_inline_without_attaching() {
        let env = env();
        let mut composer = ComposerState::new();
        composer.set_draft("keep me");
        for bad in [
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec(),
            b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec(),
        ] {
            let error = composer
                .attach_candidates(vec![candidate(bad, "bad")], &env)
                .unwrap_err();
            assert_eq!(error, ComposerError::Image(ImageError::UnsupportedFormat));
            assert_eq!(composer.inline_error(), Some(&error));
            assert!(
                composer.attachments().is_empty(),
                "rejected image not attached"
            );
            assert_eq!(composer.draft(), "keep me");
        }
        let error = composer
            .attach_candidates(
                vec![candidate(b"\x89PNG\r\n\x1a\n".to_vec(), "bad.png")],
                &env,
            )
            .unwrap_err();
        assert!(matches!(
            error,
            ComposerError::Image(ImageError::Invalid { .. })
        ));
        assert!(error.is_inline(), "invalid image is inline");
        assert_eq!(error.code(), "IMAGE_INVALID");
        assert!(
            composer.attachments().is_empty(),
            "invalid image not attached"
        );
    }

    #[test]
    fn enforces_per_image_byte_limit() {
        let bytes = encoded_png(2, 1);
        let limits = ComposerImageLimits {
            max_image_bytes: u64::try_from(bytes.len() - 1).unwrap(),
            ..default_limits()
        };
        let env = env_with(limits);
        let mut composer = ComposerState::new();
        let error = composer
            .attach_candidates(vec![candidate(bytes, "big.png")], &env)
            .unwrap_err();
        assert_eq!(
            error,
            ComposerError::Image(ImageError::TooLarge {
                bytes: error_bytes(&error),
                max_bytes: limits.max_image_bytes,
            })
        );
        assert_eq!(error.code(), "IMAGE_TOO_LARGE");
        assert!(
            composer.attachments().is_empty(),
            "oversized image not attached"
        );
        assert_eq!(composer.inline_error(), Some(&error));
    }

    fn error_bytes(error: &ComposerError) -> u64 {
        match error {
            ComposerError::Image(ImageError::TooLarge { bytes, .. }) => *bytes,
            other => panic!("expected TooLarge, got {other}"),
        }
    }

    #[test]
    fn enforces_max_images_per_message() {
        let limits = ComposerImageLimits {
            max_images_per_message: 1,
            ..default_limits()
        };
        let env = env_with(limits);
        let mut composer = ComposerState::new();
        composer
            .attach_candidates(vec![candidate(encoded_png(2, 1), "one.png")], &env)
            .unwrap();
        let error = composer
            .attach_candidates(vec![candidate(encoded_png(2, 1), "two.png")], &env)
            .unwrap_err();
        assert_eq!(
            error,
            ComposerError::Image(ImageError::TooMany {
                count: 2,
                max_count: 1,
            })
        );
        assert_eq!(error.code(), "IMAGE_TOO_MANY");
        assert_eq!(composer.attachments().len(), 1);
        assert_eq!(composer.inline_error(), Some(&error));
    }

    #[test]
    fn enforces_max_message_image_bytes() {
        let one = encoded_png(2, 1);
        let two = encoded_png(3, 1);
        let one_len = u64::try_from(one.len()).unwrap();
        let two_len = u64::try_from(two.len()).unwrap();
        let limits = ComposerImageLimits {
            max_message_image_bytes: one_len.max(two_len),
            ..default_limits()
        };
        let env = env_with(limits);
        let mut composer = ComposerState::new();
        composer
            .attach_candidates(vec![candidate(one, "one.png")], &env)
            .unwrap();
        let error = composer
            .attach_candidates(vec![candidate(two, "two.png")], &env)
            .unwrap_err();
        assert_eq!(
            error,
            ComposerError::Image(ImageError::MessageTooLarge {
                bytes: one_len + two_len,
                max_bytes: limits.max_message_image_bytes,
            })
        );
        assert_eq!(error.code(), "IMAGE_MESSAGE_TOO_LARGE");
        assert_eq!(composer.attachments().len(), 1);
    }

    #[test]
    fn batch_attach_keeps_valid_and_reports_first_error() {
        let env = env();
        let mut composer = ComposerState::new();
        let error = composer
            .attach_candidates(
                vec![
                    candidate(encoded_png(2, 1), "good.png"),
                    candidate(b"GIF89a".to_vec(), "bad.gif"),
                    candidate(encoded_png(3, 1), "good2.png"),
                ],
                &env,
            )
            .unwrap_err();
        assert_eq!(error, ComposerError::Image(ImageError::UnsupportedFormat));
        assert_eq!(composer.attachments().len(), 2);
        assert_eq!(composer.inline_error(), Some(&error));
        composer
            .attach_candidates(vec![candidate(encoded_png(4, 1), "good3.png")], &env)
            .unwrap();
        assert!(
            composer.inline_error().is_none(),
            "success clears prior error"
        );
    }

    #[test]
    fn image_input_false_gates_attach_and_send() {
        let env = ComposerEnvironment {
            image_input: false,
            ..env()
        };
        assert_eq!(env.image_attach_gate(), ImageAttachGate::CapabilityDisabled);
        assert_eq!(
            env.image_attach_gate().reason(),
            Some(IMAGE_INPUT_DISABLED_REASON)
        );
        let mut composer = ComposerState::new();
        let error = composer
            .attach_candidates(vec![candidate(encoded_png(2, 1), "a.png")], &env)
            .unwrap_err();
        assert_eq!(error, ComposerError::CapabilityUnsupported);
        assert_eq!(error.code(), "CAPABILITY_UNSUPPORTED");
        assert!(error.is_inline(), "capability error is inline");
        assert_eq!(composer.inline_error(), Some(&error));
        assert!(composer.attachments().is_empty(), "no image attached");
        composer.set_draft("hello");
        let sent = composer.submit(&env).unwrap();
        assert_eq!(sent.text, "hello");
        assert!(sent.images.is_empty(), "text-only send stays allowed");
    }

    #[test]
    fn send_revalidates_limits_and_capability_after_attach() {
        let attach_env = env();
        let mut composer = ComposerState::new();
        composer.set_draft("look at this");
        composer
            .attach_candidates(vec![candidate(encoded_png(2, 1), "shot.png")], &attach_env)
            .unwrap();
        let strict_env = ComposerEnvironment {
            limits: ComposerImageLimits {
                max_image_bytes: 8,
                ..default_limits()
            },
            ..attach_env
        };
        let error = composer.submit(&strict_env).unwrap_err();
        assert_eq!(error.code(), "IMAGE_TOO_LARGE");
        assert_eq!(composer.inline_error(), Some(&error));
        assert_eq!(composer.draft(), "look at this");
        assert_eq!(composer.attachments().len(), 1);
        let no_capability = ComposerEnvironment {
            image_input: false,
            ..attach_env
        };
        let error = composer.submit(&no_capability).unwrap_err();
        assert_eq!(error, ComposerError::CapabilityUnsupported);
        assert_eq!(composer.draft(), "look at this");
        assert_eq!(composer.attachments().len(), 1);
        let sent = composer.submit(&attach_env).unwrap();
        assert_eq!(sent.text, "look at this");
        assert_eq!(sent.images.len(), 1);
        assert_eq!(sent.images[0].name.as_deref(), Some("shot.png"));
        assert!(composer.draft().is_empty(), "draft cleared after send");
        assert!(
            composer.attachments().is_empty(),
            "attachments cleared after send"
        );
        assert!(composer.inline_error().is_none(), "no inline error");
    }

    #[test]
    fn image_only_send_is_allowed() {
        let env = env();
        let mut composer = ComposerState::new();
        let bytes = encoded_png(2, 1);
        composer
            .attach_candidates(vec![candidate(bytes.clone(), "only.png")], &env)
            .unwrap();
        let sent = composer.submit(&env).unwrap();
        assert!(sent.text.is_empty(), "image-only text is empty");
        assert_eq!(sent.images.len(), 1);
        assert_eq!(sent.images[0].bytes, bytes);
        assert_eq!(sent.images[0].name.as_deref(), Some("only.png"));
    }

    #[test]
    fn empty_message_is_rejected_without_inline_error() {
        let env = env();
        let mut composer = ComposerState::new();
        composer.set_draft("   \n");
        let error = composer.submit(&env).unwrap_err();
        assert_eq!(error, ComposerError::Empty);
        assert!(
            composer.inline_error().is_none(),
            "empty is not inline error"
        );
        assert_eq!(composer.draft(), "   \n", "draft preserved");
    }

    #[test]
    fn active_work_turns_send_into_stop_for_every_state() {
        let active = [
            WorkState::Streaming,
            WorkState::RetryWait,
            WorkState::ProgramRunning,
            WorkState::ShellRunning,
            WorkState::AwaitingApproval,
            WorkState::Compacting,
            WorkState::ModelDiscovery,
        ];
        for work in active {
            assert!(work.is_active(), "{work:?} is active");
            let env = ComposerEnvironment { work, ..env() };
            assert_eq!(env.primary_mode(), ComposerMode::Stop);
            assert_eq!(env.image_attach_gate(), ImageAttachGate::WorkActive);
            let mut composer = ComposerState::new();
            composer.set_draft("later");
            assert_eq!(composer.submit(&env).unwrap_err(), ComposerError::Busy);
            assert_eq!(composer.draft(), "later", "draft kept while active");
        }
        assert!(!WorkState::Idle.is_active(), "idle is not active");
        assert_eq!(env().primary_mode(), ComposerMode::Send);
        let closed = ComposerEnvironment {
            work: WorkState::Closed,
            ..env()
        };
        assert_eq!(
            closed.primary_mode(),
            ComposerMode::Disabled(DisabledReason::SessionClosed)
        );
        assert!(!WorkState::Closed.is_active(), "closed is not active work");
    }

    #[test]
    fn missing_provider_model_disables_composer_with_settings_reason() {
        let env = ComposerEnvironment {
            provider_model_configured: false,
            ..env()
        };
        assert_eq!(
            env.primary_mode(),
            ComposerMode::Disabled(DisabledReason::NoProviderModel)
        );
        assert_eq!(env.image_attach_gate(), ImageAttachGate::NoProviderModel);
        assert_eq!(
            env.image_attach_gate().reason(),
            Some(NO_PROVIDER_MODEL_REASON)
        );
        let mut composer = ComposerState::new();
        composer.set_draft("hello");
        assert_eq!(
            composer.submit(&env).unwrap_err(),
            ComposerError::NoProviderModel
        );
        assert_eq!(composer.draft(), "hello");
        let active_without_config = ComposerEnvironment {
            work: WorkState::ModelDiscovery,
            ..env
        };
        assert_eq!(active_without_config.primary_mode(), ComposerMode::Stop);
    }

    #[test]
    fn session_status_maps_to_work_state_and_labels() {
        assert_eq!(
            WorkState::from_session_status(SessionStatus::Idle),
            WorkState::Idle
        );
        assert_eq!(
            WorkState::from_session_status(SessionStatus::RunningTurn),
            WorkState::Streaming
        );
        assert_eq!(
            WorkState::from_session_status(SessionStatus::AwaitingApproval),
            WorkState::AwaitingApproval
        );
        assert_eq!(
            WorkState::from_session_status(SessionStatus::Compacting),
            WorkState::Compacting
        );
        assert_eq!(
            WorkState::from_session_status(SessionStatus::Closed),
            WorkState::Closed
        );
        assert_eq!(WorkState::Idle.status_label(), "idle");
        assert_eq!(WorkState::Streaming.status_label(), "streaming");
        assert_eq!(WorkState::RetryWait.status_label(), "retrying");
        assert_eq!(WorkState::ProgramRunning.status_label(), "running");
        assert_eq!(WorkState::ShellRunning.status_label(), "running");
        assert_eq!(
            WorkState::AwaitingApproval.status_label(),
            "awaiting approval"
        );
        assert_eq!(WorkState::Compacting.status_label(), "compacting");
        assert_eq!(
            WorkState::ModelDiscovery.status_label(),
            "discovering models"
        );
        assert_eq!(WorkState::Closed.status_label(), "closed");
    }

    #[test]
    fn keyboard_shortcut_mapping_covers_send_newline_and_stop() {
        let idle = env();
        let composer = ComposerState::new();
        assert_eq!(
            composer.shortcut_action(ComposerKey::Enter, &idle),
            ComposerKeyAction::Send
        );
        assert_eq!(
            composer.shortcut_action(ComposerKey::ShiftEnter, &idle),
            ComposerKeyAction::InsertNewline
        );
        assert_eq!(
            composer.shortcut_action(ComposerKey::Escape, &idle),
            ComposerKeyAction::None
        );
        let active = ComposerEnvironment {
            work: WorkState::Streaming,
            ..idle
        };
        assert_eq!(
            composer.shortcut_action(ComposerKey::Enter, &active),
            ComposerKeyAction::None
        );
        assert_eq!(
            composer.shortcut_action(ComposerKey::ShiftEnter, &active),
            ComposerKeyAction::None
        );
        assert_eq!(
            composer.shortcut_action(ComposerKey::Escape, &active),
            ComposerKeyAction::Stop
        );
        let disabled = ComposerEnvironment {
            provider_model_configured: false,
            ..idle
        };
        assert_eq!(
            composer.shortcut_action(ComposerKey::Enter, &disabled),
            ComposerKeyAction::None
        );
    }

    #[test]
    fn ime_composition_blocks_enter_until_commit() {
        let env = env();
        let mut composer = ComposerState::new();
        composer.observe_ime(&Event::Ime(ImeEvent::Preedit {
            text: "ni".to_owned(),
            active_range_chars: None,
        }));
        assert!(composer.is_ime_composing(), "preedit activates composition");
        assert_eq!(
            composer.shortcut_action(ComposerKey::Enter, &env),
            ComposerKeyAction::None
        );
        composer.observe_ime(&Event::Ime(ImeEvent::Commit("你好".to_owned())));
        assert!(!composer.is_ime_composing(), "commit ends composition");
        assert_eq!(
            composer.shortcut_action(ComposerKey::Enter, &env),
            ComposerKeyAction::Send
        );
        composer.observe_ime(&Event::Ime(ImeEvent::Preedit {
            text: String::new(),
            active_range_chars: None,
        }));
        assert!(!composer.is_ime_composing(), "empty preedit dismisses");
    }

    #[test]
    fn picker_reads_temp_file_and_uses_injected_service() {
        let bytes = encoded_png(2, 1);
        let (_temp, path) = temp_file(&bytes, "picked.png");
        let calls = Rc::new(Cell::new(0));
        let mut picker = FakePicker {
            paths: vec![path.clone()],
            calls: Rc::clone(&calls),
        };
        let env = env();
        let mut composer = ComposerState::new();
        composer.attach_from_picker(&mut picker, &env).unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(composer.attachments().len(), 1);
        assert_eq!(composer.attachments()[0].name(), Some("picked.png"));
        assert_eq!(composer.attachments()[0].bytes(), bytes.as_slice());
        let disabled = ComposerEnvironment {
            image_input: false,
            ..env
        };
        let error = composer
            .attach_from_picker(&mut picker, &disabled)
            .unwrap_err();
        assert_eq!(error, ComposerError::CapabilityUnsupported);
        assert_eq!(calls.get(), 1, "disabled gate never opens the picker");
    }

    #[test]
    fn picker_cancelled_is_not_an_error() {
        let calls = Rc::new(Cell::new(0));
        let mut picker = FakePicker {
            paths: Vec::new(),
            calls,
        };
        let mut composer = ComposerState::new();
        composer.attach_from_picker(&mut picker, &env()).unwrap();
        assert!(composer.attachments().is_empty(), "no image attached");
        assert!(composer.inline_error().is_none(), "no inline error");
    }

    #[test]
    fn dropped_file_transform_reads_path_bounded_and_never_calls_bytes() {
        let bytes = encoded_png(2, 1);
        let (_temp, path) = temp_file(&bytes, "dropped.png");
        let bytes_called = Arc::new(AtomicBool::new(false));
        let handle: egui::DroppedFileHandle = Arc::new(FakeDroppedFile {
            path: path.clone(),
            bytes_called: Arc::clone(&bytes_called),
        });
        let candidates = dropped_file_candidates(std::slice::from_ref(&handle));
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].name(), Some("dropped.png"));
        assert_eq!(candidates[0].path(), Some(path.as_path()));
        let env = env();
        let mut composer = ComposerState::new();
        composer
            .attach_dropped_files(std::slice::from_ref(&handle), &env)
            .unwrap();
        assert!(
            !bytes_called.load(Ordering::SeqCst),
            "bytes() is never used"
        );
        assert_eq!(composer.attachments().len(), 1);
        assert_eq!(composer.attachments()[0].bytes(), bytes.as_slice());
    }

    #[test]
    fn dropped_file_missing_path_reports_unreadable_inline() {
        let bytes_called = Arc::new(AtomicBool::new(false));
        let handle: egui::DroppedFileHandle = Arc::new(FakeDroppedFile {
            path: PathBuf::from("/definitely/missing/image.png"),
            bytes_called,
        });
        let mut composer = ComposerState::new();
        let error = composer
            .attach_dropped_files(&[handle], &env())
            .unwrap_err();
        assert_eq!(error.code(), "IMAGE_UNREADABLE");
        assert!(error.is_inline(), "unreadable is inline");
        assert_eq!(composer.inline_error(), Some(&error));
        assert!(composer.attachments().is_empty(), "no image attached");
    }

    #[test]
    fn clipboard_rgba_and_encoded_paste_transforms_validate_png() {
        let env = env();
        let calls = Rc::new(Cell::new(0));
        let mut clipboard = FakeClipboard {
            response: Ok(Some(ClipboardImage::Rgba {
                width: 2,
                height: 1,
                bytes: vec![255, 0, 0, 255, 0, 255, 0, 255],
            })),
            calls: Rc::clone(&calls),
        };
        let mut composer = ComposerState::new();
        composer
            .attach_from_clipboard(&mut clipboard, &env)
            .unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(composer.attachments().len(), 1);
        let image = &composer.attachments()[0];
        assert_eq!(image.media_type(), ImageMediaType::Png);
        assert_eq!(image.width().get(), 2);
        assert_eq!(image.height().get(), 1);
        assert_eq!(image.display_name(), "pasted image");
        assert!(
            image.bytes().starts_with(b"\x89PNG\r\n\x1a\n"),
            "encoded as PNG"
        );
        assert!(validate_image(image.bytes(), &BlobLimits::default()).is_ok());

        let mut encoded_clipboard = FakeClipboard {
            response: Ok(Some(ClipboardImage::Encoded(jpeg_header(3, 2)))),
            calls: Rc::clone(&calls),
        };
        composer
            .attach_from_clipboard(&mut encoded_clipboard, &env)
            .unwrap();
        assert_eq!(composer.attachments().len(), 2);
        assert_eq!(composer.attachments()[1].media_type(), ImageMediaType::Jpeg);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn clipboard_empty_and_errors_are_inline_without_attaching() {
        let env = env();
        let calls = Rc::new(Cell::new(0));
        let mut empty = FakeClipboard {
            response: Ok(None),
            calls: Rc::clone(&calls),
        };
        let mut composer = ComposerState::new();
        let error = composer
            .attach_from_clipboard(&mut empty, &env)
            .unwrap_err();
        assert_eq!(error, ComposerError::NoClipboardImage);
        assert_eq!(error.code(), "NO_CLIPBOARD_IMAGE");
        assert!(error.is_inline(), "no clipboard image is inline");
        assert_eq!(composer.inline_error(), Some(&error));
        assert!(composer.attachments().is_empty(), "no image attached");

        let mut failing = FakeClipboard {
            response: Err(ComposerError::Unreadable("clipboard busy".to_owned())),
            calls: Rc::clone(&calls),
        };
        let error = composer
            .attach_from_clipboard(&mut failing, &env)
            .unwrap_err();
        assert_eq!(error.code(), "IMAGE_UNREADABLE");
        assert!(composer.attachments().is_empty(), "no image attached");

        let disabled = ComposerEnvironment {
            image_input: false,
            ..env
        };
        let before = calls.get();
        let error = composer
            .attach_from_clipboard(&mut empty, &disabled)
            .unwrap_err();
        assert_eq!(error, ComposerError::CapabilityUnsupported);
        assert_eq!(calls.get(), before, "disabled gate never reads clipboard");
    }

    #[test]
    fn clipboard_rgba_pixel_limit_and_mismatched_length_are_rejected() {
        let limits = ComposerImageLimits {
            max_pixels: 2,
            ..default_limits()
        };
        let env = env_with(limits);
        let calls = Rc::new(Cell::new(0));
        let mut clipboard = FakeClipboard {
            response: Ok(Some(ClipboardImage::Rgba {
                width: 3,
                height: 2,
                bytes: vec![0; 3 * 2 * 4],
            })),
            calls,
        };
        let mut composer = ComposerState::new();
        let error = composer
            .attach_from_clipboard(&mut clipboard, &env)
            .unwrap_err();
        assert_eq!(error.code(), "IMAGE_INVALID");
        assert!(composer.attachments().is_empty(), "no image attached");
        let mismatch = encode_rgba_to_png(2, 1, &[0; 4]).unwrap_err();
        assert_eq!(mismatch.code(), "IMAGE_INVALID");
    }

    #[test]
    fn color_image_paste_event_encodes_to_png() {
        let env = env();
        let color = ColorImage::from_rgba_unmultiplied([2, 1], &[255, 0, 0, 255, 0, 255, 0, 128]);
        let png = encode_color_image_png(&color, &env.limits).unwrap();
        let metadata = validate_image(&png, &BlobLimits::default()).unwrap();
        assert_eq!(metadata.media_type, ImageMediaType::Png);
        assert_eq!(metadata.width.get(), 2);
        assert_eq!(metadata.height.get(), 1);
        let mut composer = ComposerState::new();
        composer.attach_paste_image(&color, &env).unwrap();
        assert_eq!(composer.attachments().len(), 1);
        assert_eq!(composer.attachments()[0].display_name(), "pasted image");
    }

    #[test]
    fn preview_decode_bounds_thumbnail_and_rejects_garbage() {
        let small = encoded_png(2, 1);
        let preview = decode_preview(&small).unwrap();
        assert_eq!(preview.resolution(), [2, 1]);
        let large = encoded_png(300, 180);
        let preview = decode_preview(&large).unwrap();
        let [width, height] = preview.resolution();
        assert_eq!(width, 256);
        assert!(
            height <= usize::try_from(PREVIEW_MAX_EDGE).unwrap(),
            "thumbnail fits within the preview edge"
        );
        assert!((153..=154).contains(&height), "aspect ratio preserved");
        assert!(
            decode_preview(b"not an image").is_none(),
            "garbage has no preview"
        );
        assert!(
            decode_preview(&png_header(10, 10)).is_none(),
            "header-only fails decode"
        );
    }

    #[test]
    fn remove_attachment_by_index() {
        let env = env();
        let mut composer = ComposerState::new();
        composer
            .attach_candidates(
                vec![
                    candidate(encoded_png(2, 1), "one.png"),
                    candidate(encoded_png(3, 1), "two.png"),
                ],
                &env,
            )
            .unwrap();
        let removed = composer.remove_attachment(0).unwrap();
        assert_eq!(removed.name(), Some("one.png"));
        assert_eq!(composer.attachments().len(), 1);
        assert_eq!(composer.attachments()[0].name(), Some("two.png"));
        assert!(
            composer.remove_attachment(5).is_none(),
            "out of range is None"
        );
    }

    #[test]
    fn bounded_file_read_rejects_oversized_without_full_read() {
        let bytes = encoded_png(2, 1);
        let (_temp, path) = temp_file(&bytes, "big.png");
        let error = read_image_file_bounded(&path, 4).unwrap_err();
        assert!(matches!(
            error,
            ComposerError::Image(ImageError::TooLarge { .. })
        ));
        assert_eq!(error.code(), "IMAGE_TOO_LARGE");
        let read = read_image_file_bounded(&path, 1024).unwrap();
        assert_eq!(read, bytes);
    }

    #[test]
    fn enter_key_sends_and_shift_enter_inserts_newline() {
        let mut app = TestApp::new(ComposerState::new(), env());
        app.composer.request_focus();
        let mut harness = harness(app);
        harness.run();
        harness.event(Event::Text("line1".to_owned()));
        harness.run();
        harness.key_press_modifiers(Modifiers::SHIFT, Key::Enter);
        harness.run();
        assert_eq!(harness.state().composer.draft(), "line1\n");
        assert!(
            last_send(harness.state()).is_none(),
            "shift+enter does not send"
        );
        harness.event(Event::Text("line2".to_owned()));
        harness.run();
        harness.key_press(Key::Enter);
        harness.run();
        let sent = last_send(harness.state()).expect("enter sends");
        assert_eq!(sent.text, "line1\nline2");
        assert!(sent.images.is_empty(), "text-only send has no images");
        assert!(
            harness.state().composer.draft().is_empty(),
            "draft cleared after send"
        );
    }

    #[test]
    fn ime_commit_then_enter_sends_cjk_and_preedit_blocks_send() {
        let mut app = TestApp::new(ComposerState::new(), env());
        app.composer.request_focus();
        let mut harness = harness(app);
        harness.run();
        harness.event(Event::Ime(ImeEvent::Preedit {
            text: "ni".to_owned(),
            active_range_chars: None,
        }));
        harness.run();
        harness.key_press(Key::Enter);
        harness.run();
        assert!(
            last_send(harness.state()).is_none(),
            "enter during preedit does not send"
        );
        harness.event(Event::Ime(ImeEvent::Commit("你好".to_owned())));
        harness.run();
        harness.key_press(Key::Enter);
        harness.run();
        let sent = last_send(harness.state()).expect("enter after commit sends");
        assert_eq!(sent.text, "你好");
    }

    #[test]
    fn escape_stops_active_work_without_confirmation_and_is_inert_when_idle() {
        let idle_app = TestApp::new(ComposerState::new(), env());
        let mut idle = harness(idle_app);
        idle.run();
        idle.key_press(Key::Escape);
        idle.run();
        assert!(!last_stop(idle.state()), "escape does nothing while idle");

        let active_env = ComposerEnvironment {
            work: WorkState::AwaitingApproval,
            ..env()
        };
        let active_app = TestApp::new(ComposerState::new(), active_env);
        let mut active = harness(active_app);
        active.run();
        active.key_press(Key::Escape);
        active.run();
        assert!(last_stop(active.state()), "escape stops immediately");
    }

    #[test]
    fn stop_button_replaces_send_for_active_work() {
        let active_env = ComposerEnvironment {
            work: WorkState::Compacting,
            ..env()
        };
        let app = TestApp::new(ComposerState::new(), active_env);
        let mut harness = harness(app);
        harness.run();
        harness.get_by_label("Stop").click();
        harness.run();
        assert!(last_stop(harness.state()), "stop button stops");
        assert!(
            harness.query_by_label("Send").is_none(),
            "no Send button while active"
        );
    }

    #[test]
    fn disabled_composer_without_provider_model_links_to_settings() {
        let disabled_env = ComposerEnvironment {
            provider_model_configured: false,
            ..env()
        };
        let mut app = TestApp::new(ComposerState::new(), disabled_env);
        app.composer.set_draft("cannot send");
        app.composer.request_focus();
        let mut harness = harness(app);
        harness.run();
        assert!(
            harness
                .query_by_label_contains(NO_PROVIDER_MODEL_REASON)
                .is_some(),
            "disabled composer explains the Settings reason"
        );
        assert!(
            harness.query_by_label("Open Settings").is_some(),
            "disabled composer links to Settings"
        );
        harness.key_press(Key::Enter);
        harness.run();
        assert!(
            last_send(harness.state()).is_none(),
            "disabled composer never sends"
        );
        assert_eq!(harness.state().composer.draft(), "cannot send");
    }

    #[test]
    fn disabled_composer_settings_button_requests_open_settings() {
        let disabled_env = ComposerEnvironment {
            provider_model_configured: false,
            ..env()
        };
        let app = TestApp::new(ComposerState::new(), disabled_env);
        let mut harness = harness(app);
        harness.run();
        harness.get_by_label("Open Settings").click();
        harness.run();
        assert!(
            last_open_settings(harness.state()),
            "settings link opens Settings"
        );
    }

    #[test]
    fn capability_disabled_shows_settings_reason_and_disables_attach() {
        let picker_calls = Rc::new(Cell::new(0));
        let clipboard_calls = Rc::new(Cell::new(0));
        let services = ComposerServices::new(
            Box::new(FakePicker {
                paths: Vec::new(),
                calls: Rc::clone(&picker_calls),
            }),
            Box::new(FakeClipboard {
                response: Ok(None),
                calls: Rc::clone(&clipboard_calls),
            }),
        );
        let disabled_env = ComposerEnvironment {
            image_input: false,
            ..env()
        };
        let mut app = TestApp::new(ComposerState::new(), disabled_env);
        app.services = services;
        let mut harness = harness(app);
        harness.run();
        assert!(
            harness
                .query_by_label_contains("Enable image_input")
                .is_some(),
            "capability reason points to Settings"
        );
        harness.get_by_label("Attach images").click();
        harness.get_by_label("Paste image").click();
        harness.get_by_label("Open Settings").click();
        harness.run();
        assert_eq!(picker_calls.get(), 0, "disabled attach never opens picker");
        assert_eq!(
            clipboard_calls.get(),
            0,
            "disabled paste never reads clipboard"
        );
        assert!(
            harness.state().composer.attachments().is_empty(),
            "no image attached"
        );
        assert!(
            last_open_settings(harness.state()),
            "capability reason links to Settings"
        );
    }

    #[test]
    fn image_notices_and_inline_error_render_in_composer() {
        let env = env();
        let mut composer = ComposerState::new();
        composer.set_draft("see this");
        composer
            .attach_candidates(vec![candidate(encoded_png(2, 1), "shot.png")], &env)
            .unwrap();
        let app = TestApp::new(composer, env);
        let mut harness = harness(app);
        harness.run();
        assert!(
            harness
                .query_by_label_contains("leave this device")
                .is_some()
        );
        assert!(
            harness
                .query_by_label_contains("Avoid including secrets")
                .is_some()
        );
        assert!(
            harness.query_by_label_contains("shot.png").is_some(),
            "preview shows name"
        );
        assert!(
            harness.query_by_label_contains("2×1").is_some(),
            "preview shows dimensions"
        );
        assert!(
            harness.query_by_label_contains("PNG").is_some(),
            "preview shows format"
        );
        assert!(
            harness.query_by_label("Remove").is_some(),
            "preview has remove control"
        );
    }

    #[test]
    fn rejected_image_renders_inline_error_and_never_sends() {
        let env = env();
        let mut composer = ComposerState::new();
        composer.request_focus();
        let error = composer
            .attach_candidates(vec![candidate(b"GIF89a".to_vec(), "bad.gif")], &env)
            .unwrap_err();
        assert_eq!(error.code(), "IMAGE_UNSUPPORTED_FORMAT");
        let app = TestApp::new(composer, env);
        let mut harness = harness(app);
        harness.run();
        assert!(
            harness
                .query_by_label_contains("IMAGE_UNSUPPORTED_FORMAT")
                .is_some()
        );
        harness.key_press(Key::Enter);
        harness.run();
        assert!(
            last_send(harness.state()).is_none(),
            "rejected input never sends"
        );
        assert!(
            harness.state().composer.attachments().is_empty(),
            "no image attached"
        );
    }

    #[test]
    fn paste_image_event_attaches_when_text_edit_focused() {
        let mut app = TestApp::new(ComposerState::new(), env());
        app.composer.request_focus();
        let mut harness = harness(app);
        harness.run();
        let image = ColorImage::from_rgba_unmultiplied([2, 1], &[255, 0, 0, 255, 0, 255, 0, 255]);
        harness.event(Event::PasteImage(Arc::new(image)));
        harness.run();
        assert_eq!(harness.state().composer.attachments().len(), 1);
        assert_eq!(
            harness.state().composer.attachments()[0].media_type(),
            ImageMediaType::Png
        );
    }

    #[test]
    fn dropped_files_in_raw_input_attach_once_without_bytes_call() {
        let bytes = encoded_png(2, 1);
        let (_temp, path) = temp_file(&bytes, "dropped.png");
        let bytes_called = Arc::new(AtomicBool::new(false));
        let handle: egui::DroppedFileHandle = Arc::new(FakeDroppedFile {
            path,
            bytes_called: Arc::clone(&bytes_called),
        });
        let app = TestApp::new(ComposerState::new(), env());
        let mut harness = harness(app);
        harness.input_mut().dropped_files.push(handle);
        harness.run();
        assert_eq!(harness.state().composer.attachments().len(), 1);
        assert_eq!(
            harness.state().composer.attachments()[0].name(),
            Some("dropped.png")
        );
        assert!(
            !bytes_called.load(Ordering::SeqCst),
            "bytes() is never used"
        );
    }

    #[test]
    fn remove_button_removes_attachment_and_clears_preview_cache() {
        let env = env();
        let mut composer = ComposerState::new();
        composer
            .attach_candidates(
                vec![
                    candidate(encoded_png(2, 1), "one.png"),
                    candidate(encoded_png(3, 1), "two.png"),
                ],
                &env,
            )
            .unwrap();
        let app = TestApp::new(composer, env);
        let mut harness = harness(app);
        harness.run();
        harness.get_all_by_label("Remove").next().unwrap().click();
        harness.run();
        assert_eq!(harness.state().composer.attachments().len(), 1);
        assert_eq!(
            harness.state().composer.attachments()[0].name(),
            Some("two.png")
        );
    }
}
