//! Content-addressed, validated, and atomically persisted image blobs.
//!
//! User image attachments live as immutable `blobs/<sha256>` files inside a session directory;
//! events carry only metadata references (`ImageRef`). Bytes are validated as PNG, JPEG, or
//! WebP from their magic bytes and header dimensions, bounded by byte and pixel limits, hashed
//! with SHA-256, deduplicated by content, written atomically (`temp` + `fsync` + `rename` +
//! directory `fsync`), and verified again on every read (ADR 0018, `docs/design/sessions.md`).

use std::fs;
use std::num::{NonZeroU32, NonZeroU64};

use harutal_core::content::{ImageMediaType, ImageRef};
use harutal_core::error::ImageError;
use harutal_core::ids::Sha256Digest;
use harutal_core::subagent::{
    DataPayloadRef, DataShape, INLINE_DATA_LIMIT_BYTES, InlineDataPayload,
};
use harutal_core::traits::BlobReader;
use serde_json::Value;

use crate::fs::{SessionDir, StoreError};

/// Default per-image byte limit (10 MiB), matching `[limits] max_image_bytes`.
pub const DEFAULT_MAX_IMAGE_BYTES: u64 = 10_485_760;

/// Default per-image pixel limit (40,000,000 pixels).
pub const DEFAULT_MAX_PIXELS: u64 = 40_000_000;

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Byte and pixel limits applied before an image is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobLimits {
    /// Maximum accepted image byte length.
    pub max_image_bytes: u64,
    /// Maximum accepted image pixel count (`width * height`).
    pub max_pixels: u64,
}

impl Default for BlobLimits {
    fn default() -> Self {
        Self {
            max_image_bytes: DEFAULT_MAX_IMAGE_BYTES,
            max_pixels: DEFAULT_MAX_PIXELS,
        }
    }
}

/// Validated metadata parsed from an image header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageMetadata {
    /// The validated image format.
    pub media_type: ImageMediaType,
    /// The image width in pixels, always greater than zero.
    pub width: NonZeroU32,
    /// The image height in pixels, always greater than zero.
    pub height: NonZeroU32,
    /// The exact byte length of the image, always greater than zero.
    pub bytes: NonZeroU64,
}

/// The result of atomically storing a validated image blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredBlob {
    /// The SHA-256 digest of the raw bytes (also the blob file name).
    pub digest: Sha256Digest,
    /// The validated image metadata.
    pub metadata: ImageMetadata,
}

impl StoredBlob {
    /// Builds the event-level [`ImageRef`] metadata for this stored blob.
    #[must_use]
    pub fn image_ref(&self, name: Option<String>) -> ImageRef {
        ImageRef {
            sha256: self.digest,
            media_type: self.metadata.media_type,
            bytes: self.metadata.bytes,
            width: self.metadata.width,
            height: self.metadata.height,
            name,
        }
    }
}

/// Validates PNG/JPEG/WebP magic bytes, header dimensions, and byte/pixel limits.
///
/// SVG, GIF, and every other format are rejected with [`ImageError::UnsupportedFormat`].
/// Malformed headers and images above the pixel limit are rejected with
/// [`ImageError::Invalid`]; images above the byte limit with [`ImageError::TooLarge`].
///
/// # Errors
///
/// Returns the typed [`ImageError`] describing why the image was rejected.
pub fn validate_image(bytes: &[u8], limits: &BlobLimits) -> Result<ImageMetadata, ImageError> {
    let byte_len = u64::try_from(bytes.len()).map_err(|error| ImageError::Invalid {
        reason: format!("image byte length does not fit in u64: {error}"),
    })?;
    if byte_len == 0 {
        return Err(ImageError::Invalid {
            reason: "image is empty".to_owned(),
        });
    }
    if byte_len > limits.max_image_bytes {
        return Err(ImageError::TooLarge {
            bytes: byte_len,
            max_bytes: limits.max_image_bytes,
        });
    }
    let (media_type, width, height) = detect_image(bytes)?;
    let width = NonZeroU32::new(width).ok_or_else(|| ImageError::Invalid {
        reason: "image width is zero".to_owned(),
    })?;
    let height = NonZeroU32::new(height).ok_or_else(|| ImageError::Invalid {
        reason: "image height is zero".to_owned(),
    })?;
    let pixels = u64::from(width.get()) * u64::from(height.get());
    if pixels > limits.max_pixels {
        return Err(ImageError::Invalid {
            reason: format!(
                "image has {pixels} pixels, exceeding the {} pixel limit",
                limits.max_pixels
            ),
        });
    }
    let bytes = NonZeroU64::new(byte_len).ok_or_else(|| ImageError::Invalid {
        reason: "image is empty".to_owned(),
    })?;
    Ok(ImageMetadata {
        media_type,
        width,
        height,
        bytes,
    })
}

