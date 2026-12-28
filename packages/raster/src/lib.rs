//! Pixel-buffer operations shared by terminal presentation and image interchange.
//! No resource, surface, clipboard or compositor policy belongs here.

#[cfg(all(test, feature = "formats"))]
mod bench;
#[cfg(feature = "formats")]
mod formats;
/// GIF decoding, compositing and encoding: the [`bmux_gif`] crate.
#[cfg(feature = "gif")]
pub use bmux_gif as gif;
#[cfg(feature = "jpeg")]
pub mod jpeg;
mod lanes;
#[cfg(feature = "vector")]
pub mod path;
pub mod png;
pub mod transforms;
#[cfg(feature = "webp")]
pub mod webp;

pub use png::{decode_png_region, decode_png_strips, encode_png, encode_rgba_png, validate_png};

/// A tightly packed, top-to-bottom, straight-alpha RGBA8 raster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Raster {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Decode an encoded raster using its signature, subject to caller-specified limits.
/// PNG is always supported; other interchange formats require the `formats` feature.
///
/// # Errors
/// Returns an error for unsupported formats, invalid data or exceeded limits.
pub fn decode(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc: u64,
) -> Result<Raster, String> {
    decode_cancellable(bytes, max_width, max_height, max_alloc, || false)
}

/// [`decode`], given up with an error once `cancelled` says so. A PNG asks before each of its
/// rows; the other formats ask only before they start.
///
/// # Errors
/// Those of [`decode`], and one when cancelled.
pub fn decode_cancellable(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc: u64,
    mut cancelled: impl FnMut() -> bool,
) -> Result<Raster, String> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return png::decode_png(bytes, max_width, max_height, max_alloc, cancelled);
    }
    if cancelled() {
        return Err("image decoding cancelled".to_owned());
    }
    #[cfg(feature = "formats")]
    {
        formats::decode_other(bytes, max_width, max_height, max_alloc)
    }
    #[cfg(not(feature = "formats"))]
    {
        Err("unsupported image format".to_owned())
    }
}

pub use png::{is_damaged_png, png_dimensions};

/// Decode and normalize a source image to PNG, preserving native PNG sample precision.
/// # Errors
/// Rejects invalid images and dimensions or allocations outside the supplied budget.
pub fn transcode_png(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc: u64,
) -> Result<Vec<u8>, String> {
    transcode_png_staged(bytes, max_width, max_height, max_alloc).map_err(|e| match e {
        TranscodeError::Decode(message) | TranscodeError::Encode(message) => message,
    })
}

/// Distinguishes unsupported input from failure writing the replacement representation.
#[derive(Debug)]
pub enum TranscodeError {
    Decode(String),
    Encode(String),
}
impl From<String> for TranscodeError {
    fn from(message: String) -> Self {
        Self::Decode(message)
    }
}

/// Normalize while preserving the stage at which a failure occurred.
/// # Errors
/// Returns a decode or encode error as appropriate.
pub fn transcode_png_staged(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc: u64,
) -> Result<Vec<u8>, TranscodeError> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return png::transcode_native_png(bytes, max_width, max_height, max_alloc);
    }
    #[cfg(feature = "formats")]
    {
        formats::transcode_other(bytes, max_width, max_height, max_alloc)
    }
    #[cfg(not(feature = "formats"))]
    {
        Err(TranscodeError::Decode("unsupported image format".into()))
    }
}
