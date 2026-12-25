//! A recorded scene turned into what the GPU draws. Everything that needs `f64` happens here:
//! camera-relative transforms, and whole quads, sprites and streaks, of which there are few.
//! Meshes keep their vertices on the GPU.

use bmux_gpu::wgpu;
use bmux_tui_components::raster3d::{
    Draw, Environment, MeshDraw, QuadDraw, RasterStats, SceneList, Shading, Sprite, Streak, Wrap,
};
use bmux_tui_components::world::Vec3;

use crate::assets::{Assets, MeshBuffers};
use crate::projection::{Camera, Projection};
use crate::words::{packed, word};

pub const INSTANCE_WORDS: usize = 26;
pub const QUAD_WORDS: usize = 11;
pub const SHAPE_WORDS: usize = 25;

const UNLIT: u32 = 1;
const MIRRORED: u32 = 2;

/// Which of the mesh pipelines an instance needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeshKind {
    /// Its back faces are culled.
    OneSided { mirrored: bool, dithered: bool },
    /// Both sides are drawn.
    TwoSided,
}

/// One draw call. They keep the scene's order, so of two draws at one depth the first stays.
#[derive(Debug)]
pub enum Step {
    Mesh {
        buffers: MeshBuffers,
        kind: MeshKind,
        /// Its instances.
        first: u32,
        count: u32,
    },
    Quads {
        texture: wgpu::BindGroup,
        /// The texture's identity, to draw quads that share it together.
        id: u64,
        first: u32,
        count: u32,
    },
    Shapes {
        first: u32,
        count: u32,
    },
}

/// A scene ready to be sent, keeping its allocations.
#[derive(Debug, Default)]
pub struct Prepared {
    pub instances: Vec<u32>,
    pub quads: Vec<u32>,
    pub shapes: Vec<u32>,
    pub steps: Vec<Step>,
    pub stats: RasterStats,
}

fn count(length: usize) -> u32 {
    u32::try_from(length).unwrap_or(u32::MAX)
}

