//! 3D scenes in terminals, windows and browsers. See the README for what is chosen when, and
//! [`Raster3d`] to begin.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod raster;
mod scene;
mod settings;

pub use bmux_color::Rgb;
pub use bmux_tui::capabilities::DisplayCapabilities;
pub use bmux_tui_components::raster3d::{
    Affine, Asset, AssetKey, Backend, Background, BuildError, CellEncoding, CellFrame,
    CellPixelsView, Choice, ColorGrade, ColorHold, CuboidColors, DirectionalLight, Dither, Effect,
    Environment, Fallback, Fog, FrameBuffer, Instance, Material, Mesh, MeshRef, Output, Palette,
    Part, PartRecorder, Pixel, PointLight, Rejected, RenderError, Report, ShaderTwin, Shading,
    SkyGradient, SpeedLines, Spot, Sprite, Stars, Streak, Texture, TextureMaterial, TextureOptions,
    TextureRef, TexturedQuad, Transform, Triangle, UniformGrid, Vertex, View, Wrap,
};
pub use bmux_tui_components::world::{Camera, Vec3};
pub use raster::{Raster3d, Raster3dBuilder, Shown, Views};
pub use scene::Scene;
pub use settings::install_settings;

#[cfg(test)]
mod tests;
