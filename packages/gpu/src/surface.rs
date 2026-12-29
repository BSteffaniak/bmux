//! A window's surface.
use std::ops::Deref;

/// A window's surface that leaves nothing in the window when dropped.
///
/// On macOS wgpu gives each surface a layer of its own inside the window's view, as large as the
/// view, and never takes it out again. A window whose surface is made anew would gather one
/// after another, all of them kept in memory and composed with every frame. Drop it on the main
/// thread there, as the window itself.
#[derive(Debug)]
pub struct WindowSurface(wgpu::Surface<'static>);

impl WindowSurface {
    /// `surface`, which this owns from now on.
    #[must_use]
    pub const fn new(surface: wgpu::Surface<'static>) -> Self {
        Self(surface)
    }

    /// How many layers the window's view holds, for tests: one for each surface that lives.
    #[cfg(target_os = "macos")]
    #[doc(hidden)]
    #[must_use]
    pub fn layers_in_window(&self) -> Option<usize> {
        // SAFETY: the surface is only read, and lives as long as `self`.
        let surface = unsafe { self.0.as_hal::<wgpu::hal::api::Metal>() }?;
        let layer = surface.render_layer().lock().clone();
        // SAFETY: called on the main thread, the only one that changes the view's layers.
        let layers = unsafe { layer.superlayer()?.sublayers() }?;
        Some(layers.count())
    }
}

#[cfg(target_os = "macos")]
impl Drop for WindowSurface {
    fn drop(&mut self) {
        // SAFETY: the surface's layer is only taken out of the window; the surface keeps it
        // alive until it is dropped itself.
        if let Some(surface) = unsafe { self.0.as_hal::<wgpu::hal::api::Metal>() } {
            let layer = surface.render_layer().lock().clone();
            layer.removeFromSuperlayer();
        }
    }
}

impl Deref for WindowSurface {
    type Target = wgpu::Surface<'static>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
