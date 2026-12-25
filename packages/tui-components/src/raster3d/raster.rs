//! Drawing meshes into a [`FrameBuffer`]: transform, cull, light, clip and project into prims,
//! which [`fill`] draws.

// The steps of one triangle are compiled with the features of the tier that prepares it, which
// only inlining into the dispatched kernels does (see `bmux_cpu_dispatch`'s documentation).
#![allow(clippy::inline_always)]

use std::sync::Arc;

use bmux_color::Rgb;
use bmux_tui::geometry::Size;

use super::effects::{LightScratch, prepare_sprite, prepare_streak};
use super::fill::{self, Look, Prim, TexturedLook, array, map, packed_color};
use super::frame::FrameBuffer;
use super::mesh::{Material, Mesh, Shading, Triangle};
use super::scene::Draw;
use super::texture::{Texture, TextureMaterial, TexturedQuad};
use super::transform::{Affine, transform_normal};
use super::view::{Containment, Environment, Plane, View};
use crate::world::Vec3;

mod prepared;
pub(super) use prepared::Placed;
pub use prepared::PreparedMesh;
use prepared::prepare_placed;

/// The most vertices a triangle clipped by six planes can have.
const MAX_CLIPPED: usize = 9;

/// A mesh placed in the world: a transform, an optional tint multiplied into every colour, and
/// the tag its pixels carry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Instance {
    /// Where and how the mesh stands.
    pub transform: Affine,
    /// A colour every vertex and face colour is multiplied by (white changes nothing).
    pub tint: Option<Rgb>,
    /// The tag written into its pixels ([`FrameBuffer::tag`]), `0` as the sky's unless given.
    pub tag: u32,
}

impl Instance {
    /// The mesh through `transform`, untinted, tagged `0`.
    #[must_use]
    pub const fn new(transform: Affine) -> Self {
        Self {
            transform,
            tint: None,
            tag: 0,
        }
    }

    /// The mesh where it is, untinted.
    pub const IDENTITY: Self = Self::new(Affine::IDENTITY);

    /// Return this instance tinted by `tint`.
    #[must_use]
    pub const fn tinted(mut self, tint: Rgb) -> Self {
        self.tint = Some(tint);
        self
    }

    /// Return this instance writing `tag` into its pixels, to tell them from others' later (a
    /// ground that mirrors, a thing the pointer can pick).
    #[must_use]
    pub const fn tagged(mut self, tag: u32) -> Self {
        self.tag = tag;
        self
    }
}

impl Default for Instance {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// What the rasterizer did since [`Rasterizer::begin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RasterStats {
    /// Instances drawn (not culled whole).
    pub instances_drawn: u64,
    /// Instances culled whole by their bounding sphere.
    pub instances_culled: u64,
    /// Triangles of drawn instances.
    pub triangles_submitted: u64,
    /// Triangles skipped: back faces, wholly outside a frustum plane, degenerate or not finite.
    pub triangles_culled: u64,
    /// Triangles that crossed a frustum plane and were clipped.
    pub triangles_clipped: u64,
    /// Triangles (after clipping, each fan triangle counted) handed to the fill.
    pub triangles_rasterized: u64,
    /// Pixels that passed the depth test and were written.
    pub pixels_written: u64,
}

impl RasterStats {
    const NONE: Self = Self {
        instances_drawn: 0,
        instances_culled: 0,
        triangles_submitted: 0,
        triangles_culled: 0,
        triangles_clipped: 0,
        triangles_rasterized: 0,
        pixels_written: 0,
    };

    /// Count what `other` counted too.
    pub(super) const fn add(&mut self, other: &Self) {
        self.instances_drawn += other.instances_drawn;
        self.instances_culled += other.instances_culled;
        self.triangles_submitted += other.triangles_submitted;
        self.triangles_culled += other.triangles_culled;
        self.triangles_clipped += other.triangles_clipped;
        self.triangles_rasterized += other.triangles_rasterized;
        self.pixels_written += other.pixels_written;
    }
}

/// A vertex of a drawn instance: world and camera positions and its normal.
#[derive(Debug, Clone, Copy)]
struct Transformed {
    world: Vec3,
    camera: [f64; 3],
    normal: Option<Vec3>,
}

