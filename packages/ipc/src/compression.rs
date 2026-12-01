//! Compression support for IPC payloads and frames.
//!
//! Provides a trait-based abstraction over compression codecs (zstd, lz4)
//! with three intended usage layers:
//!
//! - **Payload compression** (Layer 1): compress individual large fields like
//!   image `raw_data` before IPC serialization.
//! - **Frame compression** (Layer 2): compress entire serialized IPC frames.
//! - **Transport compression** (Layer 3): streaming compression of the byte
//!   stream for remote connections.
//!
//! Each layer is independently configurable and feature-gated.

use bmux_attach_image_protocol::CompressionId;

// ---------------------------------------------------------------------------
// Compression hint
// ---------------------------------------------------------------------------

/// Hint describing the kind of data being compressed so the codec can tune
/// its parameters (e.g. compression level, dictionary).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionHint {
    /// Large binary blob (image payload).  Favour ratio over speed.
    BulkPayload,
    /// IPC frame (mixed content).  Favour speed over ratio.
    Frame,
}

// ---------------------------------------------------------------------------
// Codec trait
// ---------------------------------------------------------------------------

/// A compression codec that can compress and decompress byte buffers.
///
/// Implementations must be `Send + Sync` so they can be shared across
/// async tasks (e.g. stored in `Arc<dyn CompressionCodec>`).
pub trait CompressionCodec: Send + Sync {
    /// The identifier written to the wire when this codec is used.
    fn id(&self) -> CompressionId;

    /// Compress `input`.  Returns `Some(compressed)` on success, or `None`
    /// if compression is not beneficial (e.g. output would be larger than
    /// input or the data is incompressible).
    fn compress(&self, input: &[u8], hint: CompressionHint) -> Option<Vec<u8>>;

    /// Decompress `input`, returning the original bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CompressionError::DecompressFailed`] if the input is not
    /// valid compressed data for this codec.
    fn decompress(&self, input: &[u8]) -> Result<Vec<u8>, CompressionError>;

    /// Minimum input size worth compressing for the given hint.
    /// Inputs smaller than this are returned uncompressed.
    fn threshold(&self, hint: CompressionHint) -> usize;
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors that can occur during compression or decompression.
#[derive(Debug, switchy_error_derive::Error)]
pub enum CompressionError {
    #[error("decompression failed: {0}")]
    DecompressFailed(String),
    #[error("unknown compression id: {0}")]
    UnknownCodec(u8),
}

// ---------------------------------------------------------------------------
// Zstd codec
// ---------------------------------------------------------------------------

#[cfg(feature = "compression-zstd")]
pub struct ZstdCodec {
    /// Compression level for bulk payloads (images).
    bulk_level: i32,
    /// Compression level for frames (latency-sensitive).
    frame_level: i32,
}

#[cfg(feature = "compression-zstd")]
impl ZstdCodec {
    /// Create a new zstd codec with sensible defaults.
    ///
    /// - `bulk_level`: 3 (good ratio for image data)
    /// - `frame_level`: 1 (fastest, still worthwhile)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bulk_level: 3,
            frame_level: 1,
        }
    }

    /// Create with custom levels.
    #[must_use]
    pub const fn with_levels(bulk_level: i32, frame_level: i32) -> Self {
        Self {
            bulk_level,
            frame_level,
        }
    }

    /// Create with a single level used for bulk payloads (images).
    /// Frame-level compression always uses level 1 for low latency.
    #[must_use]
    pub const fn with_level(level: i32) -> Self {
        Self {
            bulk_level: level,
            frame_level: 1,
        }
    }
}

#[cfg(feature = "compression-zstd")]
impl Default for ZstdCodec {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "compression-zstd")]
impl CompressionCodec for ZstdCodec {
    fn id(&self) -> CompressionId {
        CompressionId::Zstd
    }