/// `value` in `[0, 1]`, or `0` if it is not finite, as the CPU takes shares.
const fn share(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// The directional light, prepared once.
#[derive(Debug, Clone, Copy)]
pub struct Sun {
    pub toward: Vec3,
    pub color: [f64; 3],
    pub ambient: f64,
}

impl Sun {
    pub fn new(environment: &Environment) -> Self {
        let color = environment.light.color;
        Self {
            toward: (-environment.light.direction)
                .normalized()
                .unwrap_or(Vec3::Y),
            color: [color.r, color.g, color.b].map(|channel| f64::from(channel) / 255.0),
            ambient: share(environment.ambient),
        }
    }

    /// The factor of each channel of a surface with `normal`, glowing by `emissive`.
    fn factor(&self, normal: Vec3, emissive: f64) -> [f64; 3] {
        let direct = (1.0 - self.ambient) * normal.dot(self.toward).max(0.0);
        self.color.map(|light| {
            let factor = direct.mul_add(light, self.ambient);
            (1.0 - factor).mul_add(emissive, factor)
        })
    }
}

impl Prepared {
    /// Take `scene`, `samples` per pixel of its view, whose meshes and textures `assets` holds.
    /// The projection comes back with the headroom its quads need.
    pub fn fill<'v>(
        &mut self,
        scene: &SceneList,
        mut projection: Projection<'v>,
        samples: [u16; 2],
        assets: &mut Assets,
    ) -> Result<Projection<'v>, String> {
        self.instances.clear();
        self.quads.clear();
        self.shapes.clear();
        self.steps.clear();
        self.stats = RasterStats::default();
        let sun = Sun::new(scene.environment());
        projection.headroom = headroom(scene, &projection);
        for draw in scene.all_draws() {
            match draw {
                Draw::Mesh(draw) => self.mesh(draw, &projection, assets)?,
                Draw::Quad(draw) => self.quad(draw, &projection, &sun, assets)?,
                Draw::Sprite(sprite) => self.sprite(sprite, &projection, samples),
                Draw::Streak(streak) => self.streak(streak, &projection, samples),
            }
        }
        Ok(projection)
    }

    fn mesh(
        &mut self,
        draw: &MeshDraw,
        projection: &Projection<'_>,
        assets: &mut Assets,
    ) -> Result<(), String> {
        let affine = &draw.instance.transform;
        let Some((center, radius)) = draw.mesh.bounding_sphere() else {
            return Ok(());
        };
        if !projection
            .view
            .sphere_visible(affine.apply(center), radius * affine.stretch())
        {
            self.stats.instances_culled += 1;
            return Ok(());
        }
        self.stats.instances_drawn += 1;
        // NaN shows nothing.
        let coverage = share(draw.coverage.min(1.0));
        if draw.coverage.is_nan() || coverage <= 0.0 {
            return Ok(());
        }
        self.stats.triangles_submitted += draw.mesh.triangles().len() as u64;
        let Some(buffers) = assets.mesh(&draw.mesh)? else {
            return Ok(());
        };
        let material = draw.mesh.material();
        let mirrored = affine.determinant() < 0.0;
        let kind = if material.cull_back_faces {
            MeshKind::OneSided {
                mirrored,
                dithered: coverage < 1.0,
            }
        } else {
            MeshKind::TwoSided
        };
        let first = count(self.instances.len() / INSTANCE_WORDS);
        for row in projection.local(affine, center) {
            self.instances.extend(row.map(word));
        }
        // Only the directions of the normals matter: scaled so that no size leaves `f32`.
        let normals = projection.rows(&affine.normal_matrix());
        let largest = normals
            .iter()
            .flatten()
            .fold(0.0_f64, |largest, value| largest.max(value.abs()));
        let scale = if largest > 0.0 && largest.is_finite() {
            1.0 / largest
        } else {
            0.0
        };
        for row in normals {
            self.instances.extend(row.map(|value| word(value * scale)));
        }
        let tint = draw
            .instance
            .tint
            .map_or([255; 4], |tint| [tint.r, tint.g, tint.b, 255]);
        let unlit = material.shading == Shading::Unlit;
        self.instances.extend([
            packed(tint),
            word(share(material.emissive)),
            word(coverage),
            (if unlit { UNLIT } else { 0 }) | (if mirrored { MIRRORED } else { 0 }),
            draw.instance.tag,
        ]);
        if let Some(Step::Mesh {
            buffers: last,
            kind: last_kind,
            count,
            ..
        }) = self.steps.last_mut()
            && *last_kind == kind
            && last.key == buffers.key
        {
            *count += 1;
        } else {
            self.steps.push(Step::Mesh {
                buffers,
                kind,
                first,
                count: 1,
            });
        }
        Ok(())
    }

    fn quad(
        &mut self,
        draw: &QuadDraw,
        projection: &Projection<'_>,
        sun: &Sun,
        assets: &mut Assets,
    ) -> Result<(), String> {
        let corners = draw.quad.corners;
        let size = draw.texture.size();
        if !corners.iter().all(|corner| corner.is_finite()) || size.width == 0 || size.height == 0 {
            return Ok(());
        }
        let center = corners
            .iter()
            .fold(Vec3::ZERO, |sum, corner| sum.add_scaled(*corner, 0.25));
        let radius = corners
            .iter()
            .map(|corner| (*corner - center).length())
            .fold(0.0, f64::max);
        if !projection.view.sphere_visible(center, radius) {
            self.stats.instances_culled += 1;
            return Ok(());
        }
        self.stats.instances_drawn += 1;
        let material = &draw.material;
        let first = count(self.quads.len() / QUAD_WORDS);
        for indices in HALVES {
            self.stats.triangles_submitted += 1;
            let half = Half::new(draw, indices, projection);
            let Some(normal) = half.normal.filter(|_| half.corners.len() >= 3) else {
                self.stats.triangles_culled += 1;
                continue;
            };
            let factor = if material.shading == Shading::Unlit {
                [1.0; 3]
            } else {
                sun.factor(normal, share(material.emissive))
            };
            for index in 1..half.corners.len() - 1 {
                for corner in [0, index, index + 1] {
                    let corner = &half.corners[corner];
                    self.quads
                        .extend(clip(projection, corner.at, half.biased(corner.at[2])).map(word));
                    self.quads.extend(corner.uv.map(word));
                    self.quads.extend(factor.map(word));
                    self.quads
                        .extend([draw.tag, u32::from(material.wrap == Wrap::Repeat)]);
                }
            }
        }
        let added = count(self.quads.len() / QUAD_WORDS) - first;
        if added == 0 {
            return Ok(());
        }
        let key = draw.texture.key().version;
        if let Some(Step::Quads { id, count, .. }) = self.steps.last_mut()
            && *id == key
        {
            *count += added;
        } else {
            self.steps.push(Step::Quads {
                texture: assets.texture(&draw.texture)?,
                id: key,
                first,
                count: added,
            });
        }
        Ok(())
    }

    fn sprite(&mut self, sprite: &Sprite, projection: &Projection<'_>, samples: [u16; 2]) {
        let view = projection.view;
        let center = view.to_camera(sprite.center);
        let (camera, lens) = (view.camera(), view.lens());
        let visible = center.iter().all(|value| value.is_finite())
            && center[2] >= camera.near
            && center[2] <= camera.far
            && sprite.coverage > 0.0;
        let inverse = 1.0 / center[2];
        let [x, y] = projection.pixel(center);
        let size = positive(sprite.size, 0.0);
        let least = positive(sprite.min_pixels, 0.0) * 0.5;
        let radii = [lens.fx, lens.fy].map(|focal| (size * 0.5 * focal * inverse).max(least));
        let pixels = view.pixels();
        let spans = visible
            .then(|| {
                Some([
                    Span::new(x, radii[0], pixels.width, samples[0])?,
                    Span::new(y, radii[1], pixels.height, samples[1])?,
                ])
            })
            .flatten();
        let Some([across, down]) = spans else {
            self.stats.instances_culled += 1;
            return;
        };
        self.stats.instances_drawn += 1;
        let depth = projection.stored(inverse);
        // One pixel is a square whatever the shape, so that a small disc stays a dot.
        let round = sprite.round && across.many && down.many;
        let color = sprite.color;
        let color = packed([color.r, color.g, color.b, 255]);
        self.shape(
            &Shape {
                spans: [across, down],
                a: [
                    x - across.pixel,
                    y - down.pixel,
                    1.0 / radii[0].max(0.5),
                    1.0 / radii[1].max(0.5),
                ],
                b: [0.0; 4],
                ends: [0.0; 4],
                depth: [depth; 2],
                head: [0.0; 2],
                coverage: sprite.coverage,
                colors: [color; 2],
                tag: sprite.tag,
                kind: u32::from(round),
            },
            projection,
        );
    }

    fn streak(&mut self, streak: &Streak, projection: &Projection<'_>, samples: [u16; 2]) {
        let Some(shape) = streak_shape(streak, projection, samples) else {
            self.stats.instances_culled += 1;
            return;
        };
        self.stats.instances_drawn += 1;
        self.shape(&shape, projection);
    }

    fn shape(&mut self, shape: &Shape, projection: &Projection<'_>) {
        let first = count(self.shapes.len() / SHAPE_WORDS);
        let [across, down] = shape.spans;
        self.shapes
            .extend([across.from, down.from, across.to, down.to].map(|side| word(f64::from(side))));
        for part in [shape.a, shape.b, shape.ends] {
            self.shapes.extend(part.map(word));
        }
        // The shader writes these itself, past the viewport that scales the meshes'. Never 0:
        // that is where nothing was drawn.
        let depth = shape
            .depth
            .map(|depth| (depth / projection.headroom).clamp(1e-30, 1.0));
        self.shapes.extend(depth.map(word));
        self.shapes.extend(shape.head.map(word));
        self.shapes.extend([
            word(shape.coverage),
            shape.colors[0],
            shape.colors[1],
            shape.tag,
            shape.kind,
        ]);
        if let Some(Step::Shapes { count, .. }) = self.steps.last_mut() {
            *count += 1;
        } else {
            self.steps.push(Step::Shapes { first, count: 1 });
        }
    }
}