/// A vertex being clipped: camera position and lit colour (0–255 per channel).
#[derive(Debug, Clone, Copy, Default)]
struct ClipVertex {
    position: [f64; 3],
    color: [f64; 3],
}

/// A projected vertex: pixel position, `1 / z` and colour / z.
#[derive(Debug, Clone, Copy, Default)]
struct ScreenVertex {
    x: f64,
    y: f64,
    inverse_depth: f64,
    color: [f64; 3],
}

/// What every triangle of the instance being drawn shares.
#[derive(Debug, Clone, Copy)]
struct Setup {
    light: Light,
    emissive: f64,
    tint: Option<[f64; 3]>,
    eye: Vec3,
    material: Material,
    /// The share of pixels kept (screen-door transparency), `1` for all.
    coverage: f64,
    tag: u32,
}

impl Setup {
    #[inline(always)]
    fn new(
        view: &View,
        light: &Light,
        material: Material,
        tint: Option<Rgb>,
        tag: u32,
        coverage: f64,
    ) -> Self {
        Self {
            light: *light,
            emissive: share(material.emissive),
            tint: tint.map(|tint| {
                map([tint.r, tint.g, tint.b], |channel| {
                    f64::from(channel) / 255.0
                })
            }),
            eye: view.camera().eye,
            material,
            coverage: if coverage.is_nan() {
                0.0
            } else {
                coverage.clamp(0.0, 1.0)
            },
            tag,
        }
    }

    /// `base` tinted, and lit along `normal`.
    #[inline(always)]
    fn shade(&self, base: Rgb, normal: Vec3) -> [f64; 3] {
        let mut base = map([base.r, base.g, base.b], f64::from);
        if let Some(tint) = self.tint {
            for (channel, tint) in base.iter_mut().zip(tint) {
                *channel *= tint;
            }
        }
        if self.material.shading == Shading::Unlit {
            return base;
        }
        self.light.shade(base, normal, self.emissive)
    }
}

/// The normal, of no particular length, of the triangle `a, b, c` in world space.
#[inline(always)]
fn face_cross([a, b, c]: [Vec3; 3], mirrored: bool) -> Vec3 {
    let cross = (b - a).cross(c - a);
    if mirrored { -cross } else { cross }
}

/// The light of a frame, prepared once.
#[derive(Debug, Clone, Copy)]
struct Light {
    toward: Vec3,
    color: [f64; 3],
    ambient: f64,
}

impl Light {
    fn new(environment: &Environment) -> Self {
        let toward = (-environment.light.direction)
            .normalized()
            .unwrap_or(Vec3::Y);
        let c = environment.light.color;
        let ambient = if environment.ambient.is_finite() {
            environment.ambient.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            toward,
            color: map([c.r, c.g, c.b], |channel| f64::from(channel) / 255.0),
            ambient,
        }
    }

    /// `base` (0–255) lit along `normal`, glowing by `emissive`.
    #[inline(always)]
    fn shade(&self, base: [f64; 3], normal: Vec3, emissive: f64) -> [f64; 3] {
        let diffuse = normal.dot(self.toward).max(0.0);
        let direct = (1.0 - self.ambient) * diffuse;
        let mut out = [0.0; 3];
        for ((out, base), light) in out.iter_mut().zip(base).zip(self.color) {
            let factor = direct.mul_add(light, self.ambient);
            let factor = (1.0 - factor).mul_add(emissive, factor);
            *out = base * factor;
        }
        out
    }
}

/// What was drawn, projected and ready to fill, in order.
#[derive(Debug, Clone, Default)]
pub(super) struct Geometry {
    transformed: Vec<Transformed>,
    /// Which frustum planes each vertex of a prepared mesh lies outside of.
    outcodes: Vec<u8>,
    pub(super) prims: Vec<Prim>,
    pub(super) looks: Vec<Look>,
    pub(super) stats: RasterStats,
}

impl Geometry {
    const fn new() -> Self {
        Self {
            transformed: Vec::new(),
            outcodes: Vec::new(),
            prims: Vec::new(),
            looks: Vec::new(),
            stats: RasterStats::NONE,
        }
    }

    /// Have room for a mesh of `triangles`, whichever of them turn out visible: a mesh that
    /// shows more of itself as the view moves then grows nothing.
    fn reserve(&mut self, triangles: usize) {
        // Some room for the triangles that clipping splits, which are few at a time.
        let prims = triangles + 64;
        self.prims.reserve(prims);
        self.looks.reserve(prims);
    }

