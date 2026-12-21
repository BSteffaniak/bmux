//! PNG encoding (PNG 3rd edition, sections 7-12): every color type and bit depth, palettes
//! and transparency, adaptive row filters and zlib compression through `switchy_deflate`.
//!
//! Output is a pure function of the input and options: the same pixels always encode to
//! the same bytes.

use switchy_deflate::checksum::Crc32;
use switchy_deflate::{Deflater, Format, Level};

use super::filter::filter_adaptive;
use super::{ColorType, Layout, SIGNATURE};

/// How hard to compress the image data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// Stored deflate blocks of unfiltered rows: no compression at all.
    Stored,
    /// Run-length coding of filtered rows: fast, and small for flat or synthetic images.
    Fast,
    /// Full LZ77 search: slower, smaller for detailed images.
    Balanced,
    /// The longest LZ77 search: the smallest output, at several times `Balanced`'s cost.
    Best,
}

impl Compression {
    /// The compression nearest zlib's numeric `level`: 0 stores, 1-3 are `Fast`, 4-6
    /// `Balanced` and 7 and above `Best`.
    #[must_use]
    pub const fn from_level(level: u8) -> Self {
        match level {
            0 => Self::Stored,
            1..=3 => Self::Fast,
            4..=6 => Self::Balanced,
            _ => Self::Best,
        }
    }

    const fn level(self) -> Level {
        match self {
            Self::Stored => Level::Store,
            Self::Fast => Level::RunLength,
            Self::Balanced => Level::Balanced,
            Self::Best => Level::Best,
        }
    }
}

/// Why an image could not be encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    /// Zero or unrepresentable dimensions.
    Dimensions,
    /// A row or image of the wrong length.
    Length,
    /// A bit depth the color type does not allow, or a palette or transparency the image
    /// cannot carry.
    Format,
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Dimensions => "invalid PNG dimensions",
            Self::Length => "PNG sample data has the wrong length",
            Self::Format => "invalid PNG color type, bit depth, palette or transparency",
        })
    }
}

impl std::error::Error for EncodeError {}

/// What an encoded image holds: its color type and bit depth, and the palette and
/// transparency chunks written ahead of the image data.
///
/// Samples are packed as PNG stores them (section 7.2): rows start on byte boundaries,
/// sub-byte samples fill each byte from its most significant bit, and sixteen-bit samples
/// are big-endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSpec<'a> {
    pub color: ColorType,
    /// Bits per sample (per palette index for indexed images): 1, 2, 4, 8 or 16 as the
    /// color type allows.
    pub bit_depth: u8,
    /// The PLTE entries: required (1 to `2^bit_depth`, at most 256) for indexed images, and
    /// written as a suggested palette for RGB images when present.
    pub palette: &'a [[u8; 3]],
    /// tRNS alpha for the first palette entries of an indexed image (the rest are opaque).
    pub palette_alpha: &'a [u8],
    /// tRNS for gray (`[gray, _, _]`) and RGB images: the one sample value that is fully
    /// transparent, within the bit depth.
    pub transparent: Option<[u16; 3]>,
}

