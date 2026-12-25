//! Solid 3D scenes (feature `raster3d`): a z-buffered triangle rasterizer, shown as terminal
//! cells or as an image.
//!
//! Cells are half blocks, quadrants, sextants, octants or braille. [`Raster3d`] chooses among all
//! of it for a target and draws; the rest is what it is made of.
//!
//! The [`crate::world`] module puts components on surfaces in space; this module draws solid
//! meshes (buildings, roads, vehicles) that hide each other per pixel. It reuses the world's
//! [`Camera`](crate::world::Camera), [`Lens`](crate::world::Lens) and
//! [`Vec3`](crate::world::Vec3), so both share one set of perspective conventions. Nothing here
//! knows about any application.
//!
//! - [`Mesh`]: vertices (position, colour, optional normal), triangles (with an optional face
//!   colour) and a [`Material`] ([`Shading`], emissive, back-face culling), with builders for
//!   cuboids, quads, extruded footprints and cylinders, and [`Mesh::append`] to bake meshes
//!   together.
//! - [`Transform`] compiles to an [`Affine`]; an [`Instance`] is an affine and an optional tint,
//!   so one mesh draws many times.
//! - [`PreparedMesh`] retains a static placement across camera and lighting changes.
//!   Use [`Rasterizer::draw_prepared`] for a fixed placement or
//!   [`PreparedMesh::draw_or_fallback`] when the source or transform can change.
//! - [`View`]: a camera over a pixel grid (the world's lens at twice the vertical resolution)
//!   and its frustum; [`Environment`]: sky, [`DirectionalLight`], ambient and [`Fog`].
//! - [`Rasterizer`]: caller-owned scratch. [`Rasterizer::begin`] clears a [`FrameBuffer`],
//!   [`Rasterizer::draw`] culls an instance by its bounding sphere and fills its triangles with
//!   a depth test, [`Rasterizer::finish`] applies fog once per pixel.
//! - [`Recorder`] and [`RenderBackend`]: the same draws recorded into a [`SceneList`] and drawn
//!   by whatever draws best, [`CpuBackend`] being the reference: as cells ([`CellFrame`]), an
//!   image, or a [`FrameBuffer`]. See [Backends](#backends).
//! - [`FrameBuffer::paint`] writes the buffer as cells through the normal paint path, under a
//!   [`Palette`] (true colour, or the xterm 256 colours with optional ordered dithering). A HUD
//!   is any component painted after it, over the same area.
//! - [`UniformGrid`]: buckets static bounds on the ground, so a large scene submits only what
//!   may show.
//! - [`Texture`] and [`TexturedQuad`]: pixels that may be transparent (from a picture's cells,
//!   two per cell, or from a procedure) on a quad, drawn by [`Rasterizer::draw_textured`] with
//!   perspective-correct coordinates, a depth test and a tag per pixel
//!   ([`FrameBuffer::tag`]); [`TextureMaterial`] lights it or not and biases decals over the
//!   ground.
//! - [`SurfaceRaster`]: a [`World`](crate::world::World)'s surfaces drawn into the depth
//!   buffer as textured quads (their pictures recorded through the picture cache, rasterized
//!   once per recording), optionally as text where seen cell for cell ([`TextMode`]), with
//!   pointer input routed to the surface the depth buffer shows ([`SurfaceRaster::route`]).
//! - Effects: [`Sprite`]s (squares facing the camera, for particles and glows) drawn by
//!   [`Rasterizer::draw_sprite`]; [`PointLight`]s (optionally a [`Spot`] cone) added to a drawn
//!   frame through its depth buffer by [`Rasterizer::light`]; and screen-door transparency for
//!   meshes ([`Rasterizer::draw_dithered`]).
//!
//! # Example
//!
//! ```
//! use bmux_color::Rgb;
//! use bmux_tui::geometry::Size;
//! use bmux_tui_components::raster3d::{
//!     Environment, FrameBuffer, Instance, Mesh, Rasterizer, Transform, View,
//! };
//! use bmux_tui_components::world::{Camera, Vec3};
//!
//! let cube = Mesh::cuboid(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 2.0, 1.0), Rgb::new(200, 80, 60));
//! let camera = Camera::new(Vec3::new(4.0, 3.0, 6.0), Vec3::new(0.0, 1.0, 0.0));
//! let view = View::new(&camera, Size::new(40, 12), 2.0).expect("a view");
//! let environment = Environment::DEFAULT;
//! let mut frame = FrameBuffer::new();
//! let mut raster = Rasterizer::new();
//! raster.begin(&mut frame, &view, &environment);
//! raster.draw(&mut frame, &view, &environment, &cube, &Instance::new(Transform::IDENTITY.affine()));
//! raster.finish(&mut frame, &environment);
//! assert!(raster.stats().pixels_written > 0);
//! // Then, in a paint: frame.paint(cx, 0, 0, &PaintOptions::default());
//! ```
//!
//! # Choosing
//!
//! [`Raster3d::builder`] has every lever, each with a default, and
//! [`build`](Raster3dBuilder::build) settles them for a [`TargetCapabilities`]:
//!
//! | Lever | Choices | Unless said |
//! | --- | --- | --- |
//! | [`backend`](Raster3dBuilder::backend) | [`Backend`]: automatic, a GPU (which one), the CPU (threads, vector instructions) | the user's settings, else automatic |
//! | [`output`](Raster3dBuilder::output), [`or_output`](Raster3dBuilder::or_output) | a list of [`Output`]s, the first the target shows | pixels where the presenter draws them, else the finest blocks the target is known to draw; [`Output::Pixels`] also through a terminal's image protocol |
//! | [`supersample`](Raster3dBuilder::supersample) | 1, 2, 4, 8 or 16 samples for each pixel | 1 |
//! | [`density`](Raster3dBuilder::density) | an image's pixels per cell | 8 × 16, or 16 × 32 for large cells |
//! | [`palette`](Raster3dBuilder::palette) | [`Palette`]: every colour, xterm's 256, the 16 ANSI colours | what the target has |
//! | [`dither`](Raster3dBuilder::dither) | [`Dither`]: none, ordered, error diffusion | none |
//! | [`frame_latency`](Raster3dBuilder::frame_latency) | frames a GPU may be behind | 0 |
//! | [`diff_readback`](Raster3dBuilder::diff_readback) | whether a GPU sends back only changed cells | yes |
//! | [`fallback`](Raster3dBuilder::fallback) | the CPU draws what the backend cannot, or an error | the CPU |
//!
//! [`Raster3d::report`] says what was chosen, what was not, and why. This crate links no GPU:
//! a [`BackendProvider`] from one that does brings it.
//!
//! # Backends
//!
//! A [`Recorder`] has [`Rasterizer`]'s draws, takes meshes and textures as [`MeshRef`]s and
//! [`TextureRef`]s, and gives a [`SceneList`]: data that a [`RenderBackend`] draws, now or
//! while the caller goes on. The contract, which every backend and caller may rely on:
//!
//! - **One meaning.** [`SceneList`] says what a scene looks like. [`CpuBackend`] is its
//!   reference: the bits of [`Rasterizer`], [`FrameBuffer::paint`] and
//!   [`FrameBuffer::image_payload`], on every machine. Other backends may round differently.
//! - **Nothing dropped.** A backend draws all of a scene or refuses it. [`Draw`] is matched
//!   without a wildcard, so a new kind of draw does not compile until every backend draws it.
//! - **Submit, then collect.** [`RenderBackend::submit`] may return before anything is drawn,
//!   and [`Wait::Poll`] asks without waiting. The scene stays the caller's (an [`Arc`]), so one
//!   that a lost device never finished is drawn again by another backend.
//! - **Identity.** Equal [`AssetKey`]s mean equal content, so a backend may keep what it made
//!   of a mesh or a texture from frame to frame.
//! - **Outputs.** A [`RenderSpec`] asks for any of them; what was not asked for is not made.
//!   Cells carry their tags, so pointers are routed ([`CellTags`]) without reading pixels back.
//! - **Room to grow.** [`RenderSpec`], [`CellOptions`], [`CellEncoding`], [`Background`],
//!   [`Finish`], [`RenderError`] and [`BackendInfo`] are `non_exhaustive`, and [`Rendered`] is
//!   read through methods: outputs, encodings and settings are added without changing callers.
//!   A backend answers [`RenderError::Unsupported`] to what it does not know.
//!
//! [`Arc`]: std::sync::Arc
//!
//! # Pixels
//!
//! A viewport of `w × h` cells drawn at a density of `dx × dy` pixels per cell
//! ([`View::with_density`]) is `w·dx × h·dy` pixels. Pixel `(px, py)` is sampled at its centre.
//! What has a size in pixels (a sprite's or streak's least, stars, the screen door of
//! [`Rasterizer::draw_dithered`]) has it in these: half as large on screen at twice the density.
//! [`RenderSpec::samples`] smooths edges without changing any of that: each pixel becomes the
//! mean of several samples.
//!
//! As half blocks a cell shows two pixels: `▀` with the upper pixel `(x, 2y)` as foreground and
//! the lower `(x, 2y + 1)` as background, or a space on the background where both are equal.
//! The other [`CellEncoding`]s show 2 × 2 to 2 × 4 pixels in two colours, the pattern and
//! colours of the least squared error ([`CellEncoder`] has the algorithm).
//!
//! # Clipping, filling and depth
//!
//! Triangles are clipped in camera space against the near and far planes and the viewport's
//! sides widened by [`GUARD_BAND`] pixels, before any division by depth, so points behind the
//! camera, huge coordinates and edge-on triangles never produce non-finite values. Projected
//! vertices snap to 1/256 pixel; coverage uses integer edge functions with the top-left rule, so
//! a pixel centre on an edge shared by two triangles is filled exactly once. The depth buffer
//! holds `1 / z`, interpolated exactly in screen space; colours are interpolated
//! perspective-correctly. A pixel is written when strictly nearer than what it holds.
//!
//! # Determinism
//!
//! IEEE basic operations, fused multiply-adds, `libm` (`sin`, `cos`, `tan`, `exp`), integer
//! coverage and fixed iteration orders: the same scene gives the same buffer
//! ([`FrameBuffer::digest`]) on every system.

