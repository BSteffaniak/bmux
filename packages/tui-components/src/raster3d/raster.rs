//! Drawing meshes into a [`FrameBuffer`]: transform, cull, light, clip, project and fill.

use bmux_color::Rgb;

use super::frame::{FrameBuffer, pack, unpack};
use super::mesh::{Material, Mesh, Shading, Triangle};
use super::texture::{Texture, TextureMaterial, TexturedQuad, Wrap};
use super::transform::{Affine, transform_normal};
use super::view::{Containment, Environment, Plane, View};
use crate::world::Vec3;

mod prepared;
pub use prepared::PreparedMesh;

/// Sub-pixel precision of projected vertices: 1/256 pixel.
const SUBPIXEL_BITS: u32 = 8;
const SUBPIXEL: f64 = 256.0;
const HALF_PIXEL: i64 = 128;

/// The most vertices a triangle clipped by six planes can have.
const MAX_CLIPPED: usize = 9;

/// A mesh placed in the world: a transform and an optional tint multiplied into every colour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Instance {
    /// Where and how the mesh stands.
    pub transform: Affine,
    /// A colour every vertex and face colour is multiplied by (white changes nothing).
    pub tint: Option<Rgb>,
}

impl Instance {
    /// The mesh through `transform`, untinted.
    #[must_use]
    pub const fn new(transform: Affine) -> Self {
        Self {
            transform,
            tint: None,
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
    containment: Containment,
    /// The share of pixels kept (screen-door transparency), `1` for all.
    coverage: f64,
}

impl Setup {
    fn new(
        view: &View,
        environment: &Environment,
        material: Material,
        tint: Option<Rgb>,
        containment: Containment,
        coverage: f64,
    ) -> Self {
        let emissive = if material.emissive.is_finite() {
            material.emissive.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            light: Light::new(environment),
            emissive,
            tint: tint
                .map(|tint| [tint.r, tint.g, tint.b].map(|channel| f64::from(channel) / 255.0)),
            eye: view.camera().eye,
            material,
            containment,
            coverage: if coverage.is_nan() {
                0.0
            } else {
                coverage.clamp(0.0, 1.0)
            },
        }
    }
}

fn face_normal([a, b, c]: [Vec3; 3], mirrored: bool) -> Option<Vec3> {
    let cross = (b - a).cross(c - a);
    (if mirrored { -cross } else { cross }).normalized()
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
            color: [c.r, c.g, c.b].map(|channel| f64::from(channel) / 255.0),
            ambient,
        }
    }