impl ImageSpec<'_> {
    /// An image of `color` at `bit_depth`, with no palette or transparency.
    #[must_use]
    pub const fn new(color: ColorType, bit_depth: u8) -> Self {
        Self {
            color,
            bit_depth,
            palette: &[],
            palette_alpha: &[],
            transparent: None,
        }
    }

    /// The whole-byte image `layout` describes (eight or sixteen bits per sample).
    #[must_use]
    pub const fn from_layout(layout: Layout) -> Self {
        Self::new(layout.color, if layout.sixteen_bit { 16 } else { 8 })
    }

    /// Bytes in one packed row of `width` pixels, if addressable.
    #[must_use]
    pub fn row_bytes(&self, width: u32) -> Option<usize> {
        let bits = u64::from(width)
            .checked_mul(self.color.channels() as u64)?
            .checked_mul(u64::from(self.bit_depth))?;
        usize::try_from(bits.div_ceil(8)).ok()
    }

    /// Bytes per complete pixel for filtering (PNG 9.2): one for pixels under a byte.
    const fn filter_bpp(&self) -> usize {
        let bits = self.color.channels() * self.bit_depth as usize;
        if bits < 8 { 1 } else { bits / 8 }
    }

    fn validate(&self) -> Result<(), EncodeError> {
        if !self.color.allows_depth(self.bit_depth) {
            return Err(EncodeError::Format);
        }
        let max_sample = (1_u32 << self.bit_depth) - 1;
        let palette_ok = match self.color {
            ColorType::Indexed => {
                !self.palette.is_empty()
                    && self.palette.len() <= 256
                    && self.palette.len() as u32 <= max_sample + 1
                    && self.palette_alpha.len() <= self.palette.len()
                    && self.transparent.is_none()
            }
            ColorType::Rgb => self.palette.len() <= 256 && self.palette_alpha.is_empty(),
            _ => self.palette.is_empty() && self.palette_alpha.is_empty(),
        };
        let transparent_ok = match (self.color, self.transparent) {
            (_, None) => true,
            (ColorType::Gray, Some([gray, _, _])) => u32::from(gray) <= max_sample,
            (ColorType::Rgb, Some(rgb)) => rgb.iter().all(|&v| u32::from(v) <= max_sample),
            _ => false,
        };
        if palette_ok && transparent_ok {
            Ok(())
        } else {
            Err(EncodeError::Format)
        }
    }

    /// PLTE and tRNS, between IHDR and the image data (PNG 5.6).
    fn write_chunks(&self, out: &mut Vec<u8>) {
        if !self.palette.is_empty() {
            chunk(out, b"PLTE", self.palette.as_flattened());
        }
        if !self.palette_alpha.is_empty() {
            chunk(out, b"tRNS", self.palette_alpha);
        }
        match (self.color, self.transparent) {
            (ColorType::Gray, Some([gray, _, _])) => chunk(out, b"tRNS", &gray.to_be_bytes()),
            (ColorType::Rgb, Some([r, g, b])) => {
                let mut data = [0; 6];
                data[..2].copy_from_slice(&r.to_be_bytes());
                data[2..4].copy_from_slice(&g.to_be_bytes());
                data[4..].copy_from_slice(&b.to_be_bytes());
                chunk(out, b"tRNS", &data);
            }
            _ => {}
        }
    }
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = Crc32::new();
    crc.update(&out[start..]);
    out.extend_from_slice(&crc.finish().to_be_bytes());
}

/// An encoder taking one row at a time and writing the PNG as it goes: image data leaves in
/// IDAT chunks of at most `chunk_size` bytes as soon as that much is compressed.
pub struct RowEncoder {
    bpp: usize,
    width: usize,
    rows_left: u32,
    stored: bool,
    deflater: Deflater,
    prev: Vec<u8>,
    filtered: Vec<u8>,
    scratch: Vec<u8>,
    pending: Vec<u8>,
    chunk_size: usize,
}

impl RowEncoder {
    /// Start a whole-byte PNG in `layout`, writing its signature and header to `out`.
    ///
    /// # Errors
    /// Fails for zero dimensions or a row too large to address.
    pub fn new(
        width: u32,
        height: u32,
        layout: Layout,
        compression: Compression,
        chunk_size: usize,
        out: &mut Vec<u8>,
    ) -> Result<Self, EncodeError> {
        Self::with_spec(
            width,
            height,
            &ImageSpec::from_layout(layout),
            compression,
            chunk_size,
            out,
        )
    }

    /// Start a PNG as `spec` describes, writing its signature, header, palette and
    /// transparency to `out`.
    ///
    /// # Errors
    /// Fails for zero dimensions, a row too large to address, or an invalid `spec`.
    pub fn with_spec(
        width: u32,
        height: u32,
        spec: &ImageSpec<'_>,
        compression: Compression,
        chunk_size: usize,
        out: &mut Vec<u8>,
    ) -> Result<Self, EncodeError> {
        spec.validate()?;
        if width == 0 || height == 0 || width > 0x7fff_ffff || height > 0x7fff_ffff {
            return Err(EncodeError::Dimensions);
        }
        let row = spec
            .row_bytes(width)
            .filter(|&row| row < isize::MAX as usize)
            .ok_or(EncodeError::Dimensions)?;
        out.extend_from_slice(&SIGNATURE);
        let mut header = [0_u8; 13];
        header[..4].copy_from_slice(&width.to_be_bytes());
        header[4..8].copy_from_slice(&height.to_be_bytes());
        header[8] = spec.bit_depth;
        header[9] = spec.color.code();
        chunk(out, b"IHDR", &header);
        spec.write_chunks(out);
        let expected = (row as u64 + 1).saturating_mul(u64::from(height));
        let stored = compression == Compression::Stored;
        let filter_row = if stored { 0 } else { row };
        Ok(Self {
            bpp: spec.filter_bpp(),
            width: row,
            rows_left: height,
            stored,
            deflater: Deflater::with_expected_size(
                Format::Zlib,
                compression.level(),
                usize::try_from(expected).unwrap_or(usize::MAX),
            ),
            prev: vec![0; filter_row],
            filtered: vec![0; row + 1],
            scratch: vec![0; filter_row],
            pending: Vec::with_capacity(
                usize::try_from(expected / 4)
                    .unwrap_or(usize::MAX)
                    .min(chunk_size.saturating_add(64))
                    .min(1 << 24),
            ),
            chunk_size: chunk_size.clamp(1, 0x7fff_ffff),
        })
    }