    /// How many prims and looks fit without growing.
    #[cfg(test)]
    pub(super) const fn room(&self) -> [usize; 2] {
        [self.prims.capacity(), self.looks.capacity()]
    }

    /// Forget everything prepared; the statistics stay.
    pub(super) fn clear(&mut self) {
        self.prims.clear();
        self.looks.clear();
    }

    /// Add `prim` with `look`.
    pub(super) fn push(&mut self, prim: Prim, look: Look) {
        self.prims.push(prim.looking(&mut self.looks, look));
    }
}

/// Caller-owned scratch, reused across frames: after the largest mesh has been drawn once,
/// drawing allocates nothing.
#[derive(Debug, Clone, Default)]
pub struct Rasterizer {
    pub(super) geometry: Geometry,
    /// [`Self::light`]'s scratch.
    pub(super) lighting: LightScratch,
}

impl Rasterizer {
    /// A rasterizer with no scratch yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            geometry: Geometry::new(),
            lighting: LightScratch::new(),
        }
    }

    /// The statistics since the last [`Self::begin`].
    #[must_use]
    pub const fn stats(&self) -> RasterStats {
        self.geometry.stats
    }

    /// Start a frame: size `frame` to `view`'s pixels, clear it to the environment's sky and
    /// reset the statistics.
    pub fn begin(&mut self, frame: &mut FrameBuffer, view: &View, environment: &Environment) {
        frame.resize_pixels(view.pixels());
        frame.clear(environment.sky);
        self.geometry.stats = RasterStats::NONE;
    }

    /// Make `frame` fit `view`, losing what it held if it did not.
    pub(super) fn fit(frame: &mut FrameBuffer, view: &View, environment: &Environment) {
        if frame.pixels() != view.pixels() {
            frame.resize_pixels(view.pixels());
            frame.clear(environment.sky);
        }
    }

    /// Fill what was prepared into `frame`; `texture` is the texture of every prim with one.
    pub(super) fn fill(&mut self, frame: &mut FrameBuffer, texture: Option<&Texture>) {
        let Geometry { prims, looks, .. } = &self.geometry;
        if let Some(mut target) = frame.target() {
            let written = fill::draw(&mut target, prims, looks, 0..prims.len(), |_| texture);
            self.geometry.stats.pixels_written += written;
        }
    }

    /// Draw `mesh` through `instance` into `frame`. The instance is culled whole when its
    /// bounding sphere lies outside the frustum; each triangle is culled, clipped and filled
    /// with a depth test.
    ///
    /// `view` should be the one given to [`Self::begin`]. When its pixel size differs from the
    /// frame's, the frame is resized and cleared to the sky first, so everything drawn into it
    /// earlier in the frame is lost.
    pub fn draw(
        &mut self,
        frame: &mut FrameBuffer,
        view: &View,
        environment: &Environment,
        mesh: &Mesh,
        instance: &Instance,
    ) {
        self.draw_dithered(frame, view, environment, mesh, instance, 1.0);
    }

    /// Draw `mesh` through `instance` as [`Self::draw`] does, but keep only `coverage` (in
    /// `[0, 1]`) of the pixels it would write: those whose threshold in a 4 × 4 ordered (Bayer)
    /// pattern fixed to the screen lies below it. A screen-door transparency: what lies behind
    /// shows through the pixels left out, every one of which keeps its own colour and depth, so
    /// the result does not depend on the order of drawing. `1` draws every pixel (exactly as
    /// [`Self::draw`]), `0` none.
    #[allow(clippy::too_many_arguments)] // One draw's target, scene, geometry and look.
    pub fn draw_dithered(
        &mut self,
        frame: &mut FrameBuffer,
        view: &View,
        environment: &Environment,
        mesh: &Mesh,
        instance: &Instance,
        coverage: f64,
    ) {
        Self::fit(frame, view, environment);
        self.geometry.clear();
        self.geometry.reserve(mesh.triangles().len());
        mesh_prims(
            &mut self.geometry,
            view,
            environment,
            mesh,
            instance,
            coverage,
        );
        self.fill(frame, None);
    }

    /// Draw `texture` on `quad` into `frame` with a depth test, writing `tag` into every pixel
    /// it shows ([`FrameBuffer::tag`]; use a tag other than `0`, which untagged meshes and the sky
    /// write, to tell the quad's pixels apart, and, in a frame a
    /// [`SurfaceRaster`](super::SurfaceRaster) also draws into, one outside the range it tags
    /// surfaces with, below [`SurfaceRaster::FIRST_TAG`](super::SurfaceRaster::FIRST_TAG) by
    /// default).
    ///
    /// The quad is culled whole when its bounding sphere lies outside the frustum, and each of
    /// its two triangles is culled, clipped and filled as a mesh triangle is, with texture
    /// coordinates interpolated with perspective in place of colours and the nearest texel
    /// sampled per pixel. A transparent texel writes nothing (not even depth), so what lies
    /// behind shows through. `material` lights it (or not), decides whether its back is drawn
    /// and how far its coordinates wrap, and biases its depth (see [`TextureMaterial`]).
    ///
    /// `view` should be the one given to [`Self::begin`], as for [`Self::draw`].
    #[allow(clippy::too_many_arguments)] // One draw's target, scene, geometry and look.
    pub fn draw_textured(
        &mut self,
        frame: &mut FrameBuffer,
        view: &View,
        environment: &Environment,
        quad: &TexturedQuad,
        texture: &Texture,
        material: &TextureMaterial,
        tag: u32,
    ) {
        Self::fit(frame, view, environment);
        self.geometry.clear();
        quad_prims(
            &mut self.geometry,
            view,
            environment,
            &QuadPrims {
                quad,
                size: texture.size(),
                material,
                texture: 0,
                tag,
            },
        );
        self.fill(frame, Some(texture));
    }

    /// Finish a frame: mix every covered pixel toward the sky by the environment's fog at its
    /// depth (once per pixel, whatever was drawn over it).
    pub fn finish(&mut self, frame: &mut FrameBuffer, environment: &Environment) {
        let FrameBuffer { color, depth, .. } = frame;
        fill::fog(color, depth, environment.fog, environment.sky);
    }
}

