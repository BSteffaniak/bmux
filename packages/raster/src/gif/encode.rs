//! GIF89a encoding: palettized frames, each with its own colour table.

use std::collections::BTreeSet;
use std::io::Write;

use super::neuquant::NeuQuant;
use super::{Disposal, FrameInfo, lzw};

/// How many times a viewer plays the animation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repeat {
    /// Play this many extra times; zero writes no loop extension at all.
    Finite(u16),
    /// Loop forever.
    Infinite,
}

/// Why a frame could not be encoded.
#[derive(Debug)]
pub enum EncodeError {
    /// A palette had more than 256 colours.
    TooManyColors,
    /// A frame had no palette and the image no global one.
    MissingPalette,
    /// The pixel buffer was smaller than the frame or the parameters were out of range.
    InvalidInput(&'static str),
    /// The writer failed.
    Io(std::io::Error),
}

impl core::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooManyColors => f.write_str("the image has too many colors"),
            Self::MissingPalette => {
                f.write_str("the GIF format requires a color palette but none was given")
            }
            Self::InvalidInput(message) => f.write_str(message),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for EncodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for EncodeError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// A frame of palette indices, ready to encode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedFrame {
    /// Placement, timing, disposal and transparency. `interlaced` only sets the
    /// descriptor flag; `indices` are written in the order given.
    pub info: FrameInfo,
    /// RGB triples for this frame; `None` uses the global palette.
    pub palette: Option<Vec<u8>>,
    /// One palette index per pixel, row by row.
    pub indices: Vec<u8>,
}

impl IndexedFrame {
    /// Palettize RGBA pixels: an exact palette (sorted by colour) when there are at
    /// most 256 distinct colours, otherwise a NeuQuant palette trained on every
    /// `sample_factor`-th pixel (1 to 30; 1 is best, 10 a good compromise).
    ///
    /// Alpha is reduced to one bit in place: non-zero becomes opaque, and every
    /// transparent pixel takes the colour of the first one, which becomes the
    /// transparent index.
    ///
    /// # Errors
    /// Returns an error if `rgba` is not `width * height` pixels or `sample_factor`
    /// is out of range.
    pub fn from_rgba(
        width: u16,
        height: u16,
        rgba: &mut [u8],
        sample_factor: i32,
    ) -> Result<Self, EncodeError> {
        if usize::from(width) * usize::from(height) * 4 != rgba.len() {
            return Err(EncodeError::InvalidInput(
                "too much or too little pixel data for the given width and height",
            ));
        }
        if !(1..=30).contains(&sample_factor) {
            return Err(EncodeError::InvalidInput(
                "the sample factor must be between 1 and 30",
            ));
        }
        let mut transparent: Option<[u8; 4]> = None;
        for pixel in rgba.as_chunks_mut::<4>().0 {
            if pixel[3] != 0 {
                pixel[3] = 0xff;
            } else if let Some(color) = transparent {
                *pixel = color;
            } else {
                transparent = Some(*pixel);
            }
        }
        let pixels = rgba.as_chunks::<4>().0;
        let info = FrameInfo {
            left: 0,
            top: 0,
            width,
            height,
            delay: 0,
            dispose: Disposal::Keep,
            transparent: None,
            interlaced: false,
            needs_user_input: false,
        };

        // Colours as big-endian words keep (r, g, b, a) order and compare in one step.
        let key = u32::from_be_bytes;
        let mut colors = BTreeSet::new();
        let mut previous = None;
        for &pixel in pixels {
            // Runs of one colour are common; inserting a present colour changes nothing.
            if previous == Some(pixel) {
                continue;
            }
            previous = Some(pixel);
            if colors.insert(key(pixel)) && colors.len() > 256 {
                let quant = NeuQuant::new(sample_factor, 256, rgba);
                // NeuQuant's palette has 256 entries, so every index fits a byte.
                let index = |pixel: [u8; 4]| u8::try_from(quant.index_of(pixel)).unwrap_or(0);
                return Ok(Self {
                    info: FrameInfo {
                        transparent: transparent.map(index),
                        ..info
                    },
                    palette: Some(quant.color_map_rgb()),
                    indices: map_runs(pixels, index),
                });
            }
        }

        // Sorted by (r, g, b, a); colours differing only in alpha get separate entries.
        let colors: Vec<u32> = colors.into_iter().collect();
        let palette = colors
            .iter()
            .flat_map(|&c| {
                let [r, g, b, _] = c.to_be_bytes();
                [r, g, b]
            })
            .collect();
        // At most 256 colours, so every position fits a byte.
        let index = |pixel: [u8; 4]| {
            colors
                .binary_search(&key(pixel))
                .map_or(0, |at| u8::try_from(at).unwrap_or(0))
        };
        Ok(Self {
            info: FrameInfo {
                transparent: transparent.map(index),
                ..info
            },
            palette: Some(palette),
            indices: map_runs(pixels, index),
        })
    }
}