/// Content-addressed image blob store for one session directory.
#[derive(Debug, Clone)]
pub struct BlobStore {
    dir: SessionDir,
    limits: BlobLimits,
}

impl BlobStore {
    /// Creates a blob store with the default image limits.
    #[must_use]
    pub fn new(dir: SessionDir) -> Self {
        Self {
            dir,
            limits: BlobLimits::default(),
        }
    }

    /// Creates a blob store with explicit limits.
    #[must_use]
    pub fn with_limits(dir: SessionDir, limits: BlobLimits) -> Self {
        Self { dir, limits }
    }

    /// Returns the configured limits.
    #[must_use]
    pub fn limits(&self) -> &BlobLimits {
        &self.limits
    }

    /// Returns the session directory the store writes into.
    #[must_use]
    pub fn dir(&self) -> &SessionDir {
        &self.dir
    }

    /// Validates and atomically stores an image, deduplicating identical content.
    ///
    /// The blob is written to `blobs/<sha256>` via temp file + `fsync` + `rename` + directory
    /// `fsync`. An existing blob with matching content is reused without rewriting; an existing
    /// corrupt file at that path is replaced atomically.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Image`] when the image fails validation, or [`StoreError::Io`] when
    /// the blob directory or file cannot be written or synced.
    pub fn put_atomic(&self, bytes: &[u8]) -> Result<StoredBlob, StoreError> {
        let metadata = validate_image(bytes, &self.limits)?;
        let digest = Sha256Digest::from_bytes(bytes);
        let blobs_dir = self.dir.blobs_dir();
        crate::fs::create_dir_all(&blobs_dir)?;
        let path = self.dir.blob_path(&digest);
        if let Ok(existing) = fs::read(&path)
            && Sha256Digest::from_bytes(&existing) == digest
        {
            return Ok(StoredBlob { digest, metadata });
        }
        crate::fs::write_atomic(&blobs_dir, &path, bytes)?;
        Ok(StoredBlob { digest, metadata })
    }

    /// Returns `true` when a blob file exists for `digest` (without verifying its content).
    #[must_use]
    pub fn contains(&self, digest: &Sha256Digest) -> bool {
        self.dir.blob_path(digest).is_file()
    }