/// Project a clipped polygon: pixel positions, `1 / z`, and attributes over `z`.
#[inline(always)]
fn project_polygon(view: &View, polygon: &[ClipVertex]) -> [ScreenVertex; MAX_CLIPPED] {
    let lens = view.lens();
    let mut screen = [ScreenVertex::default(); MAX_CLIPPED];
    for (out, vertex) in screen.iter_mut().zip(polygon) {
        let [right, up, depth] = vertex.position;
        // Clipping keeps the depth at least the near distance, which is positive.
        let inverse = 1.0 / depth;
        *out = ScreenVertex {
            x: (lens.fx * right).mul_add(inverse, lens.cx),
            y: (-lens.fy * up).mul_add(inverse, lens.cy),
            inverse_depth: inverse,
            color: map(vertex.color, |channel| channel * inverse),
        };
    }
    screen
}

/// How fast `1 / z` changes across a projected triangle: the sum of its gradient's absolute
/// components, per pixel (`0` for a degenerate triangle).
#[inline(always)]
fn depth_slope(vertices: &[ScreenVertex; 3]) -> f64 {
    let [a, b, c] = vertices;
    let (dx1, dy1, di1) = (b.x - a.x, b.y - a.y, b.inverse_depth - a.inverse_depth);
    let (dx2, dy2, di2) = (c.x - a.x, c.y - a.y, c.inverse_depth - a.inverse_depth);
    let determinant = dx1.mul_add(dy2, -(dx2 * dy1));
    if determinant == 0.0 || !determinant.is_finite() {
        return 0.0;
    }
    let along_x = di1.mul_add(dy2, -(di2 * dy1)) / determinant;
    let along_y = di2.mul_add(dx1, -(di1 * dx2)) / determinant;
    let slope = along_x.abs() + along_y.abs();
    if slope.is_finite() { slope } else { 0.0 }
}

/// Whether the front of a triangle with the (unscaled) normal `cross` faces away from an eye
/// that sees its first corner along `seen`: `None` when the products cannot tell for certain.
///
/// It is the sign of the unit normal's dot product with `seen`, without the square root and the
/// division that make it a unit. Scaling moves each of the three products by a few roundings,
/// so a sum far larger than those has the same sign either way.
#[inline(always)]
fn faces_away(cross: Vec3, seen: Vec3) -> Option<bool> {
    let sum = cross.dot(seen);
    let size = (cross.x * seen.x).abs() + (cross.y * seen.y).abs() + (cross.z * seen.z).abs();
    // Too small and the products may have lost bits; too large, or NaN, and it is not finite.
    (size > 1e-280 && size.is_finite() && sum.abs() > size * 1e-12).then_some(sum >= 0.0)
}