/// `value`, at least 0, or `otherwise` if it is not finite.
const fn positive(value: f64, otherwise: f64) -> f64 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        otherwise
    }
}

/// The corners of a quad's two triangles.
const HALVES: [[usize; 3]; 2] = [[0, 1, 2], [0, 2, 3]];

#[derive(Debug, Clone, Copy)]
struct QuadCorner {
    at: Camera,
    uv: [f64; 2],
}

/// One triangle of a quad, cut to the near and far planes.
struct Half {
    corners: Vec<QuadCorner>,
    /// The unit normal it is lit with, toward the eye; none if it is culled.
    normal: Option<Vec3>,
    /// What `1 / z` is multiplied by, and what is added, so that it counts as nearer.
    scale: f64,
    offset: f64,
}

impl Half {
    fn new(draw: &QuadDraw, indices: [usize; 3], projection: &Projection<'_>) -> Self {
        let world = indices.map(|index| draw.quad.corners[index]);
        let cross = (world[2] - world[0]).cross(world[1] - world[0]);
        let back = cross.dot(world[0] - projection.view.camera().eye) >= 0.0;
        let normal = cross
            .normalized()
            .filter(|_| !back || draw.material.two_sided)
            .map(|normal| if back { -normal } else { normal });
        let camera = world.map(|corner| projection.view.to_camera(corner));
        let bias = positive(draw.material.depth_bias, 0.0);
        let mut corners: Vec<QuadCorner> = camera
            .into_iter()
            .zip(indices)
            .map(|(at, index)| QuadCorner {
                at,
                uv: draw.quad.uv[index],
            })
            .collect();
        let camera_planes = projection.view.camera();
        cut(&mut corners, |z| z - camera_planes.near);
        cut(&mut corners, |z| camera_planes.far - z);
        Self {
            corners,
            normal,
            scale: 1.0 + bias,
            offset: if bias > 0.0 {
                // Two coplanar triangles snapped to the subpixel grid differently disagree by up
                // to the change of `1 / z` over a fraction of a pixel.
                slope(projection.turn(cross), camera[0], projection) / 64.0
            } else {
                0.0
            },
        }
    }

