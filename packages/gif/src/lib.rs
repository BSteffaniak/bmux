//! GIF decoding, compositing and encoding, without a codec dependency.
//!
//! - [`Decoder`] reads a GIF from a byte slice frame by frame, expanding
//!   palette indices to RGBA8 (transparent pixels keep their palette colour
//!   with alpha 0); every allocation is bounded by a memory limit.
//! - [`Compositor`] draws those frames into the screens a viewer shows:
//!   offsets, disposal (keep, background, previous) and transparency.
//! - [`AnimationEncoder`] writes RGBA animations compactly: only the
//!   rectangle that changed, unchanged pixels transparent, exact palettes
//!   wherever a frame's colours fit (otherwise a [`Quantizer`] with optional
//!   [`Dither`]), identical frames merged, on as many threads as asked with
//!   identical output. Frames are given by delay, with damage rectangles, or
//!   on a timeline.
//! - [`WorkerPool`] is where it compresses frames while the caller draws the
//!   next ones; callers may share it for their own work.
//! - [`quantize`] builds palettes (exact, Wu, NeuQuant) and maps pixels.
//! - [`Encoder`] and [`IndexedFrame`] are the format layer: palettized frames
//!   with their own or a global palette.
//!
//! ```
//! use bmux_gif::{AnimationEncoder, AnimationOptions, Compositor, DEFAULT_MEMORY_LIMIT};
//!
//! let (width, height) = (4, 2);
//! let red = [255, 0, 0, 255].repeat(8);
//! let mut blue = red.clone();
//! blue[..4].copy_from_slice(&[0, 0, 255, 255]);
//!
//! let mut encoder = AnimationEncoder::new(Vec::new(), width, height, AnimationOptions::default())?;
//! encoder.add_frame(&red, 50)?; // half a second
//! encoder.add_frame(&blue, 50)?; // writes only the changed pixel
//! encoder.add_frame(&blue, 50)?; // merged: the blue frame lasts a second
//! let gif = encoder.finish()?;
//!
//! let mut compositor = Compositor::new(&gif, DEFAULT_MEMORY_LIMIT)?;
//! let first = compositor.next_frame()?.expect("a frame");
//! assert_eq!(first.rgba, &red[..]);
//! let second = compositor.next_frame()?.expect("a frame");
//! assert_eq!((second.rgba, second.info.delay), (&blue[..], 100));
//! assert!(compositor.next_frame()?.is_none());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod anim;
mod compose;
mod decode;
mod encode;
mod lzw;
mod neuquant;
mod pool;
#[cfg(test)]
mod properties;
pub mod quantize;
#[cfg(test)]
mod tests;

pub use anim::{AnimationEncoder, AnimationOptions, PaletteMode, Rect};
pub use compose::{ComposedFrame, Compositor};
pub use decode::Decoder;
pub use encode::{EncodeError, Encoder, IndexedFrame, Repeat};
pub use pool::WorkerPool;
pub use quantize::{Dither, Quantizer};

/// The customary bound on each decoded frame buffer (and on metadata).
pub const DEFAULT_MEMORY_LIMIT: u64 = 50_000_000;

/// What a viewer does with a frame's area before drawing the next frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposal {
    /// Unspecified; viewers usually keep the frame.
    Any,
    /// Leave the frame in place.
    Keep,
    /// Clear the frame's area to the background (transparent).
    Background,
    /// Restore the area to what it was before the frame.
    Previous,
}

impl Disposal {
    /// From the graphic control extension's three disposal bits; unknown values are `Any`.
    const fn from_bits(bits: u8) -> Self {
        match bits {
            1 => Self::Keep,
            2 => Self::Background,
            3 => Self::Previous,
            _ => Self::Any,
        }
    }

    const fn bits(self) -> u8 {
        match self {
            Self::Any => 0,
            Self::Keep => 1,
            Self::Background => 2,
            Self::Previous => 3,
        }
    }
}

/// A frame's placement on the logical screen, timing and rendering hints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    pub left: u16,
    pub top: u16,
    pub width: u16,
    pub height: u16,
    /// Display time in hundredths of a second.
    pub delay: u16,
    pub dispose: Disposal,
    /// The palette index drawn as transparent.
    pub transparent: Option<u8>,
    /// Rows are stored in interlaced order (decoded frames are always deinterlaced).
    pub interlaced: bool,
    pub needs_user_input: bool,
}

/// A decoded frame: its placement and its pixels as RGBA8, `width * height * 4` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub info: FrameInfo,
    pub rgba: Vec<u8>,
}

/// Why a GIF could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The data is not a valid GIF.
    Format(&'static str),
    /// The data ended inside the stream.
    UnexpectedEof,
    /// Image data referred to a code not yet defined.
    InvalidCode,
    /// Metadata exceeded the memory limit.
    MemoryLimit,
    /// A frame buffer exceeded the memory limit or could not be allocated.
    OutOfMemory,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Format(message) => message,
            Self::UnexpectedEof => "Unexpected End of File",
            Self::InvalidCode => "invalid code in LZW stream",
            Self::MemoryLimit => "Memory limit reached",
            Self::OutOfMemory => "Out of Memory",
        })
    }
}

impl std::error::Error for Error {}
