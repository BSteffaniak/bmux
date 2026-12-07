//! Pixel geometry shared by native windows and renderers. No terminal-cell
//! coordinates live here.

/// A drawable extent in physical framebuffer pixels (zero means minimized).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PhysicalSize {
    pub width: u32,
    pub height: u32,
}

impl PhysicalSize {
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}
