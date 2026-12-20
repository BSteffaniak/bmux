//! PNG encoding: whole-byte samples, adaptive row filters, one IDAT run.

use switchy_deflate::checksum::Crc32;
use switchy_deflate::{Deflater, Format, Level};

use super::filter::filter_adaptive;
use super::{Layout, SIGNATURE};

/// How hard to compress the image data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// Run-length coding of filtered rows: fast, and small for flat or synthetic images.
    Fast,
    /// Full LZ77 search: slower, smaller for detailed images.
    Balanced,
}

impl Compression {
    const fn level(self) -> Level {
        match self {
            Self::Fast => Level::RunLength,
            Self::Balanced => Level::Balanced,
        }
    }
}

/// How rows are filtered and compressed: adaptively and with `Compression`, or stored as
/// they are (when compression would not pay).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Compressed(Compression),
    Stored,
}

/// Why an image could not be encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    /// Zero or unrepresentable dimensions.
    Dimensions,
    /// A row or image of the wrong length.
    Length,
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Dimensions => "invalid PNG dimensions",
            Self::Length => "PNG sample data has the wrong length",
        })
    }
}

impl std::error::Error for EncodeError {}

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
    layout: Layout,
    width: usize,
    rows_left: u32,
    stored: bool,
    deflater: Deflater,
    prev: Vec<u8>,
    filtered: Vec<u8>,
    pending: Vec<u8>,
    chunk_size: usize,
}

impl RowEncoder {
    /// Start a PNG, writing its signature and header to `out`.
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
        Self::start(
            width,
            height,
            layout,
            Mode::Compressed(compression),
            chunk_size,
            out,
        )
    }

    fn start(
        width: u32,
        height: u32,
        layout: Layout,
        mode: Mode,
        chunk_size: usize,
        out: &mut Vec<u8>,
    ) -> Result<Self, EncodeError> {
        let row = (width as usize)
            .checked_mul(layout.bytes_per_pixel())
            .ok_or(EncodeError::Dimensions)?;
        if width == 0 || height == 0 || width > 0x7fff_ffff || height > 0x7fff_ffff {
            return Err(EncodeError::Dimensions);
        }
        out.extend_from_slice(&SIGNATURE);
        let mut header = [0_u8; 13];
        header[..4].copy_from_slice(&width.to_be_bytes());
        header[4..8].copy_from_slice(&height.to_be_bytes());
        header[8] = if layout.sixteen_bit { 16 } else { 8 };
        header[9] = layout.color.code();
        chunk(out, b"IHDR", &header);
        let expected = (row as u64 + 1).saturating_mul(u64::from(height));
        Ok(Self {
            layout,
            width: row,
            rows_left: height,
            stored: mode == Mode::Stored,
            deflater: Deflater::with_expected_size(
                Format::Zlib,
                match mode {
                    Mode::Compressed(compression) => compression.level(),
                    Mode::Stored => Level::Store,
                },
                usize::try_from(expected).unwrap_or(usize::MAX),
            ),
            prev: vec![0; row],
            filtered: vec![0; row + 1],
            pending: Vec::with_capacity(
                usize::try_from(expected / 4)
                    .unwrap_or(usize::MAX)
                    .min(chunk_size.saturating_add(64))
                    .min(1 << 24),
            ),
            chunk_size: chunk_size.clamp(1, 0x7fff_ffff),
        })
    }

    /// Filter, compress and (once a chunk's worth is ready) write one row.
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
            let bpp = self.layout.bytes_per_pixel();
            self.filtered[0] = filter_adaptive(bpp, &self.prev, row, &mut self.filtered[1..]);
        }
        self.deflater.write(&self.filtered, &mut self.pending);
        self.prev.copy_from_slice(row);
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

/// Encode tightly packed samples in `layout` as one PNG (stored, unfiltered, should
/// compression make the image data larger).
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
    let compressed = encode_rows(
        width,
        height,
        layout,
        samples,
        Mode::Compressed(compression),
    )?;
    // Signature, IHDR, one IDAT chunk's framing and IEND.
    let image_data = compressed.len() - (8 + 25 + 12 + 12);
    let raw = (width as usize * layout.bytes_per_pixel() + 1) * height as usize;
    if image_data > switchy_deflate::stored_size(Format::Zlib, raw) {
        return encode_rows(width, height, layout, samples, Mode::Stored);
    }
    Ok(compressed)
}

fn encode_rows(
    width: u32,
    height: u32,
    layout: Layout,
    samples: &[u8],
    mode: Mode,
) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::with_capacity(samples.len() / 2 + 64);
    let mut encoder = RowEncoder::start(width, height, layout, mode, usize::MAX, &mut out)?;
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