    /// The `1 / z` a point at depth `z` is tested with.
    fn biased(&self, z: f64) -> f64 {
        (1.0 / z).mul_add(self.scale, self.offset)
    }
}

/// How fast `1 / z` changes across the view on the plane through `point` with `normal`: the sum
/// of its gradient's absolute components, per pixel.
fn slope(normal: Camera, point: Camera, projection: &Projection<'_>) -> f64 {
    let lens = projection.view.lens();
    let from_eye = normal
        .iter()
        .zip(point)
        .map(|(normal, point)| normal * point)
        .sum::<f64>();
    let slope = (normal[0] / (lens.fx * from_eye)).abs() + (normal[1] / (lens.fy * from_eye)).abs();
    if slope.is_finite() { slope } else { 0.0 }
}

/// Keep the part of the convex polygon `corners` where `inside` of its depth is not negative.
fn cut(corners: &mut Vec<QuadCorner>, inside: impl Fn(f64) -> f64) {
    if corners.iter().all(|corner| inside(corner.at[2]) >= 0.0) {
        return;
    }
    let mut kept = Vec::with_capacity(corners.len() + 1);
    for (index, corner) in corners.iter().enumerate() {
        let next = &corners[(index + 1) % corners.len()];
        let (here, there) = (inside(corner.at[2]), inside(next.at[2]));
        if here >= 0.0 {
            kept.push(*corner);
        }
        if (here >= 0.0) != (there >= 0.0) {
            let t = (here / (here - there)).clamp(0.0, 1.0);
            let between = |from: f64, to: f64| (to - from).mul_add(t, from);
            kept.push(QuadCorner {
                at: std::array::from_fn(|axis| between(corner.at[axis], next.at[axis])),
                uv: std::array::from_fn(|axis| between(corner.uv[axis], next.uv[axis])),
            });
        }
    }
    *corners = kept;
}