    /// Filter, compress and (once a chunk's worth is ready) write one packed row.
    ///
    /// # Errors
    /// Fails for a row of the wrong length or one past the image's height.
    pub fn write_row(&mut self, row: &[u8], out: &mut Vec<u8>) -> Result<(), EncodeError> {
        if row.len() != self.width || self.rows_left == 0 {
            return Err(EncodeError::Length);
        }
        if self.stored {
            self.filtered[0] = 0;
            self.filtered[1..].copy_from_slice(row);
        } else {
            self.filtered[0] = filter_adaptive(
                self.bpp,
                &self.prev,
                row,
                &mut self.filtered[1..],
                &mut self.scratch,
            );
            self.prev.copy_from_slice(row);
        }
        self.deflater.write(&self.filtered, &mut self.pending);
        self.rows_left -= 1;
        while self.pending.len() >= self.chunk_size {
            let rest = self.pending.split_off(self.chunk_size);
            chunk(out, b"IDAT", &self.pending);
            self.pending = rest;
        }
        Ok(())
    }

    /// Write the rest of the image data and the end of the PNG.
    ///
    /// # Errors
    /// Fails if rows are missing.
    pub fn finish(mut self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        if self.rows_left != 0 {
            return Err(EncodeError::Length);
        }
        self.deflater.finish(&mut self.pending);
        for piece in self.pending.chunks(self.chunk_size) {
            chunk(out, b"IDAT", piece);
        }
        chunk(out, b"IEND", &[]);
        Ok(())
    }
}

/// Encode tightly packed whole-byte samples in `layout` as one PNG (stored, unfiltered,
/// should compression make the image data larger).
///
/// # Errors
/// Fails for zero dimensions or sample data of the wrong length.
pub fn encode(
    width: u32,
    height: u32,
    layout: Layout,
    samples: &[u8],
    compression: Compression,
) -> Result<Vec<u8>, EncodeError> {
    encode_image(
        width,
        height,
        &ImageSpec::from_layout(layout),
        samples,
        compression,
    )
}

/// Encode packed rows as `spec` describes as one PNG (stored, unfiltered, should
/// compression make the image data larger).
///
/// # Errors
/// Fails for zero dimensions, sample data of the wrong length, or an invalid `spec`.
pub fn encode_image(
    width: u32,
    height: u32,
    spec: &ImageSpec<'_>,
    samples: &[u8],
    compression: Compression,
) -> Result<Vec<u8>, EncodeError> {
    let row = spec.row_bytes(width).ok_or(EncodeError::Dimensions)?;
    if row.checked_mul(height as usize) != Some(samples.len()) {
        return Err(EncodeError::Length);
    }
    let compressed = encode_rows(width, height, spec, samples, compression)?;
    if compression == Compression::Stored {
        return Ok(compressed);
    }
    // Signature, IHDR, palette and transparency, one IDAT chunk's framing and IEND.
    let mut chunks = Vec::new();
    spec.write_chunks(&mut chunks);
    let image_data = compressed.len() - (8 + 25 + chunks.len() + 12 + 12);
    if image_data > switchy_deflate::stored_size(Format::Zlib, (row + 1) * height as usize) {
        return encode_rows(width, height, spec, samples, Compression::Stored);
    }
    Ok(compressed)
}

fn encode_rows(
    width: u32,
    height: u32,
    spec: &ImageSpec<'_>,
    samples: &[u8],
    compression: Compression,
) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::with_capacity(samples.len() / 2 + 64);
    let mut encoder =
        RowEncoder::with_spec(width, height, spec, compression, usize::MAX, &mut out)?;
    let row = encoder.width;
    if samples.len() != row * height as usize {
        return Err(EncodeError::Length);
    }
    for line in samples.chunks_exact(row) {
        encoder.write_row(line, &mut out)?;
    }
    encoder.finish(&mut out)?;
    Ok(out)
}