mod asset;
mod backend;
mod builder;
mod cpu;
mod effects;
mod encode;
mod fill;
mod finish;
mod frame;
mod glyphs;
mod grid;
mod mesh;
mod output;
mod placements;
mod raster;
mod scene;
mod shade;
mod surfaces;
mod target;
mod texture;
mod tiles;
mod transform;
mod view;

pub use asset::{Asset, AssetKey, MeshRef, TextureRef};
pub use backend::{BackendInfo, RenderBackend, RenderError, Ticket, Wait};
pub use builder::{
    BuildError, Choice, Drawn, Output, Raster3d, Raster3dBuilder, Report, supersamples,
};
pub use cpu::CpuBackend;
pub use effects::{LIGHT_TILE, PointLight, Spot, Sprite, Streak};
pub use encode::{CellEncoder, DrawnView};
pub use finish::{Background, ColorGrade, Finish, SkyGradient, SpeedLines, Stars};
pub use frame::{
    CellPixelsView, ColorHold, FrameBuffer, PaintOptions, Palette, quantize, xterm_256,
};
pub use grid::UniformGrid;
pub use mesh::{CuboidColors, Material, Mesh, Shading, Triangle, Vertex};
pub use output::{
    CellEncoding, CellFrame, CellOptions, CellTags, Dither, RasterCell, RenderSpec, Rendered,
};
pub use raster::{Instance, PreparedMesh, RasterStats, Rasterizer};
pub use scene::{Draw, MeshDraw, Part, PartRecorder, QuadDraw, Recorder, SceneList};
pub use shade::{Effect, Pixel, ShaderTwin};
pub use surfaces::{SurfaceRaster, SurfaceRasterStats, SurfaceStyle, TextMode};
pub use target::{
    Backend, BackendProvider, BackendRequest, CpuProvider, Fallback, Provided, Rejected,
    TargetCapabilities, cpu_backend,
};
pub use texture::{TEXT_INK, Texture, TextureMaterial, TextureOptions, TexturedQuad, Wrap};
pub use transform::{Affine, Transform};
pub use view::{DirectionalLight, Environment, Fog, GUARD_BAND, View};

#[cfg(test)]
mod backend_tests;
#[cfg(test)]
mod builder_tests;
#[cfg(test)]
mod effect_tests;
#[cfg(test)]
mod encode_tests;
#[cfg(test)]
mod golden_tests;
#[cfg(test)]
mod surface_tests;
#[cfg(test)]
mod tests;
