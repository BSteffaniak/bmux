//! Solid 3D scenes (feature `raster3d`): a z-buffered triangle rasterizer drawing into a
//! caller-owned pixel buffer, painted into cells as half blocks, two pixels per cell.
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
//! # Pixels
//!
//! A viewport of `w × h` cells is `w × 2h` pixels. Cell `(x, y)` is painted as `▀` with the
//! upper pixel `(x, 2y)` as foreground and the lower `(x, 2y + 1)` as background, or as a space
//! on the background where both are equal. Pixel `(px, py)` is sampled at its centre.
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

mod effects;
mod frame;
mod grid;
mod mesh;
mod raster;
mod surfaces;
mod texture;
mod transform;
mod view;

pub use effects::{LIGHT_TILE, PointLight, Spot, Sprite, Streak};
pub use frame::{ColorHold, FrameBuffer, PaintOptions, Palette, quantize, xterm_256};
pub use grid::UniformGrid;
pub use mesh::{CuboidColors, Material, Mesh, Shading, Triangle, Vertex};
pub use raster::{Instance, PreparedMesh, RasterStats, Rasterizer};
pub use surfaces::{SurfaceRaster, SurfaceRasterStats, SurfaceStyle, TextMode};
pub use texture::{TEXT_INK, Texture, TextureMaterial, TextureOptions, TexturedQuad, Wrap};
pub use transform::{Affine, Transform};
pub use view::{DirectionalLight, Environment, Fog, GUARD_BAND, View};

#[cfg(test)]
mod effect_tests;
#[cfg(test)]
mod golden_tests;
#[cfg(test)]
mod surface_tests;
#[cfg(test)]
mod tests;
