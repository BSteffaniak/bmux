//! The size of a cell of this process's own terminal.

#[cfg(not(feature = "simulator"))]
mod native;
#[cfg(not(feature = "simulator"))]
pub use native::{cell_pixel_height, cell_pixel_width};

/// A simulated terminal reports no pixels.
#[cfg(feature = "simulator")]
#[must_use]
pub const fn cell_pixel_width() -> u16 {
    0
}

/// A simulated terminal reports no pixels.
#[cfg(feature = "simulator")]
#[must_use]
pub const fn cell_pixel_height() -> u16 {
    0
}