    /// `base` (0–255) lit along `normal`, glowing by `emissive`.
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

/// Caller-owned scratch, reused across frames.
///
/// Vertex scratch grows to the largest mesh drawn. Prepared meshes crossing the
/// frustum also use one byte per vertex for plane tests, reused up to the largest
/// such mesh.
#[derive(Debug, Clone, Default)]
pub struct Rasterizer {
    transformed: Vec<Transformed>,
    outcodes: Vec<u8>,
    /// [`Self::light`]'s scratch.
    pub(super) lighting: super::effects::LightScratch,
    pub(super) stats: RasterStats,
}

impl Rasterizer {
    /// A rasterizer with no scratch yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            transformed: Vec::new(),
            outcodes: Vec::new(),
            lighting: super::effects::LightScratch::new(),
            stats: RasterStats {
                instances_drawn: 0,
                instances_culled: 0,
                triangles_submitted: 0,
                triangles_culled: 0,
                triangles_clipped: 0,
                triangles_rasterized: 0,
                pixels_written: 0,
            },
        }
    }

    /// What was drawn since the last [`Self::begin`].
    #[must_use]
    pub const fn stats(&self) -> RasterStats {
        self.stats
    }

    /// Start a frame: size `frame` for the view, clear it to the sky and reset the statistics.
    pub fn begin(&mut self, frame: &mut FrameBuffer, view: &View, environment: &Environment) {
        frame.resize_pixels(view.pixels());
        frame.clear(environment.sky);
        self.stats = RasterStats::default();
    }

    /// Reset the statistics alone, for a frame with nothing to draw.
    pub(super) fn reset_stats(&mut self) {
        self.stats = RasterStats::default();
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
        if frame.pixels() != view.pixels() {
            frame.resize_pixels(view.pixels());
            frame.clear(environment.sky);
        }
        let Some((center, radius)) = mesh.bounding_sphere() else {
            return;
        };
        let affine = &instance.transform;
        let containment = view.sphere_test(affine.apply(center), radius * affine.stretch());
        if containment == Containment::Outside {
            self.stats.instances_culled += 1;
            return;
        }
        self.stats.instances_drawn += 1;
        let material = mesh.material();
        let gouraud = material.shading == Shading::Gouraud;
        let normals = gouraud.then(|| affine.normal_matrix());
        self.transformed.clear();
        self.transformed
            .extend(mesh.vertices().iter().map(|vertex| {
                let world = affine.apply(vertex.position);
                Transformed {
                    world,
                    camera: view.to_camera(world),
                    normal: normals
                        .as_ref()
                        .zip(vertex.normal)
                        .and_then(|(matrix, normal)| transform_normal(matrix, normal)),
                }
            }));
        let mirrored = affine.determinant() < 0.0;
        let setup = Setup::new(
            view,
            environment,
            material,
            instance.tint,
            containment,
            coverage,
        );
        if setup.coverage <= 0.0 {
            return;
        }
        for triangle in mesh.triangles() {
            self.stats.triangles_submitted += 1;
            if !self.triangle::<false>(frame, view, &setup, mesh, triangle, |points| {
                face_normal(points, mirrored)
            }) {
                self.stats.triangles_culled += 1;
            }
        }
    }

    /// Project a clipped convex polygon and fill it as a fan.
    fn fill_polygon(
        &mut self,
        frame: &mut FrameBuffer,
        view: &View,
        polygon: &[ClipVertex],
        flat: Option<Rgb>,
        coverage: f64,
    ) {
        let screen = project_polygon(view, polygon);
        for index in 1..polygon.len().saturating_sub(1) {
            self.stats.triangles_rasterized += 1;
            self.stats.pixels_written += fill(
                frame,
                [screen[0], screen[index], screen[index + 1]],
                flat,
                coverage,
            );
        }
    }

    /// Cull, light, clip and fill one triangle of the instance being drawn; false when it was
    /// culled.
    fn triangle<const PREPARED: bool>(
        &mut self,
        frame: &mut FrameBuffer,
        view: &View,
        setup: &Setup,
        mesh: &Mesh,
        triangle: &Triangle,
        normal_for: impl FnOnce([Vec3; 3]) -> Option<Vec3>,
    ) -> bool {
        let indices = triangle
            .indices
            .map(|index| usize::try_from(index).unwrap_or(usize::MAX));
        let (Some(&first), Some(&second), Some(&third)) = (
            self.transformed.get(indices[0]),
            self.transformed.get(indices[1]),
            self.transformed.get(indices[2]),
        ) else {
            return false;
        };
        let corners = [first, second, third];
        if !corners.iter().all(|corner| {
            corner.world.is_finite() && corner.camera.iter().all(|value| value.is_finite())
        }) {
            return false;
        }
        let Some(mut normal) = normal_for(corners.map(|corner| corner.world)) else {
            return false;
        };
        let back = normal.dot(first.world - setup.eye) >= 0.0;
        if back {
            if setup.material.cull_back_faces {
                return false;
            }
            normal = -normal;
        }
        let crossing = if setup.containment == Containment::Inside {
            false
        } else if PREPARED {
            let [a, b, c] = indices.map(|i| self.outcodes[i]);
            if a & b & c != 0 {
                return false;
            }
            a | b | c != 0
        } else {
            let mut crossing = false;
            for plane in view.planes() {
                let outside = corners
                    .iter()
                    .filter(|corner| plane.distance(corner.camera) < 0.0)
                    .count();
                if outside == 3 {
                    return false;
                }
                crossing |= outside > 0;
            }
            crossing
        };
        let colors: [[f64; 3]; 3] = std::array::from_fn(|corner| {
            let base = triangle
                .color
                .or_else(|| {
                    mesh.vertices()
                        .get(indices[corner])
                        .map(|vertex| vertex.color)
                })
                .unwrap_or(Rgb::BLACK);
            let mut base = [base.r, base.g, base.b].map(f64::from);
            if let Some(tint) = setup.tint {
                for (channel, tint) in base.iter_mut().zip(tint) {
                    *channel *= tint;
                }
            }
            match setup.material.shading {
                Shading::Unlit => base,
                Shading::Flat => setup.light.shade(base, normal, setup.emissive),
                Shading::Gouraud => {
                    let vertex_normal = corners[corner]
                        .normal
                        .map_or(normal, |vertex| if back { -vertex } else { vertex });
                    setup.light.shade(base, vertex_normal, setup.emissive)
                }
            }
        });
        let mut polygon = [ClipVertex::default(); MAX_CLIPPED];
        for (out, (corner, color)) in polygon.iter_mut().zip(corners.iter().zip(colors)) {
            *out = ClipVertex {
                position: corner.camera,
                color,
            };
        }
        let mut count = 3;
        if crossing {
            self.stats.triangles_clipped += 1;
            count = clip_polygon(&mut polygon, count, view.planes());
            if count < 3 {
                return false;
            }
        }
        // Identical corner colours (flat shading of one colour) skip per-pixel interpolation.
        let bits = colors.map(|color| color.map(f64::to_bits));
        let flat = (bits[0] == bits[1] && bits[1] == bits[2]).then(|| to_rgb(colors[0]));
        self.fill_polygon(frame, view, &polygon[..count], flat, setup.coverage);
        true
    }

    /// Draw `texture` on `quad` into `frame` with a depth test, writing `tag` into every pixel
    /// it shows ([`FrameBuffer::tag`]; use a tag other than `0`, which meshes and the sky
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
        if frame.pixels() != view.pixels() {
            frame.resize_pixels(view.pixels());
            frame.clear(environment.sky);
        }
        let corners = quad.corners;
        if !corners.iter().all(|corner| corner.is_finite()) || texture.size().width == 0 {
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
            self.stats.instances_culled += 1;
            return;
        }
        self.stats.instances_drawn += 1;
        let setup = QuadSetup {
            light: Light::new(environment),
            emissive: if material.emissive.is_finite() {
                material.emissive.clamp(0.0, 1.0)
            } else {
                0.0
            },
            bias: if material.depth_bias.is_finite() {
                material.depth_bias.max(0.0)
            } else {
                0.0
            },
            eye: view.camera().eye,
            camera: corners.map(|corner| view.to_camera(corner)),
            containment,
        };
        for indices in [[0, 1, 2], [0, 2, 3]] {
            self.stats.triangles_submitted += 1;
            if !self.textured_triangle(frame, view, quad, texture, material, &setup, indices, tag) {
                self.stats.triangles_culled += 1;
            }
        }
    }

    /// Cull, light, clip and fill one triangle of a textured quad; false when it was culled.
    #[allow(clippy::too_many_arguments)] // One triangle of one draw_textured call.
    fn textured_triangle(
        &mut self,
        frame: &mut FrameBuffer,
        view: &View,
        quad: &TexturedQuad,
        texture: &Texture,
        material: &TextureMaterial,
        setup: &QuadSetup,
        indices: [usize; 3],
        tag: u32,
    ) -> bool {
        let [first, second, third] = indices.map(|index| quad.corners[index]);
        // Front faces turn clockwise as seen (top-left, top-right, bottom-right).
        let Some(mut normal) = (third - first).cross(second - first).normalized() else {
            return false;
        };
        if normal.dot(first - setup.eye) >= 0.0 {
            if !material.two_sided {
                return false;
            }
            normal = -normal;
        }
        let factor = match material.shading {
            Shading::Unlit => [1.0; 3],
            Shading::Flat | Shading::Gouraud => setup.light.shade([1.0; 3], normal, setup.emissive),
        };
        let camera = &setup.camera;
        let mut polygon = [ClipVertex::default(); MAX_CLIPPED];
        for (out, index) in polygon.iter_mut().zip(indices) {
            let uv = quad.uv[index];
            *out = ClipVertex {
                position: camera[index],
                color: [uv[0], uv[1], 0.0],
            };
        }
        let mut crossing = false;
        if setup.containment != Containment::Inside {
            for plane in view.planes() {
                let outside = indices
                    .iter()
                    .filter(|&&index| plane.distance(camera[index]) < 0.0)
                    .count();
                if outside == 3 {
                    return false;
                }
                crossing |= outside > 0;
            }
        }
        let mut count = 3;
        if crossing {
            self.stats.triangles_clipped += 1;
            count = clip_polygon(&mut polygon, count, view.planes());
            if count < 3 {
                return false;
            }
        }
        let screen = project_polygon(view, &polygon[..count]);
        for index in 1..count - 1 {
            let vertices = [screen[0], screen[index], screen[index + 1]];
            let fill = TexturedFill {
                texture,
                wrap: material.wrap,
                factor,
                scale: 1.0 + setup.bias,
                // Two coplanar triangles snapped differently disagree about `1 / z` by up to its
                // change over a fraction of a pixel; a biased quad clears that too.
                offset: if setup.bias > 0.0 {
                    depth_slope(&vertices) / 64.0
                } else {
                    0.0
                },
                tag,
            };
            self.stats.triangles_rasterized += 1;
            self.stats.pixels_written += fill_textured(frame, vertices, &fill);
        }
        true
    }

    /// Finish a frame: mix every covered pixel toward the sky by the environment's fog at its
    /// depth (once per pixel, whatever was drawn over it).
    pub fn finish(&mut self, frame: &mut FrameBuffer, environment: &Environment) {
        apply_fog(frame, environment);
    }
}

