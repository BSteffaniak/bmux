//! Wgpu output for the retained BMUX presentation. No resource, layout, hit-test,
//! or interaction authority is owned here. Successful output is reported to the
//! caller; only the caller may commit the corresponding presentation transaction.

mod atlas;
mod damage;
mod device;
mod fonts;
mod gpu;
mod gpu_timing;
mod grid;
mod image_upload;
mod images;
mod label;
mod layers;
mod native;
pub mod palette;
mod renderer;
mod shaders;
mod surface_setup;
pub mod text;
mod text_cache;

/// What the renderer draws into: any native window that hands out raw window and
/// display handles (a winit window on desktop, an `ANativeWindow` on Android). Shared,
/// because a lost surface is recreated from the same target.
pub type SurfaceTarget = std::sync::Arc<dyn wgpu::DisplayAndWindowHandle>;

pub use bmux_frontend_runtime::geometry::PhysicalSize;
pub use bmux_gpu::drivers;
pub use label::Label;
pub use native::PICTURE_CAPABILITIES;
pub use palette::{CursorOptions, DefaultCursorShape, TerminalPalette};
pub use renderer::{
    CursorLook, CursorShown, FrameTelemetry, NativeRenderer, PresentPolicy, PresentReport,
    RenderError, RendererOptions, TelemetrySummary,
};
pub use shaders::{ShaderChain, ShaderEffect, ShaderScene};