    /// Reads a blob and verifies its SHA-256 content hash.
    ///
    /// # Errors
    ///
    /// Returns [`ImageError::MissingBlob`] when no blob exists for `digest`, or
    /// [`ImageError::Invalid`] when the stored bytes do not hash to `digest` or cannot be read.
    pub fn read_blob(&self, digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
        let path = self.dir.blob_path(digest);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ImageError::MissingBlob { digest: *digest });
            }
            Err(error) => {
                return Err(ImageError::Invalid {
                    reason: format!("could not read image blob {digest}: {error}"),
                });
            }
        };
        let actual = Sha256Digest::from_bytes(&bytes);
        if actual != *digest {
            return Err(ImageError::Invalid {
                reason: format!("image blob {digest} is corrupt: content hashes to {actual}"),
            });
        }
        Ok(bytes)
    }

    /// Atomically writes an arbitrary UTF-8 JSON data blob, deduplicating identical content.
    ///
    /// Used by ADR 0049 subagent data passing when a serialized JSON payload exceeds
    /// [`INLINE_DATA_LIMIT_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the blob directory or file cannot be written or synced.
    pub fn put_data_bytes(&self, bytes: &[u8]) -> Result<(Sha256Digest, NonZeroU64), StoreError> {
        let len =
            NonZeroU64::new(u64::try_from(bytes.len()).unwrap_or(u64::MAX)).ok_or_else(|| {
                StoreError::Io {
                    path: self.dir.blobs_dir(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "data blob must not be empty",
                    ),
                }
            })?;
        let digest = Sha256Digest::from_bytes(bytes);
        let blobs_dir = self.dir.blobs_dir();
        crate::fs::create_dir_all(&blobs_dir)?;
        let path = self.dir.blob_path(&digest);
        if let Ok(existing) = fs::read(&path)
            && Sha256Digest::from_bytes(&existing) == digest
        {
            return Ok((digest, len));
        }
        crate::fs::write_atomic(&blobs_dir, &path, bytes)?;
        Ok((digest, len))
    }

    /// Reads and verifies a structured JSON data blob by its SHA-256 digest.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the blob is missing, unreadable, corrupt, or invalid JSON.
    pub fn read_data_value(&self, digest: &Sha256Digest) -> Result<Value, StoreError> {
        let path = self.dir.blob_path(digest);
        let bytes = fs::read(&path).map_err(|source| StoreError::Io {
            path: path.clone(),
            source,
        })?;
        let actual = Sha256Digest::from_bytes(&bytes);
        if actual != *digest {
            return Err(StoreError::Io {
                path,
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("data blob {digest} is corrupt: content hashes to {actual}"),
                ),
            });
        }
        serde_json::from_slice::<Value>(&bytes).map_err(|error| StoreError::Io {
            path,
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("data blob {digest} is not valid JSON: {error}"),
            ),
        })
    }

    /// Stores a JSON-compatible payload inline (`<= 64 KiB`) or in `BlobStore` (`> 64 KiB`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when serialization fails, `max_bytes` is exceeded, or the blob
    /// cannot be persisted.
    pub fn store_data_payload(
        &self,
        value: Value,
        max_bytes: NonZeroU64,
    ) -> Result<DataPayloadRef, StoreError> {
        let encoded = serde_json::to_vec(&value).map_err(|error| StoreError::Io {
            path: self.dir.blobs_dir(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("failed to serialize data payload: {error}"),
            ),
        })?;
        let byte_len = u64::try_from(encoded.len()).unwrap_or(u64::MAX);
        if byte_len > max_bytes.get() {
            return Err(StoreError::Io {
                path: self.dir.blobs_dir(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("data payload ({byte_len} bytes) exceeds limit of {max_bytes} bytes"),
                ),
            });
        }
        if byte_len <= INLINE_DATA_LIMIT_BYTES {
            let inline = InlineDataPayload::new_bounded(value).map_err(|error| StoreError::Io {
                path: self.dir.blobs_dir(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string()),
            })?;
            Ok(DataPayloadRef::Inline(inline))
        } else {
            let shape = DataShape::from_value(&value);
            let (digest, bytes) = self.put_data_bytes(&encoded)?;
            Ok(DataPayloadRef::Blob {
                digest,
                bytes,
                shape,
            })
        }
    }

    /// Resolves a [`DataPayloadRef`] back into its full JSON value (reading from `BlobStore` when
    /// blob-backed).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when a blob-backed payload cannot be read or fails verification.
    pub fn load_data_payload(&self, payload: &DataPayloadRef) -> Result<Value, StoreError> {
        match payload {
            DataPayloadRef::Inline(inline) => Ok(inline.value().clone()),
            DataPayloadRef::Blob { digest, .. } => self.read_data_value(digest),
        }
    }
}

impl BlobReader for BlobStore {
    fn read_blob(&self, digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
        Self::read_blob(self, digest)
    }
}

fn detect_image(bytes: &[u8]) -> Result<(ImageMediaType, u32, u32), ImageError> {
    if bytes.starts_with(PNG_SIGNATURE) {
        return parse_png(bytes);
    }
    if bytes.starts_with(&[0xFF, 0xD8]) {
        return parse_jpeg(bytes);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return parse_webp(bytes);
    }
    Err(ImageError::UnsupportedFormat)
}