/// The unit normal a triangle is lit with, turned toward the eye, and whether it shows its
/// back; `None` when it is culled: of no size, not finite, or a back that is not drawn.
#[inline(always)]
pub(super) fn facing(cross: Vec3, seen: Vec3, cull_back_faces: bool) -> Option<(Vec3, bool)> {
    let away = faces_away(cross, seen);
    if cull_back_faces && away == Some(true) {
        return None;
    }
    let normal = cross.normalized()?;
    let back = away.unwrap_or_else(|| normal.dot(seen) >= 0.0);
    if back && cull_back_faces {
        return None;
    }
    Some((if back { -normal } else { normal }, back))
}

/// Whether the triangle `corners` (in camera space) crosses a frustum plane; `None` when it
/// lies wholly outside one.
#[inline(always)]
fn crossing(view: &View, containment: Containment, corners: [[f64; 3]; 3]) -> Option<bool> {
    if containment == Containment::Inside {
        return Some(false);
    }
    let mut crossing = false;
    for plane in view.planes() {
        let outside = map(corners, |corner| u8::from(plane.distance(corner) < 0.0));
        let outside = outside[0] + outside[1] + outside[2];
        if outside == 3 {
            return None;
        }
        crossing |= outside > 0;
    }
    Some(crossing)
}

/// `value` in `[0, 1]`, or `0` if it is not finite.
const fn share(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Prepare `mesh` through `instance`, keeping `coverage` of its pixels.
    pub(super) fn mesh_prims(
        geometry: &mut Geometry,
        view: &View,
        environment: &Environment,
        mesh: &Mesh,
        instance: &Instance,
        coverage: f64,
    ) {
        prepare_mesh(geometry, view, &Light::new(environment), mesh, instance, coverage);
    }
}

#[inline(always)]
fn prepare_mesh(
    geometry: &mut Geometry,
    view: &View,
    light: &Light,
    mesh: &Mesh,
    instance: &Instance,
    coverage: f64,
) {
    let Some((center, radius)) = mesh.bounding_sphere() else {
        return;
    };
    let affine = &instance.transform;
    let containment = view.sphere_test(affine.apply(center), radius * affine.stretch());
    if containment == Containment::Outside {
        geometry.stats.instances_culled += 1;
        return;
    }
    geometry.stats.instances_drawn += 1;
    let material = mesh.material();
    let setup = Setup::new(view, light, material, instance.tint, instance.tag, coverage);
    if setup.coverage <= 0.0 {
        return;
    }
    let normals = (material.shading == Shading::Gouraud).then(|| affine.normal_matrix());
    geometry.transformed.clear();
    // A loop: a closure handed to an iterator is not compiled for this function's vector
    // instructions unless it happens to be inlined.
    geometry.transformed.reserve(mesh.vertices().len());
    for vertex in mesh.vertices() {
        let world = affine.apply(vertex.position);
        let normal = match (&normals, vertex.normal) {
            (Some(matrix), Some(normal)) => transform_normal(matrix, normal),
            _ => None,
        };
        geometry.transformed.push(Transformed {
            world,
            camera: view.to_camera(world),
            normal,
        });
    }
    let faces = MovingFaces {
        view,
        containment,
        mirrored: affine.determinant() < 0.0,
        cull_back_faces: material.cull_back_faces,
    };
    for triangle in mesh.triangles() {
        geometry.stats.triangles_submitted += 1;
        if !prepare_triangle(geometry, view, &setup, mesh, triangle, &faces) {
            geometry.stats.triangles_culled += 1;
        }
    }
}

/// What is known of a triangle's face before it is lit and projected.
///
/// A trait and not two closures: a closure is not compiled for a kernel's vector instructions
/// unless it happens to be inlined, and its methods are `#[inline(always)]`.
trait Faces {
    /// What [`facing`] says of the triangle `corners` whose first the eye sees along `seen`.
    fn face(&self, corners: &[Transformed; 3], seen: Vec3) -> Option<(Vec3, bool)>;