    fn compress(&self, input: &[u8], hint: CompressionHint) -> Option<Vec<u8>> {
        let level = match hint {
            CompressionHint::BulkPayload => self.bulk_level,
            CompressionHint::Frame => self.frame_level,
        };
        let compressed = zstd::bulk::compress(input, level).ok()?;
        // Only use compressed output if it actually saves space.
        if compressed.len() < input.len() {
            Some(compressed)
        } else {
            None
        }
    }

    fn decompress(&self, input: &[u8]) -> Result<Vec<u8>, CompressionError> {
        decompress_zstd(input, MAX_DECOMPRESSED_SIZE)
    }

    fn threshold(&self, hint: CompressionHint) -> usize {
        match hint {
            CompressionHint::BulkPayload => 4096,
            CompressionHint::Frame => 256,
        }
    }
}

// ---------------------------------------------------------------------------
// LZ4 codec
// ---------------------------------------------------------------------------

#[cfg(feature = "compression-lz4")]
pub struct Lz4Codec;

#[cfg(feature = "compression-lz4")]
impl Lz4Codec {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(feature = "compression-lz4")]
impl Default for Lz4Codec {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "compression-lz4")]
impl CompressionCodec for Lz4Codec {
    fn id(&self) -> CompressionId {
        CompressionId::Lz4
    }

    fn compress(&self, input: &[u8], _hint: CompressionHint) -> Option<Vec<u8>> {
        let compressed = lz4_flex::compress_prepend_size(input);
        if compressed.len() < input.len() {
            Some(compressed)
        } else {
            None
        }
    }

    fn decompress(&self, input: &[u8]) -> Result<Vec<u8>, CompressionError> {
        decompress_lz4(input, MAX_DECOMPRESSED_SIZE)
    }