/// The clip position of a quad's corner at `camera`, stored with the depth of `inverse`.
fn clip(projection: &Projection<'_>, camera: Camera, inverse: f64) -> [f64; 4] {
    let scale = projection.scale();
    let [right, up, depth] = camera;
    let stored = projection.stored(inverse) / projection.headroom;
    [
        right.mul_add(scale[0], depth * scale[1]),
        up.mul_add(scale[2], depth * scale[3]),
        stored * depth,
        depth,
    ]
}

/// What stored depths are divided by so that the nearest biased quad's is not above 1.
fn headroom(scene: &SceneList, projection: &Projection<'_>) -> f64 {
    let mut most = 1.0_f64;
    for draw in scene.all_draws() {
        let Draw::Quad(draw) = draw else { continue };
        // NaN and the infinite count as no bias.
        let biased = draw.material.depth_bias > 0.0 && draw.material.depth_bias.is_finite();
        if !biased || !draw.quad.corners.iter().all(|corner| corner.is_finite()) {
            continue;
        }
        for indices in HALVES {
            let half = Half::new(draw, indices, projection);
            for corner in &half.corners {
                most = most.max(projection.stored(half.biased(corner.at[2])));
            }
        }
    }
    if most.is_finite() { most } else { 1.0 }
}

/// The samples a shape may cover along one axis.
#[derive(Debug, Clone, Copy)]
struct Span {
    /// The first, and one past the last.
    from: u32,
    to: u32,
    /// Where the first begins, in pixels.
    pixel: f64,
    /// Whether it is more than the one pixel its centre is in.
    many: bool,
}

impl Span {
    /// The samples whose centres lie within `radius` of `center` (in pixels), or all of the
    /// pixel holding `center` if no pixel's centre does; `None` outside a view `size` across.
    fn new(center: f64, radius: f64, size: u16, samples: u16) -> Option<Self> {
        let range = |center: f64, radius: f64| {
            (
                (center - radius - 0.5).ceil(),
                (center + radius - 0.5).floor(),
            )
        };
        let scale = f64::from(samples);
        let (first, last) = range(center, radius);
        let empty = first > last;
        let (first, last) = if empty {
            let pixel = center.floor() * scale;
            (pixel, pixel + scale - 1.0)
        } else if samples == 1 {
            (first, last)
        } else {
            range(center * scale, radius * scale)
        };
        let limit = f64::from(size).mul_add(scale, -1.0);
        if !(first.is_finite() && last.is_finite()) || last < 0.0 || first > limit {
            return None;
        }
        // Within the view's samples, of which there are at most 2^32.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let (from, to) = (first.max(0.0) as u32, last.min(limit) as u32 + 1);
        Some(Self {
            from,
            to,
            pixel: f64::from(from) / scale,
            many: to - from > u32::from(samples),
        })
    }
}

/// A sprite or a streak as `point.wgsl` takes it.
struct Shape {
    spans: [Span; 2],
    a: [f64; 4],
    b: [f64; 4],
    ends: [f64; 4],
    depth: [f64; 2],
    head: [f64; 2],
    coverage: f64,
    colors: [u32; 2],
    tag: u32,
    kind: u32,
}

const STREAK: u32 = 2;