/// Map each pixel to its index, looking up a run of equal pixels once.
fn map_runs(pixels: &[[u8; 4]], index: impl Fn([u8; 4]) -> u8) -> Vec<u8> {
    let mut previous = None;
    pixels
        .iter()
        .map(|&pixel| match previous {
            Some((last, found)) if last == pixel => found,
            _ => {
                let found = index(pixel);
                previous = Some((pixel, found));
                found
            }
        })
        .collect()
}

/// Writes a GIF89a stream: the header on creation, frames, then the trailer on [`Encoder::finish`].
pub struct Encoder<W: Write> {
    writer: W,
    has_global_palette: bool,
    /// Compressed image data of the frame being written.
    buffer: Vec<u8>,
}

impl<W: Write> Encoder<W> {
    /// Write the header for a `width` x `height` logical screen, with `global_palette`
    /// (RGB triples; empty for none).
    ///
    /// # Errors
    /// Returns an error if the palette has more than 256 colours or writing fails.
    pub fn new(
        mut writer: W,
        width: u16,
        height: u16,
        global_palette: &[u8],
    ) -> Result<Self, EncodeError> {
        let table = ColorTable::new(global_palette)?;
        let mut header = [0; 13];
        header[..6].copy_from_slice(b"GIF89a");
        header[6..8].copy_from_slice(&width.to_le_bytes());
        header[8..10].copy_from_slice(&height.to_le_bytes());
        // A table is always written, padded to two entries even when empty; the
        // colour resolution repeats its size.
        header[10] = 0x80 | table.size_flag | (table.size_flag << 4);
        writer.write_all(&header)?;
        table.write(&mut writer)?;
        Ok(Self {
            writer,
            has_global_palette: !table.colors.is_empty(),
            buffer: Vec::new(),
        })
    }

    /// Write the NETSCAPE2.0 loop extension (none for `Finite(0)`).
    ///
    /// # Errors
    /// Returns an error if writing fails.
    pub fn set_repeat(&mut self, repeat: Repeat) -> Result<(), EncodeError> {
        let count = match repeat {
            Repeat::Finite(0) => return Ok(()),
            Repeat::Finite(count) => count,
            Repeat::Infinite => 0,
        };
        let mut block = [0; 19];
        block[..3].copy_from_slice(&[0x21, 0xff, 11]);
        block[3..14].copy_from_slice(b"NETSCAPE2.0");
        block[14..16].copy_from_slice(&[3, 1]);
        block[16..18].copy_from_slice(&count.to_le_bytes());
        self.writer.write_all(&block)?;
        Ok(())
    }

    /// Write a graphic control extension, the image descriptor, the frame's palette
    /// and its compressed indices.
    ///
    /// # Errors
    /// Returns an error if the frame has fewer indices than pixels, no usable
    /// palette, or writing fails.
    pub fn write_frame(&mut self, frame: &IndexedFrame) -> Result<(), EncodeError> {
        self.write_indexed(frame.info, frame.palette.as_deref(), &frame.indices)
    }

    /// [`Self::write_frame`] from borrowed parts: placement and timing, the frame's
    /// own palette (RGB triples; `None` for the global one) and its indices.
    ///
    /// # Errors
    /// Returns an error if there are fewer indices than pixels, no usable palette,
    /// or writing fails.
    pub fn write_indexed(
        &mut self,
        info: FrameInfo,
        palette: Option<&[u8]>,
        indices: &[u8],
    ) -> Result<(), EncodeError> {
        if indices.len() < usize::from(info.width) * usize::from(info.height) {
            return Err(EncodeError::InvalidInput(
                "frame buffer too small for dimensions",
            ));
        }
        if palette.is_none() && !self.has_global_palette {
            return Err(EncodeError::MissingPalette);
        }
        let min_size = min_code_size(indices);
        let mut buffer = core::mem::take(&mut self.buffer);
        buffer.clear();
        buffer
            .try_reserve(indices.len() / 4)
            .map_err(|_| EncodeError::InvalidInput("out of memory"))?;
        lzw::encode(indices, min_size, &mut buffer);
        let written = self.write_compressed(info, palette, min_size, &buffer);
        self.buffer = buffer;
        written
    }