    fn threshold(&self, hint: CompressionHint) -> usize {
        match hint {
            CompressionHint::BulkPayload => 4096,
            CompressionHint::Frame => 256,
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Compress `data` using the given codec if the data is above the threshold
/// and compression is beneficial.  Returns `(output_bytes, compression_id)`.
///
/// If the codec is `None`, data is below the threshold, or compression
/// doesn't reduce size, returns the original data with `CompressionId::None`.
#[must_use]
pub fn compress_if_worthwhile(
    codec: Option<&dyn CompressionCodec>,
    data: &[u8],
    hint: CompressionHint,
) -> (Vec<u8>, CompressionId) {
    let Some(codec) = codec else {
        return (data.to_vec(), CompressionId::None);
    };
    if data.len() < codec.threshold(hint) {
        return (data.to_vec(), CompressionId::None);
    }
    codec.compress(data, hint).map_or_else(
        || (data.to_vec(), CompressionId::None),
        |compressed| (compressed, codec.id()),
    )
}

/// Largest output any codec here produces (64 MiB). Decompressed sizes come
/// from the (untrusted) input, so every decoder refuses more before
/// allocating for it.
pub const MAX_DECOMPRESSED_SIZE: usize = 64 * 1024 * 1024;

#[cfg(feature = "compression-zstd")]
fn decompress_zstd(input: &[u8], max: usize) -> Result<Vec<u8>, CompressionError> {
    use std::io::Read as _;
    let failed = |e: std::io::Error| CompressionError::DecompressFailed(e.to_string());
    // The header's content size is untrusted: refuse an oversized one up
    // front, and never reserve more than `max` for it.
    let declared = zstd::zstd_safe::get_frame_content_size(input)
        .ok()
        .flatten()
        .and_then(|size| usize::try_from(size).ok());
    if let Some(size) = declared
        && size > max
    {
        return Err(CompressionError::DecompressFailed(format!(
            "declared size {size} exceeds {max} bytes"
        )));
    }
    let mut output = Vec::with_capacity(declared.unwrap_or(0).min(max));
    // Read at most `max + 1` bytes, so an over-long stream is detected
    // without decoding all of it.
    zstd::stream::read::Decoder::with_buffer(input)
        .map_err(failed)?
        .take(u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1))
        .read_to_end(&mut output)
        .map_err(failed)?;
    if output.len() > max {
        return Err(CompressionError::DecompressFailed(format!(
            "decompressed size exceeds {max} bytes"
        )));
    }
    Ok(output)
}

#[cfg(feature = "compression-lz4")]
fn decompress_lz4(input: &[u8], max: usize) -> Result<Vec<u8>, CompressionError> {
    // The 4-byte size prefix is untrusted: check it before the decoder
    // allocates a buffer of that size.
    let (size, body) = lz4_flex::block::uncompressed_size(input)
        .map_err(|e| CompressionError::DecompressFailed(e.to_string()))?;
    if size > max {
        return Err(CompressionError::DecompressFailed(format!(
            "declared size {size} exceeds {max} bytes"
        )));
    }
    lz4_flex::decompress(body, size).map_err(|e| CompressionError::DecompressFailed(e.to_string()))
}

/// Decompress `data` based on the `CompressionId`, refusing output larger
/// than `max` bytes before allocating for it.
///
/// # Errors
///
/// Returns [`CompressionError::DecompressFailed`] if the data is malformed
/// or would decompress to more than `max` bytes, or
/// [`CompressionError::UnknownCodec`] if the codec is not compiled in.
pub fn decompress_by_id_bounded(
    data: &[u8],
    id: CompressionId,
    max: usize,
) -> Result<Vec<u8>, CompressionError> {
    #[cfg(not(any(feature = "compression-zstd", feature = "compression-lz4")))]
    let _ = max;
    match id {
        CompressionId::None => {
            if data.len() > max {
                return Err(CompressionError::DecompressFailed(format!(
                    "size exceeds {max} bytes"
                )));
            }
            Ok(data.to_vec())
        }
        #[cfg(feature = "compression-zstd")]
        CompressionId::Zstd => decompress_zstd(data, max),
        #[cfg(feature = "compression-lz4")]
        CompressionId::Lz4 => decompress_lz4(data, max),
        #[allow(unreachable_patterns)]
        other => Err(CompressionError::UnknownCodec(other as u8)),
    }
}

/// Decompress `data` based on the `CompressionId`.  Returns the original
/// bytes if `id` is `None`.
///
/// # Errors
///
/// Returns [`CompressionError::DecompressFailed`] if the codec fails to
/// decompress the data, or [`CompressionError::UnknownCodec`] if the
/// compression feature for the given `id` is not compiled in.
pub fn decompress_by_id(data: &[u8], id: CompressionId) -> Result<Vec<u8>, CompressionError> {
    match id {
        CompressionId::None => Ok(data.to_vec()),
        #[cfg(feature = "compression-zstd")]
        CompressionId::Zstd => ZstdCodec::new().decompress(data),
        #[cfg(feature = "compression-lz4")]
        CompressionId::Lz4 => Lz4Codec::new().decompress(data),
        #[allow(unreachable_patterns)]
        other => Err(CompressionError::UnknownCodec(other as u8)),
    }
}

/// Resolve a `CompressionId` into a boxed codec instance, or `None` if the
/// id is `None` or the required feature is not compiled in.
#[must_use]
pub fn resolve_codec(id: CompressionId) -> Option<Box<dyn CompressionCodec>> {
    match id {
        CompressionId::None => None,
        #[cfg(feature = "compression-zstd")]
        CompressionId::Zstd => Some(Box::new(ZstdCodec::new())),
        #[cfg(feature = "compression-lz4")]
        CompressionId::Lz4 => Some(Box::new(Lz4Codec::new())),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// Return the default payload compression codec (best available).
///
/// Prefers zstd (better ratio) for bulk payloads, falls back to lz4.
#[must_use]
pub fn default_payload_codec() -> Option<Box<dyn CompressionCodec>> {
    #[cfg(feature = "compression-zstd")]
    {
        return Some(Box::new(ZstdCodec::new()));
    }
    #[cfg(all(feature = "compression-lz4", not(feature = "compression-zstd")))]
    {
        return Some(Box::new(Lz4Codec::new()));
    }
    #[allow(unreachable_code)]
    None
}

/// Return the default frame compression codec (fastest available).
///
/// Prefers lz4 (lower latency) for per-frame compression, falls back to zstd.
#[must_use]
pub fn default_frame_codec() -> Option<Box<dyn CompressionCodec>> {
    #[cfg(feature = "compression-lz4")]
    {
        return Some(Box::new(Lz4Codec::new()));
    }
    #[cfg(all(feature = "compression-zstd", not(feature = "compression-lz4")))]
    {
        return Some(Box::new(ZstdCodec::new()));
    }
    #[allow(unreachable_code)]
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "compression-zstd")]
    #[test]
    fn zstd_roundtrip() {
        let codec = ZstdCodec::new();
        // Compressible data (repeated pattern).
        let data = vec![42u8; 8192];
        let compressed = codec
            .compress(&data, CompressionHint::BulkPayload)
            .expect("should compress");
        assert!(compressed.len() < data.len());
        let decompressed = codec.decompress(&compressed).expect("should decompress");
        assert_eq!(decompressed, data);
    }

    #[cfg(feature = "compression-zstd")]
    #[test]
    fn zstd_below_threshold_skipped_by_helper() {
        let codec = ZstdCodec::new();
        let small = vec![1u8; 100]; // below 4096 threshold
        let (output, id) =
            compress_if_worthwhile(Some(&codec), &small, CompressionHint::BulkPayload);
        assert_eq!(id, CompressionId::None);
        assert_eq!(output, small);
    }

    #[cfg(feature = "compression-lz4")]
    #[test]
    fn lz4_roundtrip() {
        let codec = Lz4Codec::new();
        let data = vec![42u8; 8192];
        let compressed = codec
            .compress(&data, CompressionHint::Frame)
            .expect("should compress");
        assert!(compressed.len() < data.len());
        let decompressed = codec.decompress(&compressed).expect("should decompress");
        assert_eq!(decompressed, data);
    }

    #[cfg(feature = "compression-lz4")]
    #[test]
    fn lz4_below_threshold_skipped_by_helper() {
        let codec = Lz4Codec::new();
        let small = vec![1u8; 100];
        let (output, id) = compress_if_worthwhile(Some(&codec), &small, CompressionHint::Frame);
        assert_eq!(id, CompressionId::None);
        assert_eq!(output, small);
    }

    #[test]
    fn no_codec_returns_original() {
        let data = vec![42u8; 8192];
        let (output, id) = compress_if_worthwhile(None, &data, CompressionHint::BulkPayload);
        assert_eq!(id, CompressionId::None);
        assert_eq!(output, data);
    }

    #[test]
    fn decompress_none_returns_original() {
        let data = vec![1, 2, 3, 4];
        let result = decompress_by_id(&data, CompressionId::None).unwrap();
        assert_eq!(result, data);
    }

    #[cfg(feature = "compression-zstd")]
    #[test]
    fn decompress_by_id_zstd_roundtrip() {
        let data = vec![42u8; 8192];
        let compressed = ZstdCodec::new()
            .compress(&data, CompressionHint::BulkPayload)
            .unwrap();
        let decompressed = decompress_by_id(&compressed, CompressionId::Zstd).unwrap();
        assert_eq!(decompressed, data);
    }

    #[cfg(feature = "compression-lz4")]
    #[test]
    fn decompress_by_id_lz4_roundtrip() {
        let data = vec![42u8; 8192];
        let compressed = Lz4Codec::new()
            .compress(&data, CompressionHint::BulkPayload)
            .unwrap();
        let decompressed = decompress_by_id(&compressed, CompressionId::Lz4).unwrap();
        assert_eq!(decompressed, data);
    }

    #[test]
    fn compression_id_from_byte() {
        assert_eq!(CompressionId::from_byte(0), Some(CompressionId::None));
        assert_eq!(CompressionId::from_byte(1), Some(CompressionId::Zstd));
        assert_eq!(CompressionId::from_byte(2), Some(CompressionId::Lz4));
        assert_eq!(CompressionId::from_byte(255), None);
    }
}