    /// What [`crossing`] says of the triangle of the vertices `indices`, in camera space.
    fn crosses(&self, indices: [usize; 3], camera: [[f64; 3]; 3]) -> Option<bool>;
}

/// Faces of a mesh whose vertices were just transformed.
struct MovingFaces<'f> {
    view: &'f View,
    containment: Containment,
    mirrored: bool,
    cull_back_faces: bool,
}

impl Faces for MovingFaces<'_> {
    #[inline(always)]
    fn face(&self, [a, b, c]: &[Transformed; 3], seen: Vec3) -> Option<(Vec3, bool)> {
        // The world-space face normal; a mirroring transform reverses the winding.
        let cross = face_cross([a.world, b.world, c.world], self.mirrored);
        facing(cross, seen, self.cull_back_faces)
    }

    #[inline(always)]
    fn crosses(&self, _: [usize; 3], camera: [[f64; 3]; 3]) -> Option<bool> {
        crossing(self.view, self.containment, camera)
    }
}

/// Cull, light, clip and project one triangle of the instance being drawn; false when it was
/// culled.
#[inline(always)]
fn prepare_triangle(
    geometry: &mut Geometry,
    view: &View,
    setup: &Setup,
    mesh: &Mesh,
    triangle: &Triangle,
    faces: &impl Faces,
) -> bool {
    let indices = map(triangle.indices, |index| {
        usize::try_from(index).unwrap_or(usize::MAX)
    });
    let transformed = &geometry.transformed;
    let (Some(&first), Some(&second), Some(&third)) = (
        transformed.get(indices[0]),
        transformed.get(indices[1]),
        transformed.get(indices[2]),
    ) else {
        return false;
    };
    let corners = [first, second, third];
    if !corners.iter().all(|corner| {
        corner.world.is_finite() && corner.camera.iter().all(|value| value.is_finite())
    }) {
        return false;
    }
    let Some((normal, back)) = faces.face(&corners, first.world - setup.eye) else {
        return false;
    };
    let camera = map(corners, |corner| corner.camera);
    let Some(crossing) = faces.crosses(indices, camera) else {
        return false;
    };
    let gouraud = setup.material.shading == Shading::Gouraud;
    let colors = match triangle.color {
        // One colour under one light.
        Some(face) if !gouraud => [setup.shade(face, normal); 3],
        face => {
            let mut colors = [[0.0; 3]; 3];
            for ((color, index), corner) in colors.iter_mut().zip(indices).zip(&corners) {
                let base = match (face, mesh.vertices().get(index)) {
                    (Some(face), _) => face,
                    (None, Some(vertex)) => vertex.color,
                    (None, None) => Rgb::BLACK,
                };
                let normal = match corner.normal {
                    Some(vertex) if gouraud && back => -vertex,
                    Some(vertex) if gouraud => vertex,
                    _ => normal,
                };
                *color = setup.shade(base, normal);
            }
            colors
        }
    };
    // Identical corner colours (flat shading of one colour) skip per-pixel interpolation.
    let bits = map(colors, |color: [f64; 3]| map(color, f64::to_bits));
    let flat = (bits[0] == bits[1] && bits[1] == bits[2]).then(|| packed_color(colors[0]));
    let mut polygon = [ClipVertex::default(); MAX_CLIPPED];
    for (out, (position, color)) in polygon.iter_mut().zip(camera.into_iter().zip(colors)) {
        *out = ClipVertex { position, color };
    }
    let mut count = 3;
    if crossing {
        geometry.stats.triangles_clipped += 1;
        count = clip_polygon(&mut polygon, count, view.planes());
        if count < 3 {
            return false;
        }
    }
    let screen = project_polygon(view, &polygon[..count]);
    let size = [view.pixels().width, view.pixels().height];
    let (coverage, tag) = (setup.coverage, setup.tag);
    for index in 1..count - 1 {
        geometry.stats.triangles_rasterized += 1;
        let vertices = [screen[0], screen[index], screen[index + 1]];
        let points = map(vertices, |vertex| [vertex.x, vertex.y]);
        let Some(prim) = Prim::triangle(points, map(vertices, |v| v.inverse_depth), size) else {
            continue;
        };
        match flat {
            Some(color) if coverage >= 1.0 && tag == 0 => geometry.prims.push(prim.colored(color)),
            Some(color) => geometry.push(prim.colored(color), Look::Dithered { coverage, tag }),
            None => geometry.push(
                prim,
                Look::Blended {
                    colors: map(vertices, |vertex| vertex.color),
                    coverage,
                    tag,
                },
            ),
        }
    }
    true
}

