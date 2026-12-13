//! A world of planes in 3D (feature `world`): components placed on surfaces in space, drawn in
//! perspective through a camera, with pointer input routed back through each surface's inverse
//! projection.
//!
//! - [`Surface`]: any component (or a paint closure told how it is seen) on a rectangle of
//!   cells, with a stable caller-owned [`SurfaceId`] and a [`Placement`] (centre, right and up
//!   directions, column width; a row is `cell_aspect` columns tall, so nothing is distorted).
//! - [`World`]: the surfaces of a frame, built from caller state (like the plane's
//!   `PlaneItems`). [`World::layout`] computes, for a [`Camera`] and a viewport, each surface's
//!   [`SurfaceView`] (its projection, depths and on-screen scale), the cells it is drawn in,
//!   the mapping of each draw, the painter's order (by layer, farthest first, then by id) and
//!   why the others are [`Culled`]. [`World::paint`] draws that layout.
//! - [`WorldInput`]: caller-owned focus and pointer capture, routing each event to the
//!   front-most surface showing the pointer's cell, localized into its cells with
//!   [`bmux_tui::component::EventCx::with_mapping`] (or, with [`WorldInput::route_with`], to
//!   the surface another pick chooses, such as a depth buffer's).
//! - [`OrbitCamera`] and [`CameraController`]: caller-owned camera state and its controls
//!   (orbit, pan, dolly, field of view, fit everything, face one surface).
//!
//! # Projection
//!
//! A surface's local cell `(u, v)` lies at `corner + u · right · column − v · up · column ·
//! cell_aspect`. The camera maps it to the viewport cell `(cx + fx · x / z, cy − fy · y / z)`,
//! with `(x, y, z)` in camera space ([`Lens`]). Because `x·z`, `y·z` and `z` are affine in
//! `(u, v)`, the map is a homography: one [`bmux_tui::projection::Projection`] per surface,
//! drawn by the cell resampler (or natively, by a presenter that declared projective pictures).
//! A surface facing the camera has a constant depth and an affine projection, snapped to its
//! exact class (within `1e-9`), so a surface faced head-on at the right distance
//! ([`OrbitCamera::face`]) is drawn cell for cell, exactly. A projective one is normalised at
//! its farthest corner, so its coefficients stay bounded however near the rest of it comes.
//!
//! # Clipping
//!
//! A surface wholly nearer than the near plane, beyond the far plane, facing away (unless
//! two-sided) or seen side-on is not drawn ([`Culled`]). One crossing the near or far plane is
//! drawn only in the cells whose centre samples a point between them, as row runs
//! ([`SurfaceView::clips`]); points behind the camera are refused per sample by the
//! projection. No surface ever divides by a depth the projection's budget does not bound, and
//! no non-finite value reaches the resampler.
//!
//! # Pictures and the cache
//!
//! Each surface is recorded as the picture of its content over its fill (so every cell is
//! opaque) through the frame's picture cache, keyed by the world's prefix and the surface's id,
//! under its content's revision: with a declared revision it is recorded once and only
//! resampled while the camera moves. The whole world is painted through the cache too, under a
//! revision of its layout and every surface's revision, so a still camera over unchanged
//! surfaces replays the world from one picture.
//!
//! # Determinism
//!
//! IEEE basic operations, fused multiply-adds and `libm` (`sin`, `cos`, `tan`, `atan`,
//! `atan2`, `asin`), fixed iteration orders and `total_cmp` with identity tie-breaks: the same
//! frames on every system.

mod camera;
mod controller;
mod input;
mod scene;
mod space;
mod surface;
mod view;

pub use camera::{Basis, Camera, Lens, MAX_FOV, MIN_FOV, MIN_NEAR};
pub use controller::{CameraController, CameraControls, MAX_PITCH, OrbitCamera};
pub use input::{WorldInput, WorldRouting};
pub use scene::{PlacedSurface, World, WorldLayout};
pub use space::{Vec3, direction};
pub use surface::{Placement, Surface, SurfaceContent, SurfaceFrame, SurfaceId, SurfacePaint};
pub use view::{Culled, SurfaceView};

#[cfg(test)]
mod tests;