/// Project a clipped polygon: pixel positions, `1 / z`, and attributes over `z`.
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
            color: vertex.color.map(|channel| channel * inverse),
        };
    }
    screen
}

/// How fast `1 / z` changes across a projected triangle: the sum of its gradient's absolute
/// components, per pixel (`0` for a degenerate triangle).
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

/// What both triangles of a textured quad share.
struct QuadSetup {
    light: Light,
    emissive: f64,
    /// The material's depth bias, sanitized.
    bias: f64,
    eye: Vec3,
    /// The corners in camera space.
    camera: [[f64; 3]; 4],
    containment: Containment,
}

/// What every pixel of a textured triangle shares.
struct TexturedFill<'t> {
    texture: &'t Texture,
    wrap: Wrap,
    /// The light per channel, multiplied into each texel.
    factor: [f64; 3],
    /// The factor `1 / z` is multiplied by for the depth test, and what is added after.
    scale: f64,
    offset: f64,
    tag: u32,
}

/// Fill a projected triangle whose attributes are texture coordinates `(u, v)` with its
/// texels, with a depth test; transparent texels write nothing. Returns the pixels written.
fn fill_textured(
    frame: &mut FrameBuffer,
    vertices: [ScreenVertex; 3],
    fill: &TexturedFill<'_>,
) -> u64 {
    let Some(triangle) = FixedTriangle::snap(vertices.map(|vertex| [vertex.x, vertex.y])) else {
        return 0;
    };
    let size = frame.pixels();
    let width = usize::from(size.width);
    let mut written = 0;
    let depth = vertices.map(|vertex| vertex.inverse_depth);
    let uv = vertices.map(|vertex| [vertex.color[0], vertex.color[1]]);
    let FrameBuffer {
        color: frame_color,
        depth: frame_depth,
        tags: frame_tags,
        ..
    } = frame;
    cover(triangle, size.width, size.height, |x, y, weights, area| {
        #[allow(clippy::cast_precision_loss)] // Weights and areas are far below 2^52.
        let (w0, w1, w2, scale) = (
            weights[0] as f64,
            weights[1] as f64,
            weights[2] as f64,
            1.0 / area as f64,
        );
        let inverse = w0.mul_add(depth[0], w1.mul_add(depth[1], w2 * depth[2])) * scale;
        let biased = inverse.mul_add(fill.scale, fill.offset);
        let index = usize::from(y) * width + usize::from(x);
        let Some(stored) = frame_depth.get_mut(index) else {
            return;
        };
        if biased <= *stored {
            return;
        }
        let z = 1.0 / inverse;
        let [u, v] = [0, 1].map(|axis| {
            w0.mul_add(uv[0][axis], w1.mul_add(uv[1][axis], w2 * uv[2][axis])) * scale * z
        });
        let Some(texel) = fill.texture.sample(u, v, fill.wrap) else {
            return;
        };
        *stored = biased;
        let color = to_rgb([
            f64::from(texel.r) * fill.factor[0],
            f64::from(texel.g) * fill.factor[1],
            f64::from(texel.b) * fill.factor[2],
        ]);
        if let Some(pixel) = frame_color.get_mut(index) {
            *pixel = pack(color);
        }
        if let Some(pixel_tag) = frame_tags.get_mut(index) {
            *pixel_tag = fill.tag;
        }
        written += 1;
    });
    written
}