fn parse_png(bytes: &[u8]) -> Result<(ImageMediaType, u32, u32), ImageError> {
    if bytes.len() < 33 {
        return Err(ImageError::Invalid {
            reason: "PNG is too short for its IHDR chunk".to_owned(),
        });
    }
    let chunk_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if &bytes[12..16] != b"IHDR" {
        return Err(ImageError::Invalid {
            reason: "PNG does not start with an IHDR chunk".to_owned(),
        });
    }
    if chunk_len != 13 {
        return Err(ImageError::Invalid {
            reason: format!("PNG IHDR chunk length is {chunk_len}, expected 13"),
        });
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    let bit_depth = bytes[24];
    let color_type = bytes[25];
    if bit_depth == 0 {
        return Err(ImageError::Invalid {
            reason: "PNG bit depth is zero".to_owned(),
        });
    }
    if !matches!(color_type, 0 | 2 | 3 | 4 | 6) {
        return Err(ImageError::Invalid {
            reason: format!("PNG color type {color_type} is invalid"),
        });
    }
    if width == 0 || height == 0 {
        return Err(ImageError::Invalid {
            reason: "PNG dimensions are zero".to_owned(),
        });
    }
    Ok((ImageMediaType::Png, width, height))
}

fn parse_jpeg(bytes: &[u8]) -> Result<(ImageMediaType, u32, u32), ImageError> {
    let mut index = 2usize;
    while index < bytes.len() {
        if bytes[index] != 0xFF {
            return Err(ImageError::Invalid {
                reason: format!("JPEG expected a marker at byte {index}"),
            });
        }
        while index < bytes.len() && bytes[index] == 0xFF {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let marker = bytes[index];
        index += 1;
        match marker {
            0xD8 | 0x01 | 0xD0..=0xD7 => continue,
            0xD9 => break,
            0x00 => {
                return Err(ImageError::Invalid {
                    reason: "JPEG stuffed byte appeared outside entropy data".to_owned(),
                });
            }
            _ => {}
        }
        if index + 2 > bytes.len() {
            return Err(ImageError::Invalid {
                reason: "JPEG segment length is truncated".to_owned(),
            });
        }
        let length = usize::from(u16::from_be_bytes([bytes[index], bytes[index + 1]]));
        if length < 2 {
            return Err(ImageError::Invalid {
                reason: "JPEG segment length is smaller than 2".to_owned(),
            });
        }
        let Some(segment_end) = index.checked_add(length) else {
            return Err(ImageError::Invalid {
                reason: "JPEG segment length overflows".to_owned(),
            });
        };
        if segment_end > bytes.len() {
            return Err(ImageError::Invalid {
                reason: "JPEG segment extends past the end of the file".to_owned(),
            });
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof {
            if length < 8 {
                return Err(ImageError::Invalid {
                    reason: "JPEG SOF segment is too short".to_owned(),
                });
            }
            let height = u32::from(u16::from_be_bytes([bytes[index + 3], bytes[index + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[index + 5], bytes[index + 6]]));
            let components = bytes[index + 7];
            if width == 0 || height == 0 {
                return Err(ImageError::Invalid {
                    reason: "JPEG dimensions are zero".to_owned(),
                });
            }
            if components == 0 {
                return Err(ImageError::Invalid {
                    reason: "JPEG frame has zero components".to_owned(),
                });
            }
            return Ok((ImageMediaType::Jpeg, width, height));
        }
        if marker == 0xDA {
            break;
        }
        index = segment_end;
    }
    Err(ImageError::Invalid {
        reason: "JPEG has no frame header (SOF) with dimensions".to_owned(),
    })
}

fn parse_webp(bytes: &[u8]) -> Result<(ImageMediaType, u32, u32), ImageError> {
    if bytes.len() < 20 {
        return Err(ImageError::Invalid {
            reason: "WebP is too short for its first chunk".to_owned(),
        });
    }
    let chunk_id = &bytes[12..16];
    let chunk_size = usize::try_from(u32::from_le_bytes([
        bytes[16], bytes[17], bytes[18], bytes[19],
    ]))
    .map_err(|error| ImageError::Invalid {
        reason: format!("WebP chunk size does not fit in usize: {error}"),
    })?;
    let data_start = 20usize;
    let Some(data_end) = data_start.checked_add(chunk_size) else {
        return Err(ImageError::Invalid {
            reason: "WebP chunk size overflows".to_owned(),
        });
    };
    if data_end > bytes.len() {
        return Err(ImageError::Invalid {
            reason: "WebP chunk extends past the end of the file".to_owned(),
        });
    }
    let data = &bytes[data_start..data_end];
    match chunk_id {
        b"VP8 " => {
            if data.len() < 10 {
                return Err(ImageError::Invalid {
                    reason: "WebP VP8 chunk is too short".to_owned(),
                });
            }
            if data[3..6] != [0x9D, 0x01, 0x2A] {
                return Err(ImageError::Invalid {
                    reason: "WebP VP8 start code is invalid".to_owned(),
                });
            }
            let width = u32::from(u16::from_le_bytes([data[6], data[7]]) & 0x3FFF);
            let height = u32::from(u16::from_le_bytes([data[8], data[9]]) & 0x3FFF);
            if width == 0 || height == 0 {
                return Err(ImageError::Invalid {
                    reason: "WebP VP8 dimensions are zero".to_owned(),
                });
            }
            Ok((ImageMediaType::Webp, width, height))
        }
        b"VP8L" => {
            if data.len() < 5 {
                return Err(ImageError::Invalid {
                    reason: "WebP VP8L chunk is too short".to_owned(),
                });
            }
            if data[0] != 0x2F {
                return Err(ImageError::Invalid {
                    reason: "WebP VP8L signature byte is invalid".to_owned(),
                });
            }
            let bits = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
            if (bits >> 29) & 0x7 != 0 {
                return Err(ImageError::Invalid {
                    reason: "WebP VP8L version is not zero".to_owned(),
                });
            }
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            Ok((ImageMediaType::Webp, width, height))
        }
        b"VP8X" => {
            if data.len() < 10 {
                return Err(ImageError::Invalid {
                    reason: "WebP VP8X chunk is too short".to_owned(),
                });
            }
            let width = 1 + u32::from_le_bytes([data[4], data[5], data[6], 0]);
            let height = 1 + u32::from_le_bytes([data[7], data[8], data[9], 0]);
            Ok((ImageMediaType::Webp, width, height))
        }
        _ => Err(ImageError::UnsupportedFormat),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::MetadataExt as _;

    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(PNG_SIGNATURE);
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(b"IDAT-PAYLOAD");
        bytes
    }

    fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.push(0x03);
        bytes.extend_from_slice(&[0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        bytes
    }

    fn webp_lossy(width: u16, height: u16) -> Vec<u8> {
        let mut data = vec![0x00, 0x00, 0x00, 0x9D, 0x01, 0x2A];
        data.extend_from_slice(&width.to_le_bytes());
        data.extend_from_slice(&height.to_le_bytes());
        webp_container(b"VP8 ", &data)
    }

    fn webp_lossless(width: u32, height: u32) -> Vec<u8> {
        let bits = (width - 1) | ((height - 1) << 14);
        let mut data = vec![0x2F];
        data.extend_from_slice(&bits.to_le_bytes());
        webp_container(b"VP8L", &data)
    }

    fn webp_extended(width: u32, height: u32) -> Vec<u8> {
        let mut data = vec![0x00, 0x00, 0x00, 0x00];
        let w = width - 1;
        let h = height - 1;
        data.extend_from_slice(&[w as u8, (w >> 8) as u8, (w >> 16) as u8]);
        data.extend_from_slice(&[h as u8, (h >> 8) as u8, (h >> 16) as u8]);
        webp_container(b"VP8X", &data)
    }

    fn webp_container(chunk_id: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        let riff_size = 4 + 8 + data.len() as u32;
        bytes.extend_from_slice(&riff_size.to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(chunk_id);
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(data);
        bytes
    }

    fn session_dir() -> (tempfile::TempDir, SessionDir) {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path().join("session"));
        dir.ensure_layout().unwrap();
        (temp, dir)
    }

    #[test]
    fn validates_png_metadata_from_magic_and_ihdr() {
        let bytes = png(640, 480);
        let metadata = validate_image(&bytes, &BlobLimits::default()).unwrap();
        assert_eq!(metadata.media_type, ImageMediaType::Png);
        assert_eq!(metadata.width.get(), 640);
        assert_eq!(metadata.height.get(), 480);
        assert_eq!(metadata.bytes.get(), bytes.len() as u64);
    }

    #[test]
    fn validates_jpeg_metadata_from_sof_marker() {
        let bytes = jpeg(1280, 720);
        let metadata = validate_image(&bytes, &BlobLimits::default()).unwrap();
        assert_eq!(metadata.media_type, ImageMediaType::Jpeg);
        assert_eq!(metadata.width.get(), 1280);
        assert_eq!(metadata.height.get(), 720);
    }

    #[test]
    fn validates_webp_lossy_lossless_and_extended_headers() {
        let lossy = validate_image(&webp_lossy(320, 200), &BlobLimits::default()).unwrap();
        assert_eq!(lossy.media_type, ImageMediaType::Webp);
        assert_eq!((lossy.width.get(), lossy.height.get()), (320, 200));
        let lossless = validate_image(&webp_lossless(1024, 768), &BlobLimits::default()).unwrap();
        assert_eq!((lossless.width.get(), lossless.height.get()), (1024, 768));
        let extended = validate_image(&webp_extended(4000, 3000), &BlobLimits::default()).unwrap();
        assert_eq!((extended.width.get(), extended.height.get()), (4000, 3000));
    }

    #[test]
    fn rejects_unsupported_formats_and_empty_input() {
        let limits = BlobLimits::default();
        assert!(matches!(
            validate_image(&[], &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ));
        assert!(matches!(
            validate_image(b"GIF89a-not-supported", &limits).unwrap_err(),
            ImageError::UnsupportedFormat
        ));
        assert!(matches!(
            validate_image(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>", &limits).unwrap_err(),
            ImageError::UnsupportedFormat
        ));
        assert!(matches!(
            validate_image(b"plain text pretending to be an image", &limits).unwrap_err(),
            ImageError::UnsupportedFormat
        ));
    }

    #[test]
    fn rejects_malformed_and_zero_dimension_headers() {
        let limits = BlobLimits::default();
        assert!(matches!(
            validate_image(&png(0, 480), &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ));
        assert!(matches!(
            validate_image(&png(640, 0), &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ));
        let mut short_png = PNG_SIGNATURE.to_vec();
        short_png.extend_from_slice(b"short");
        assert!(matches!(
            validate_image(&short_png, &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ));
        let mut bad_png = png(16, 16);
        bad_png[12..16].copy_from_slice(b"IDAT");
        assert!(matches!(
            validate_image(&bad_png, &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ));
        assert!(matches!(
            validate_image(&[0xFF, 0xD8, 0xFF, 0xD9], &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ));
        assert!(matches!(
            validate_image(&jpeg(0, 100), &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ));
        let mut bad_webp = webp_lossy(10, 10);
        bad_webp[23] = 0x00;
        assert!(matches!(
            validate_image(&bad_webp, &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ));
        let mut short_webp = webp_lossy(10, 10);
        short_webp.truncate(22);
        assert!(matches!(
            validate_image(&short_webp, &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ));
    }

    #[test]
    fn enforces_byte_limit_before_parsing() {
        let bytes = png(16, 16);
        let limits = BlobLimits {
            max_image_bytes: u64::try_from(bytes.len() - 1).unwrap(),
            max_pixels: DEFAULT_MAX_PIXELS,
        };
        match validate_image(&bytes, &limits).unwrap_err() {
            ImageError::TooLarge {
                bytes: got,
                max_bytes,
            } => {
                assert_eq!(got, bytes.len() as u64);
                assert_eq!(max_bytes, limits.max_image_bytes);
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[test]
    fn enforces_pixel_limit_at_boundary() {
        let limits = BlobLimits::default();
        assert_eq!(limits.max_pixels, 40_000_000);
        let at_limit = png(8000, 5000);
        validate_image(&at_limit, &limits).unwrap();
        let over_limit = png(8000, 5001);
        match validate_image(&over_limit, &limits).unwrap_err() {
            ImageError::Invalid { reason } => assert!(reason.contains("pixel limit")),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn put_atomic_stores_validated_blob_and_dedupes() {
        let (_temp, dir) = session_dir();
        let store = BlobStore::new(dir.clone());
        let bytes = png(64, 64);
        let stored = store.put_atomic(&bytes).unwrap();
        assert_eq!(stored.digest, Sha256Digest::from_bytes(&bytes));
        assert_eq!(stored.metadata.media_type, ImageMediaType::Png);
        assert_eq!(stored.metadata.width.get(), 64);
        assert_eq!(stored.metadata.height.get(), 64);
        let path = dir.blob_path(&stored.digest);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(store.contains(&stored.digest));
        let inode_before = fs::metadata(&path).unwrap().ino();
        let deduped = store.put_atomic(&bytes).unwrap();
        assert_eq!(deduped, stored);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode_before);
        let entries: Vec<_> = fs::read_dir(dir.blobs_dir()).unwrap().collect();
        assert_eq!(entries.len(), 1);
        let other = png(32, 32);
        let second = store.put_atomic(&other).unwrap();
        assert_ne!(second.digest, stored.digest);
        let entries: Vec<_> = fs::read_dir(dir.blobs_dir()).unwrap().collect();
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn put_atomic_rejects_invalid_image_without_writing() {
        let (_temp, dir) = session_dir();
        let store = BlobStore::new(dir.clone());
        let error = store.put_atomic(b"GIF89a-nope").unwrap_err();
        assert!(matches!(
            error,
            StoreError::Image(ImageError::UnsupportedFormat)
        ));
        assert_eq!(fs::read_dir(dir.blobs_dir()).unwrap().count(), 0);
    }

    #[test]
    fn read_blob_verifies_content_and_reports_missing_or_corrupt() {
        let (_temp, dir) = session_dir();
        let store = BlobStore::new(dir.clone());
        let bytes = jpeg(100, 80);
        let stored = store.put_atomic(&bytes).unwrap();
        assert_eq!(store.read_blob(&stored.digest).unwrap(), bytes);

        let missing_digest = Sha256Digest::from_bytes(b"never stored");
        match store.read_blob(&missing_digest).unwrap_err() {
            ImageError::MissingBlob { digest } => assert_eq!(digest, missing_digest),
            other => panic!("expected MissingBlob, got {other:?}"),
        }

        let path = dir.blob_path(&stored.digest);
        let mut corrupt = bytes.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xFF;
        fs::write(&path, &corrupt).unwrap();
        match store.read_blob(&stored.digest).unwrap_err() {
            ImageError::Invalid { reason } => assert!(reason.contains("corrupt")),
            other => panic!("expected Invalid, got {other:?}"),
        }

        fs::remove_file(&path).unwrap();
        assert!(matches!(
            store.read_blob(&stored.digest).unwrap_err(),
            ImageError::MissingBlob { .. }
        ));
    }

    #[test]
    fn put_atomic_replaces_corrupt_existing_blob_atomically() {
        let (_temp, dir) = session_dir();
        let store = BlobStore::new(dir.clone());
        let bytes = png(8, 8);
        let digest = Sha256Digest::from_bytes(&bytes);
        fs::write(dir.blob_path(&digest), b"corrupt existing").unwrap();
        let stored = store.put_atomic(&bytes).unwrap();
        assert_eq!(stored.digest, digest);
        assert_eq!(store.read_blob(&digest).unwrap(), bytes);
    }

    #[test]
    fn blob_store_reads_through_dyn_blob_reader() {
        let (_temp, dir) = session_dir();
        let store = BlobStore::new(dir);
        let bytes = webp_lossy(50, 40);
        let stored = store.put_atomic(&bytes).unwrap();
        let reader: &dyn BlobReader = &store;
        assert_eq!(reader.read_blob(&stored.digest).unwrap(), bytes);
    }

    #[test]
    fn stored_blob_builds_event_image_ref_without_raw_bytes() {
        let (_temp, dir) = session_dir();
        let store = BlobStore::new(dir);
        let bytes = png(20, 30);
        let stored = store.put_atomic(&bytes).unwrap();
        let image_ref = stored.image_ref(Some("screenshot.png".to_owned()));
        assert_eq!(image_ref.sha256, stored.digest);
        assert_eq!(image_ref.media_type, ImageMediaType::Png);
        assert_eq!(image_ref.width.get(), 20);
        assert_eq!(image_ref.height.get(), 30);
        assert_eq!(image_ref.bytes.get(), bytes.len() as u64);
        assert_eq!(image_ref.name.as_deref(), Some("screenshot.png"));
        let json = serde_json::to_string(&image_ref).unwrap();
        assert!(!json.contains("base64"));
        assert!(!json.contains("data:image"));
        assert!(json.contains(&stored.digest.to_hex()));
    }

    #[test]
    fn custom_limits_are_enforced_by_store() {
        let (_temp, dir) = session_dir();
        let bytes = png(100, 100);
        let store = BlobStore::with_limits(
            dir,
            BlobLimits {
                max_image_bytes: 16,
                max_pixels: DEFAULT_MAX_PIXELS,
            },
        );
        assert_eq!(store.limits().max_image_bytes, 16);
        assert!(matches!(
            store.put_atomic(&bytes).unwrap_err(),
            StoreError::Image(ImageError::TooLarge { .. })
        ));
    }
}