/// A textured quad to prepare.
#[derive(Clone, Copy)]
pub(super) struct QuadPrims<'q> {
    pub quad: &'q TexturedQuad,
    pub material: &'q TextureMaterial,
    /// The texture's size, and its number for [`fill::draw`].
    pub size: Size,
    pub texture: u32,
    pub tag: u32,
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Prepare the quad `draw`.
    pub(super) fn quad_prims(
        geometry: &mut Geometry,
        view: &View,
        environment: &Environment,
        draw: &QuadPrims<'_>,
    ) {
        prepare_quad(geometry, view, &Light::new(environment), draw);
    }
}

#[inline(always)]
fn prepare_quad(geometry: &mut Geometry, view: &View, light: &Light, draw: &QuadPrims<'_>) {
    let corners = draw.quad.corners;
    if !corners.iter().all(|corner| corner.is_finite()) || draw.size.width == 0 {
        return;
    }
    let center = corners
        .iter()
        .fold(Vec3::ZERO, |sum, corner| sum.add_scaled(*corner, 0.25));
    let radius = corners
        .iter()
        .map(|corner| (*corner - center).length())
        .fold(0.0, f64::max);
    let containment = view.sphere_test(center, radius);
    if containment == Containment::Outside {
        geometry.stats.instances_culled += 1;
        return;
    }
    geometry.stats.instances_drawn += 1;
    let camera = map(corners, |corner| view.to_camera(corner));
    for indices in [[0, 1, 2], [0, 2, 3]] {
        geometry.stats.triangles_submitted += 1;
        if !prepare_half(geometry, view, light, draw, containment, &camera, indices) {
            geometry.stats.triangles_culled += 1;
        }
    }
}

/// Cull, light, clip and project the triangle `indices` of a quad with corners at `camera`
/// in camera space; false when it was culled.
#[inline(always)]
fn prepare_half(
    geometry: &mut Geometry,
    view: &View,
    light: &Light,
    draw: &QuadPrims<'_>,
    containment: Containment,
    camera: &[[f64; 3]; 4],
    indices: [usize; 3],
) -> bool {
    let material = draw.material;
    let [first, second, third] = map(indices, |index| draw.quad.corners[index]);
    // Front faces turn clockwise as seen (top-left, top-right, bottom-right).
    let cross = (third - first).cross(second - first);
    let seen = first - view.camera().eye;
    let Some((normal, _)) = facing(cross, seen, !material.two_sided) else {
        return false;
    };
    let factor = match material.shading {
        Shading::Unlit => [1.0; 3],
        Shading::Flat | Shading::Gouraud => light.shade([1.0; 3], normal, share(material.emissive)),
    };
    let Some(crossing) = crossing(view, containment, map(indices, |index| camera[index])) else {
        return false;
    };
    let mut polygon = [ClipVertex::default(); MAX_CLIPPED];
    for (out, index) in polygon.iter_mut().zip(indices) {
        let uv = draw.quad.uv[index];
        *out = ClipVertex {
            position: camera[index],
            color: [uv[0], uv[1], 0.0],
        };
    }
    let mut count = 3;
    if crossing {
        geometry.stats.triangles_clipped += 1;
        count = clip_polygon(&mut polygon, count, view.planes());
        if count < 3 {
            return false;
        }
    }
    let bias = if material.depth_bias.is_finite() {
        material.depth_bias.max(0.0)
    } else {
        0.0
    };
    let screen = project_polygon(view, &polygon[..count]);
    let size = [view.pixels().width, view.pixels().height];
    for index in 1..count - 1 {
        geometry.stats.triangles_rasterized += 1;
        let vertices = [screen[0], screen[index], screen[index + 1]];
        let points = map(vertices, |vertex| [vertex.x, vertex.y]);
        let Some(prim) = Prim::triangle(points, map(vertices, |v| v.inverse_depth), size) else {
            continue;
        };
        let look = TexturedLook {
            texture: draw.texture,
            uv: map(vertices, |vertex| [vertex.color[0], vertex.color[1]]),
            wrap: material.wrap,
            factor,
            scale: 1.0 + bias,
            // Two coplanar triangles snapped differently disagree about `1 / z` by up to its
            // change over a fraction of a pixel; a biased quad clears that too.
            offset: if bias > 0.0 {
                depth_slope(&vertices) / 64.0
            } else {
                0.0
            },
            tag: draw.tag,
        };
        geometry.push(prim, Look::Textured(look));
    }
    true
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Prepare recorded `draws`, the first of them the frame's `first`th: a prim's texture is
    /// that of the draw of its number.
    pub(super) fn scene_prims(
        geometry: &mut Geometry,
        view: &View,
        environment: &Environment,
        draws: &[Draw],
        first: usize,
        standing: &[(usize, Arc<Placed>)],
    ) {
        // Those of these draws whose meshes stand still, in the same order.
        let mut standing = &standing[standing.partition_point(|(number, _)| *number < first)..];
        let light = Light::new(environment);
        for (index, draw) in (first..).zip(draws) {
            match draw {
                Draw::Mesh(draw) => {
                    let (mesh, instance) = (&draw.mesh, &draw.instance);
                    if let [(number, placed), rest @ ..] = standing
                        && *number == index
                    {
                        let look = (instance.tint, instance.tag);
                        prepare_placed(geometry, view, &light, mesh, placed, look);
                        standing = rest;
                        continue;
                    }
                    prepare_mesh(geometry, view, &light, mesh, instance, draw.coverage);
                }
                Draw::Quad(draw) => {
                    let quad = QuadPrims {
                        quad: &draw.quad,
                        material: &draw.material,
                        size: draw.texture.size(),
                        texture: u32::try_from(index).unwrap_or(u32::MAX),
                        tag: draw.tag,
                    };
                    prepare_quad(geometry, view, &light, &quad);
                }
                Draw::Sprite(sprite) => prepare_sprite(geometry, view, sprite),
                Draw::Streak(streak) => prepare_streak(geometry, view, streak),
            }
        }
    }
}