/// Mix every covered pixel toward the sky by the fog at its depth.
fn apply_fog(frame: &mut FrameBuffer, environment: &Environment) {
    let fog = environment.fog;
    if fog == super::view::Fog::None {
        return;
    }
    let sky = [environment.sky.r, environment.sky.g, environment.sky.b].map(f64::from);
    for (color, &inverse) in frame.color.iter_mut().zip(&frame.depth) {
        if inverse <= 0.0 {
            continue;
        }
        let amount = fog.amount(1.0 / inverse);
        if amount <= 0.0 {
            continue;
        }
        let base = unpack(*color);
        let base = [base.r, base.g, base.b].map(f64::from);
        let mut mixed = [0.0; 3];
        for ((out, base), sky) in mixed.iter_mut().zip(base).zip(sky) {
            *out = (sky - base).mul_add(amount, base);
        }
        *color = pack(to_rgb(mixed));
    }
}

/// A colour of channels 0–255 (clamped, rounded) as [`Rgb`].
fn to_rgb(color: [f64; 3]) -> Rgb {
    let channel = |value: f64| {
        let value = if value.is_nan() {
            0.0
        } else {
            value.clamp(0.0, 255.0)
        };
        // In range after the clamp.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let byte = value.round() as u8;
        byte
    };
    Rgb::new(channel(color[0]), channel(color[1]), channel(color[2]))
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
        position: std::array::from_fn(|i| lerp(from.position[i], to.position[i])),
        color: std::array::from_fn(|i| lerp(from.color[i], to.color[i])),
    }
}