    /// Write a frame whose image data is already compressed: `data` is the LZW
    /// stream for `min_code_size` (without sub-block framing).
    pub(super) fn write_compressed(
        &mut self,
        info: FrameInfo,
        palette: Option<&[u8]>,
        min_code_size: u8,
        data: &[u8],
    ) -> Result<(), EncodeError> {
        let mut flags = 0;
        if info.interlaced {
            flags |= 0b0100_0000;
        }
        let table = match palette {
            Some(palette) => {
                let table = ColorTable::new(palette)?;
                flags |= 0x80 | table.size_flag;
                Some(table)
            }
            None if self.has_global_palette => None,
            None => return Err(EncodeError::MissingPalette),
        };
        let control = u8::from(info.transparent.is_some())
            | (u8::from(info.needs_user_input) << 1)
            | (info.dispose.bits() << 2);
        let [delay_low, delay_high] = info.delay.to_le_bytes();
        let mut head = [0; 18];
        head[..8].copy_from_slice(&[
            0x21,
            0xf9,
            4,
            control,
            delay_low,
            delay_high,
            info.transparent.unwrap_or(0),
            0,
        ]);
        head[8] = 0x2c;
        head[9..11].copy_from_slice(&info.left.to_le_bytes());
        head[11..13].copy_from_slice(&info.top.to_le_bytes());
        head[13..15].copy_from_slice(&info.width.to_le_bytes());
        head[15..17].copy_from_slice(&info.height.to_le_bytes());
        head[17] = flags;
        self.writer.write_all(&head)?;
        if let Some(table) = table {
            table.write(&mut self.writer)?;
        }
        write_image_data(&mut self.writer, min_code_size, data)?;
        Ok(())
    }

    /// Write the trailer and return the writer.
    ///
    /// # Errors
    /// Returns an error if writing fails.
    pub fn finish(mut self) -> Result<W, EncodeError> {
        self.writer.write_all(&[0x3b])?;
        Ok(self.writer)
    }
}

/// The minimum code size, the compressed data in sub-blocks of up to 255 bytes,
/// and the block terminator.
fn write_image_data(writer: &mut impl Write, min_size: u8, data: &[u8]) -> std::io::Result<()> {
    let mut framed = Vec::with_capacity(data.len() + data.len() / 255 + 3);
    framed.push(min_size);
    for block in data.chunks(0xff) {
        // Chunks are at most 255 bytes.
        framed.push(u8::try_from(block.len()).unwrap_or(0xff));
        framed.extend_from_slice(block);
    }
    framed.push(0);
    writer.write_all(&framed)
}

/// The smallest LZW code size for the indices (at least 2). Scanning stops at the
/// first index above 127, which already needs all 8 bits.
pub(super) fn min_code_size(indices: &[u8]) -> u8 {
    let mut max = 0;
    for &index in indices {
        if index > max {
            max = index;
            if index > 127 {
                break;
            }
        }
    }
    let bits = (u32::from(max) + 1)
        .max(4)
        .next_power_of_two()
        .trailing_zeros();
    u8::try_from(bits).unwrap_or(8)
}

/// A colour table padded to a power of two (at least two entries).
struct ColorTable<'a> {
    colors: &'a [u8],
    padding: usize,
    size_flag: u8,
}

impl<'a> ColorTable<'a> {
    fn new(palette: &'a [u8]) -> Result<Self, EncodeError> {
        let count = palette.len() / 3;
        if count > 256 {
            return Err(EncodeError::TooManyColors);
        }
        let bits = count.clamp(2, 255).next_power_of_two().trailing_zeros() - 1;
        let size_flag = u8::try_from(bits).unwrap_or(7);
        Ok(Self {
            colors: &palette[..count * 3],
            padding: (2 << size_flag) - count,
            size_flag,
        })
    }

    fn write(&self, writer: &mut impl Write) -> std::io::Result<()> {
        writer.write_all(self.colors)?;
        for _ in 0..self.padding {
            writer.write_all(&[0, 0, 0])?;
        }
        Ok(())
    }
}