/// `streak` on the view; `None` when nothing of it shows.
fn streak_shape(streak: &Streak, projection: &Projection<'_>, samples: [u16; 2]) -> Option<Shape> {
    let view = projection.view;
    let camera = view.camera();
    let mut ends = [streak.from, streak.to].map(|end| view.to_camera(end));
    if streak.coverage.is_nan()
        || streak.coverage <= 0.0
        || !ends.iter().flatten().all(|value| value.is_finite())
    {
        return None;
    }
    // Cut to the near and far planes, moving the end outside along the segment.
    for (limit, sign) in [(camera.near, 1.0), (camera.far, -1.0)] {
        let outside = ends.map(|end| (end[2] - limit) * sign < 0.0);
        let (out, kept) = match outside {
            [true, true] => return None,
            [false, false] => continue,
            [true, false] => (0, 1),
            [false, true] => (1, 0),
        };
        let (from, to) = (ends[kept], ends[out]);
        let t = (limit - from[2]) / (to[2] - from[2]);
        ends[out] = std::array::from_fn(|axis| (to[axis] - from[axis]).mul_add(t, from[axis]));
    }
    let [tail, head] = ends.map(|end| projection.pixel(end));
    // Far outside the view a pixel position stops being exact; nothing there shows.
    let bound = f64::from(1_u32 << 24);
    if !tail.iter().chain(&head).all(|value| value.abs() < bound) {
        return None;
    }
    let width = positive(streak.width, 0.0);
    let least = positive(streak.min_pixels, 1.0);
    let halves = ends.map(|end| (width * view.lens().fx / end[2]).max(least) * 0.5);
    let reach = halves[0].max(halves[1]);
    let pixels = view.pixels();
    let span = |axis: usize, size: u16| {
        let (low, high) = (tail[axis].min(head[axis]), tail[axis].max(head[axis]));
        Span::new(
            f64::midpoint(low, high),
            (high - low).mul_add(0.5, reach),
            size,
            samples[axis],
        )
    };
    let spans = [span(0, pixels.width)?, span(1, pixels.height)?];
    let corner = spans.map(|span| span.pixel);
    let (dx, dy) = (head[0] - tail[0], head[1] - tail[1]);
    let squared = dx.mul_add(dx, dy * dy);
    let (tx, ty) = (corner[0] - tail[0], corner[1] - tail[1]);
    let (a, normal) = if squared > 0.0 {
        let length = squared.sqrt();
        let normal = [-dy / length, dx / length];
        (
            [
                tx.mul_add(dx, ty * dy) / squared,
                dx / squared,
                dy / squared,
                tx.mul_add(normal[0], ty * normal[1]),
            ],
            normal,
        )
    } else {
        ([1.0, 0.0, 0.0, 0.0], [0.0; 2])
    };
    Some(Shape {
        spans,
        a,
        b: [normal[0], normal[1], halves[0], halves[1]],
        ends: [
            tail[0] - corner[0],
            tail[1] - corner[1],
            head[0] - corner[0],
            head[1] - corner[1],
        ],
        depth: ends.map(|end| projection.stored(1.0 / end[2])),
        head: head.map(f64::floor),
        coverage: streak.coverage,
        colors: [streak.tail, streak.color].map(|color| packed([color.r, color.g, color.b, 255])),
        tag: streak.tag,
        kind: STREAK,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_are_the_cpus_at_one_sample_per_pixel() {
        let one = |center, radius| Span::new(center, radius, 10, 1).map(|s| (s.from, s.to));
        assert_eq!(one(5.0, 1.0), Some((4, 6)));
        assert_eq!(one(5.2, 0.1), Some((5, 6)), "the pixel under the centre");
        assert_eq!(one(-3.0, 1.0), None);
        assert_eq!(one(9.9, 40.0), Some((0, 10)));
    }

    #[test]
    fn a_dot_covers_its_whole_pixel_at_any_number_of_samples() {
        let span = Span::new(5.2, 0.1, 10, 4).expect("inside");
        assert_eq!((span.from, span.to), (20, 24));
        assert!(!span.many);
        let span = Span::new(5.0, 1.0, 10, 4).expect("inside");
        assert_eq!((span.from, span.to), (16, 24));
        assert!(span.many);
    }

    #[test]
    fn cutting_keeps_the_part_inside() {
        let corner = |x: f64, z: f64| QuadCorner {
            at: [x, 0.0, z],
            uv: [x, z],
        };
        let mut corners = vec![corner(0.0, 0.0), corner(1.0, 0.0), corner(0.5, 2.0)];
        cut(&mut corners, |z| z - 1.0);
        assert_eq!(corners.len(), 3);
        assert!(corners.iter().all(|corner| corner.at[2] >= 1.0));
        cut(&mut corners, |z| 0.5 - z);
        assert!(corners.is_empty());
    }
}