/// Clip the convex polygon `polygon[..count]` by every plane (Sutherland–Hodgman), in place;
/// returns the new count.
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

/// A projected triangle in fixed point: pixel positions in 1/256 pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FixedTriangle {
    pub(super) x: [i64; 3],
    pub(super) y: [i64; 3],
}

impl FixedTriangle {
    /// Snap pixel positions to the fixed-point grid; `None` for a non-finite or far-out point.
    pub(super) fn snap(points: [[f64; 2]; 3]) -> Option<Self> {
        // Far beyond any guard band, small enough that edge values never overflow.
        let limit = f64::from(1_u32 << 26);
        let snap = |value: f64| {
            let scaled = (value * SUBPIXEL).round();
            // Bounded by the check just made.
            #[allow(clippy::cast_possible_truncation)]
            (scaled.is_finite() && scaled.abs() < limit).then_some(scaled as i64)
        };
        let mut x = [0; 3];
        let mut y = [0; 3];
        for (index, point) in points.iter().enumerate() {
            x[index] = snap(point[0])?;
            y[index] = snap(point[1])?;
        }
        Some(Self { x, y })
    }

    /// Twice the signed area, in square subpixels: positive when the triangle turns clockwise on
    /// screen (`y` down).
    pub(super) const fn area(&self) -> i64 {
        (self.x[1] - self.x[0]) * (self.y[2] - self.y[0])
            - (self.y[1] - self.y[0]) * (self.x[2] - self.x[0])
    }
}

