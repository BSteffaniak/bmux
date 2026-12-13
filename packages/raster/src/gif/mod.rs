//! GIF decoding (every frame, with its placement and disposal) and encoding.
//!
//! [`Decoder`] reads a GIF from a byte slice frame by frame, expanding palette
//! indices to RGBA8 (transparent pixels keep their palette colour with alpha 0),
//! and [`Compositor`] draws those frames into the screens a viewer shows.
//! [`AnimationEncoder`] writes RGBA animations compactly: only the changed
//! rectangle of each frame, exact palettes where they fit, duplicates merged.
//! [`IndexedFrame::from_rgba`] palettizes one RGBA image and [`Encoder`] writes
//! indexed frames as GIF89a.

mod anim;
mod compose;
mod decode;
mod encode;
mod lzw;
mod neuquant;
#[cfg(test)]
mod properties;
pub mod quantize;
#[cfg(test)]
mod tests;

pub use anim::{AnimationEncoder, AnimationOptions, PaletteMode, Rect};
pub use compose::{ComposedFrame, Compositor};
pub use decode::Decoder;
pub use encode::{EncodeError, Encoder, IndexedFrame, Repeat};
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
