//! Image configuration types.

use serde::{Deserialize, Serialize};

/// Most bytes one image shown on a terminal may take decoded, as width x height x 4: 16 million
/// pixels, twice a 3840 x 2160 picture. [`ImageConfig::max_image_bytes`] of a pane's images limits
/// what a program sends, usually a compressed file many times smaller.
pub const DECODED_IMAGE_BYTE_LIMIT: usize = 64 * 1024 * 1024;

/// Top-level image configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ImageConfig {
    /// Master switch for image protocol support.
    pub enabled: bool,
    /// Maximum image payload size in bytes.
    pub max_image_bytes: usize,
    /// Maximum number of images kept per pane.
    pub max_images_per_pane: usize,
    /// How images are written to terminals that take sixels.
    pub sixel: SixelOptions,
}

/// How a sixel image gets its colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct SixelOptions {
    /// The colour registers to use, 2 to 256: no more than the terminal has.
    pub colors: u16,
    /// The registers for a picture of more colours than [`Self::colors`], if that is not fewer.
    /// An image whose key asks for a number (`ImageKey::with_colors` of `bmux_tui`) gets that.
    ///
    /// Each doubling is worth 1 to 3 dB, but shortens the runs of a colour: from 128 to 256 a
    /// picture took 7 to 57% more bytes.
    pub approximated: u16,
    /// How colours between registers are approximated. Images with a register for every colour
    /// are never dithered.
    pub dither: SixelDither,
}

/// How pixels between the colours of a sixel image are approximated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SixelDither {
    /// Each pixel takes the nearest colour.
    #[default]
    None,
    /// A fixed pattern, which stays still where an animation does.
    Ordered,
    /// Error diffusion: the smoothest, but still areas shimmer when something above or left of
    /// them moves.
    ErrorDiffusion,
}

impl Default for SixelOptions {
    fn default() -> Self {
        Self {
            colors: 256,
            approximated: 128,
            dither: SixelDither::None,
        }
    }
}

impl SixelOptions {
    /// Use at most `colors` registers.
    #[must_use]
    pub const fn colors(mut self, colors: u16) -> Self {
        self.colors = colors;
        self
    }

    /// Use at most `registers` for a picture of more colours than there are registers.
    #[must_use]
    pub const fn approximated(mut self, registers: u16) -> Self {
        self.approximated = registers;
        self
    }

    /// Approximate colours between registers so.
    #[must_use]
    pub const fn dither(mut self, dither: SixelDither) -> Self {
        self.dither = dither;
        self
    }
}

impl Default for ImageConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_image_bytes: 10 * 1024 * 1024, // 10 MiB
            max_images_per_pane: 100,
            sixel: SixelOptions::default(),
        }
    }
}