/// Visit every pixel of a `width × height` buffer whose centre the triangle covers under the
/// top-left rule, with the three edge values there (each vertex's barycentric weight times
/// the doubled area, in the order of the vertices) and the doubled area. Either winding is
/// accepted; a zero-area triangle covers nothing.
pub(super) fn cover(
    triangle: FixedTriangle,
    width: u16,
    height: u16,
    mut visit: impl FnMut(u16, u16, [i64; 3], i64),
) {
    let mut t = triangle;
    let mut area = t.area();
    if area == 0 || width == 0 || height == 0 {
        return;
    }
    // Make the winding positive; remember to report weights in the caller's vertex order.
    let swapped = area < 0;
    if swapped {
        t.x.swap(1, 2);
        t.y.swap(1, 2);
        area = -area;
    }
    let min_x = t.x.iter().copied().min().unwrap_or(0);
    let max_x = t.x.iter().copied().max().unwrap_or(0);
    let min_y = t.y.iter().copied().min().unwrap_or(0);
    let max_y = t.y.iter().copied().max().unwrap_or(0);
    let unit = 1_i64 << SUBPIXEL_BITS;
    // Pixels whose centres p · 256 + 128 lie within the bounds.
    let first = |min: i64| (min - HALF_PIXEL + unit - 1).div_euclid(unit).max(0);
    let last = |max: i64, size: u16| (max - HALF_PIXEL).div_euclid(unit).min(i64::from(size) - 1);
    let (x0, x1) = (first(min_x), last(max_x, width));
    let (y0, y1) = (first(min_y), last(max_y, height));
    if x0 > x1 || y0 > y1 {
        return;
    }
    // Edge `i` runs from vertex `i + 1` to vertex `i + 2` (opposite vertex `i`), so its value
    // is vertex `i`'s weight. E(p) = (bx − ax)(py − ay) − (by − ay)(px − ax).
    let mut step_x = [0_i64; 3];
    let mut step_y = [0_i64; 3];
    let mut row = [0_i64; 3];
    let mut bias = [0_i64; 3];
    let start_x = x0 * unit + HALF_PIXEL;
    let start_y = y0 * unit + HALF_PIXEL;
    for edge in 0..3 {
        let (a, b) = ((edge + 1) % 3, (edge + 2) % 3);
        let (dx, dy) = (t.x[b] - t.x[a], t.y[b] - t.y[a]);
        step_x[edge] = -dy * unit;
        step_y[edge] = dx * unit;
        row[edge] = dx * (start_y - t.y[a]) - dy * (start_x - t.x[a]);
        // Top edge: horizontal, going right; left edge: going up (clockwise on a `y`-down
        // screen). Other edges own no pixel centre exactly on them.
        let top_left = (dy == 0 && dx > 0) || dy < 0;
        bias[edge] = i64::from(!top_left);
    }
    let columns = x1 - x0;
    for py in y0..=y1 {
        // The columns of this row inside all three edges, solved from each edge's value at
        // the row's first pixel and its step (exact integer arithmetic, so the same pixels
        // the per-pixel test takes), instead of testing every pixel of the bounding box.
        let (mut from, mut to) = (0, columns);
        for edge in 0..3 {
            let (value, step) = (row[edge] - bias[edge], step_x[edge]);
            match step.cmp(&0) {
                std::cmp::Ordering::Greater => {
                    from = from
                        .max((-value).div_euclid(step) + i64::from((-value).rem_euclid(step) != 0));
                }
                std::cmp::Ordering::Less => to = to.min(value.div_euclid(-step)),
                std::cmp::Ordering::Equal if value < 0 => to = -1,
                std::cmp::Ordering::Equal => {}
            }
        }
        if from <= to {
            let mut values: [i64; 3] = std::array::from_fn(|edge| row[edge] + from * step_x[edge]);
            for px in x0 + from..=x0 + to {
                let weights = if swapped {
                    [values[0], values[2], values[1]]
                } else {
                    values
                };
                // Inside the buffer: px < width and py < height.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                visit(px as u16, py as u16, weights, area);
                for (value, step) in values.iter_mut().zip(step_x) {
                    *value += step;
                }
            }
        }
        for (value, step) in row.iter_mut().zip(step_y) {
            *value += step;
        }
    }
}