/// The order key of a camera-space point: its coordinates' total order, lexicographically.
fn before(a: &[f64; 3], b: &[f64; 3]) -> bool {
    a.iter()
        .zip(b)
        .map(|(a, b)| a.total_cmp(b))
        .find(|ordering| ordering.is_ne())
        .is_some_and(std::cmp::Ordering::is_lt)
}

/// The point where `plane` cuts the segment `a b`, computed from its endpoints in a canonical
/// order so two triangles sharing the edge compute the same point.
#[inline(always)]
fn intersect(plane: &Plane, a: &ClipVertex, b: &ClipVertex) -> ClipVertex {
    let (from, to) = if before(&a.position, &b.position) {
        (a, b)
    } else {
        (b, a)
    };
    let d_from = plane.distance(from.position);
    let d_to = plane.distance(to.position);
    let t = d_from / (d_from - d_to);
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let lerp = |x: f64, y: f64| (y - x).mul_add(t, x);
    ClipVertex {
        position: array(|i| lerp(from.position[i], to.position[i])),
        color: array(|i| lerp(from.color[i], to.color[i])),
    }
}

/// Clip the convex polygon `polygon[..count]` by every plane (Sutherland–Hodgman), in place;
/// returns the new count.
#[inline(always)]
fn clip_polygon(
    polygon: &mut [ClipVertex; MAX_CLIPPED],
    count: usize,
    planes: &[Plane; 6],
) -> usize {
    let mut count = count;
    let mut output = [ClipVertex::default(); MAX_CLIPPED];
    for plane in planes {
        if count == 0 {
            break;
        }
        let input = &polygon[..count];
        if input
            .iter()
            .all(|vertex| plane.distance(vertex.position) >= 0.0)
        {
            continue;
        }
        let mut written = 0;
        for index in 0..count {
            let current = input[index];
            let next = input[(index + 1) % count];
            let current_in = plane.distance(current.position) >= 0.0;
            let next_in = plane.distance(next.position) >= 0.0;
            if current_in && written < MAX_CLIPPED {
                output[written] = current;
                written += 1;
            }
            if current_in != next_in && written < MAX_CLIPPED {
                output[written] = intersect(plane, &current, &next);
                written += 1;
            }
        }
        polygon[..written].copy_from_slice(&output[..written]);
        count = written;
    }
    count
}
