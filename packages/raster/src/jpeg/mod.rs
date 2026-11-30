//! Baseline and progressive JPEG decoding (ITU T.81 Huffman-coded, 8-bit).
//!
//! Grayscale files decode to one channel; every other color space (YCbCr,
//! RGB, CMYK and Adobe YCCK) decodes to RGB. Arithmetic coding, 12-bit and
//! lossless frames are rejected; EXIF orientation is not applied.
//!
//! Untrusted input never panics. Header parsing allocates nothing that depends
//! on the image; decoding allocates (fallibly) a constant multiple of the
//! output's size. Damaged entropy-coded data still yields an image: what a
//! damaged stream does not reach is mid-gray.

mod bits;
mod frame;
mod huffman;
mod idct;
mod markers;
mod output;
mod reader;
mod scan;
#[cfg(test)]
mod tests;
mod zigzag;

use frame::{ColorSpace, Frame};

/// A JPEG whose headers have been read, ready to decode.
pub struct Decoder<'a> {
    frame: Box<Frame<'a>>,
}

impl<'a> Decoder<'a> {
    /// Read the headers of `bytes`, rejecting frames wider than `max_width`
    /// or taller than `max_height`.
    ///
    /// # Errors
    /// Returns an error for malformed or unsupported files and exceeded limits.
    pub fn new(bytes: &'a [u8], max_width: u32, max_height: u32) -> Result<Self, String> {
        let limit = |n: u32| usize::try_from(n).unwrap_or(usize::MAX);
        let mut frame = Box::new(Frame::new(bytes, limit(max_width), limit(max_height)));
        frame.read_headers()?;
        frame.output = if frame.input == ColorSpace::Luma {
            ColorSpace::Luma
        } else {
            ColorSpace::Rgb
        };
        Ok(Self { frame })
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.frame.width as u32 // At most u16::MAX.
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.frame.height as u32 // At most u16::MAX.
    }

    /// Output channels: 1 (grayscale) or 3 (RGB).
    #[must_use]
    pub fn channels(&self) -> u8 {
        if self.frame.output == ColorSpace::Luma {
            1
        } else {
            3
        }
    }

    /// Bytes [`decode_into`](Self::decode_into) writes.
    #[must_use]
    pub fn output_len(&self) -> usize {
        self.frame.width * self.frame.height * usize::from(self.channels())
    }

    /// Decode into the first [`output_len`](Self::output_len) bytes of `out`,
    /// as tightly packed rows of [`channels`](Self::channels) samples.
    ///
    /// # Errors
    /// Returns an error when `out` is too short or the file cannot be decoded.
    pub fn decode_into(mut self, out: &mut [u8]) -> Result<(), String> {
        let out = out
            .get_mut(..self.output_len())
            .ok_or("JPEG output buffer is too small")?;
        if self.frame.progressive {
            self.frame.decode_progressive(out)
        } else {
            self.frame.decode_sequential(out)
        }
    }
}