/// Whether pixel `(x, y)` is kept at `coverage` (screen-door transparency): its threshold in
/// the 4 × 4 Bayer pattern, `(level + 0.5) / 16`, lies below the coverage. Every pixel is kept
/// at `1` and none at `0`.
pub(super) fn screen_door(x: u16, y: u16, coverage: f64) -> bool {
    const BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    coverage >= 1.0
        || (f64::from(BAYER[usize::from(y % 4)][usize::from(x % 4)]) + 0.5) / 16.0 < coverage
}

/// Fill a projected triangle with a depth test, keeping `coverage` of its pixels
/// ([`screen_door`]); returns the pixels written.
fn fill(
    frame: &mut FrameBuffer,
    vertices: [ScreenVertex; 3],
    flat: Option<Rgb>,
    coverage: f64,
) -> u64 {
    // An opaque draw (nearly every one) is filled without the per-pixel test, which cost about
    // a tenth of the city racer's draw at 8 x 16 pixels per cell.
    if coverage >= 1.0 {
        fill_kept(frame, vertices, flat, |_, _| true)
    } else {
        fill_kept(frame, vertices, flat, |x, y| screen_door(x, y, coverage))
    }
}

/// [`fill`], keeping the pixels `keep` keeps.
fn fill_kept(
    frame: &mut FrameBuffer,
    vertices: [ScreenVertex; 3],
    flat: Option<Rgb>,
    keep: impl Fn(u16, u16) -> bool,
) -> u64 {
    let Some(triangle) = FixedTriangle::snap(vertices.map(|vertex| [vertex.x, vertex.y])) else {
        return 0;
    };
    let size = frame.pixels();
    let width = usize::from(size.width);
    let mut written = 0;
    let depth = vertices.map(|vertex| vertex.inverse_depth);
    let colors = vertices.map(|vertex| vertex.color);
    let FrameBuffer {
        color: frame_color,
        depth: frame_depth,
        tags: frame_tags,
        ..
    } = frame;
    cover(triangle, size.width, size.height, |x, y, weights, area| {
        #[allow(clippy::cast_precision_loss)] // Weights and areas are far below 2^52.
        let (w0, w1, w2, scale) = (
            weights[0] as f64,
            weights[1] as f64,
            weights[2] as f64,
            1.0 / area as f64,
        );
        if !keep(x, y) {
            return;
        }
        let inverse = w0.mul_add(depth[0], w1.mul_add(depth[1], w2 * depth[2])) * scale;
        let index = usize::from(y) * width + usize::from(x);
        let Some(stored) = frame_depth.get_mut(index) else {
            return;
        };
        if inverse <= *stored {
            return;
        }
        *stored = inverse;
        let color = flat.unwrap_or_else(|| {
            let z = 1.0 / inverse;
            to_rgb(std::array::from_fn(|channel| {
                w0.mul_add(
                    colors[0][channel],
                    w1.mul_add(colors[1][channel], w2 * colors[2][channel]),
                ) * scale
                    * z
            }))
        });
        if let Some(pixel) = frame_color.get_mut(index) {
            *pixel = pack(color);
        }
        if let Some(tag) = frame_tags.get_mut(index) {
            *tag = 0;
        }
        written += 1;
    });
    written
}
