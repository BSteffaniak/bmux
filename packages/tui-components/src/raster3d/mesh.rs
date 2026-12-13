//! Meshes: vertices, triangles, a material, and builders for common solids.

use bmux_color::Rgb;

use super::transform::{Affine, transform_normal};
use crate::world::Vec3;

/// A mesh vertex.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Vertex {
    /// Its position in the mesh's space.
    pub position: Vec3,
    /// Its colour, used by triangles without a face colour.
    pub color: Rgb,
    /// Its unit normal for [`Shading::Gouraud`]; without one the face normal is used.
    pub normal: Option<Vec3>,
}

/// A triangle: three vertex indices, counter-clockwise seen from its front, and an optional
/// face colour that overrides the vertices' colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Triangle {
    /// Indices into the mesh's vertices.
    pub indices: [u32; 3],
    /// The colour of the whole face, in place of the vertices' colours.
    pub color: Option<Rgb>,
}

/// How a mesh is lit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Shading {
    /// One light value per triangle, from its face normal.
    #[default]
    Flat,
    /// One light value per vertex, from its normal, interpolated across the triangle.
    Gouraud,
    /// No lighting: colours as given.
    Unlit,
}

/// How a mesh's surface responds to light, and whether its back faces are drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Material {
    /// The shading model.
    pub shading: Shading,
    /// How much the surface glows: 0 is lit only by the light, 1 ignores it (full colour).
    pub emissive: f64,
    /// Whether triangles seen from behind are skipped (true) or drawn lit from their other side.
    pub cull_back_faces: bool,
}

impl Material {
    /// Flat shading, no glow, back faces culled.
    pub const DEFAULT: Self = Self {
        shading: Shading::Flat,
        emissive: 0.0,
        cull_back_faces: true,
    };

    /// Return this material with `shading`.
    #[must_use]
    pub const fn shading(mut self, shading: Shading) -> Self {
        self.shading = shading;
        self
    }

    /// Return this material glowing by `emissive` (clamped to `[0, 1]` when drawn).
    #[must_use]
    pub const fn emissive(mut self, emissive: f64) -> Self {
        self.emissive = emissive;
        self
    }

    /// Return this material drawing back faces (`false`) or culling them (`true`).
    #[must_use]
    pub const fn cull_back_faces(mut self, cull: bool) -> Self {
        self.cull_back_faces = cull;
        self
    }
}

impl Default for Material {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The six face colours of a cuboid, in the order `+x`, `−x`, `+y` (top), `−y` (bottom), `+z`,
/// `−z`.
pub type CuboidColors = [Rgb; 6];

/// A triangle mesh with a material and a bounding sphere.
///
/// Front faces are counter-clockwise seen from outside (right-handed, `y` up). A triangle whose
/// indices are out of range is not added. Non-finite positions are kept but every triangle
/// using one is skipped when drawn, and they do not grow the bounds.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Mesh {
    vertices: Vec<Vertex>,
    triangles: Vec<Triangle>,
    material: Material,
    bounds: Option<(Vec3, Vec3)>,
}

impl Mesh {
    /// An empty mesh with the default material.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            vertices: Vec::new(),
            triangles: Vec::new(),
            material: Material::DEFAULT,
            bounds: None,
        }
    }

    /// Return this mesh with `material`.
    #[must_use]
    pub const fn with_material(mut self, material: Material) -> Self {
        self.material = material;
        self
    }

    /// Replace the material.
    pub const fn set_material(&mut self, material: Material) {
        self.material = material;
    }

    /// The vertices.
    #[must_use]
    pub fn vertices(&self) -> &[Vertex] {
        &self.vertices
    }

    /// The triangles.
    #[must_use]
    pub fn triangles(&self) -> &[Triangle] {
        &self.triangles
    }

    /// The material.
    #[must_use]
    pub const fn material(&self) -> Material {
        self.material
    }

    /// The axis-aligned box around every finite vertex, or `None` for a mesh without one.
    #[must_use]
    pub const fn bounds(&self) -> Option<(Vec3, Vec3)> {
        self.bounds
    }

    /// The sphere around [`Self::bounds`] (its centre and half its diagonal), or `None`.
    #[must_use]
    pub fn bounding_sphere(&self) -> Option<(Vec3, f64)> {
        let (min, max) = self.bounds?;
        let center = min.lerp(max, 0.5);
        Some((center, (max - center).length()))
    }

    /// Add a vertex and return its index.
    pub fn push_vertex(&mut self, position: Vec3, color: Rgb) -> u32 {
        self.push(Vertex {
            position,
            color,
            normal: None,
        })
    }

    /// Add a vertex with a normal (normalized; a zero or non-finite one is dropped) and return
    /// its index.
    pub fn push_vertex_with_normal(&mut self, position: Vec3, color: Rgb, normal: Vec3) -> u32 {
        self.push(Vertex {
            position,
            color,
            normal: normal.normalized(),
        })
    }

    fn push(&mut self, vertex: Vertex) -> u32 {
        let position = vertex.position;
        if position.is_finite() {
            self.bounds = Some(self.bounds.map_or((position, position), |(min, max)| {
                (
                    Vec3::new(
                        min.x.min(position.x),
                        min.y.min(position.y),
                        min.z.min(position.z),
                    ),
                    Vec3::new(
                        max.x.max(position.x),
                        max.y.max(position.y),
                        max.z.max(position.z),
                    ),
                )
            }));
        }
        let index = u32::try_from(self.vertices.len()).unwrap_or(u32::MAX);
        self.vertices.push(vertex);
        index
    }

    /// Add a triangle of existing vertices (counter-clockwise seen from its front), with an
    /// optional face colour. Returns whether it was added (every index in range).
    pub fn push_triangle(&mut self, indices: [u32; 3], color: Option<Rgb>) -> bool {
        let count = self.vertices.len();
        let valid = indices
            .iter()
            .all(|&index| usize::try_from(index).is_ok_and(|index| index < count));
        if valid {
            self.triangles.push(Triangle { indices, color });
        }
        valid
    }

    /// Add a flat quad of four corners, counter-clockwise seen from its front, as two triangles.
    pub fn push_quad(&mut self, corners: [Vec3; 4], color: Rgb) {
        let [a, b, c, d] = corners.map(|corner| self.push_vertex(corner, color));
        self.push_triangle([a, b, c], None);
        self.push_triangle([a, c, d], None);
    }

    /// Add an axis-aligned box between `min` and `max` with one colour per face (see
    /// [`CuboidColors`]).
    pub fn push_cuboid(&mut self, min: Vec3, max: Vec3, colors: CuboidColors) {
        let corner = |x: bool, y: bool, z: bool| {
            Vec3::new(
                if x { max.x } else { min.x },
                if y { max.y } else { min.y },
                if z { max.z } else { min.z },
            )
        };
        let (t, f) = (true, false);
        let faces = [
            // +x
            [
                corner(t, f, t),
                corner(t, f, f),
                corner(t, t, f),
                corner(t, t, t),
            ],
            // −x
            [
                corner(f, f, f),
                corner(f, f, t),
                corner(f, t, t),
                corner(f, t, f),
            ],
            // +y
            [
                corner(f, t, t),
                corner(t, t, t),
                corner(t, t, f),
                corner(f, t, f),
            ],
            // −y
            [
                corner(f, f, f),
                corner(t, f, f),
                corner(t, f, t),
                corner(f, f, t),
            ],
            // +z
            [
                corner(f, f, t),
                corner(t, f, t),
                corner(t, t, t),
                corner(f, t, t),
            ],
            // −z
            [
                corner(t, f, f),
                corner(f, f, f),
                corner(f, t, f),
                corner(t, t, f),
            ],
        ];
        for (face, color) in faces.into_iter().zip(colors) {
            self.push_quad(face, color);
        }
    }

    /// An axis-aligned box of one colour.
    #[must_use]
    pub fn cuboid(min: Vec3, max: Vec3, color: Rgb) -> Self {
        let mut mesh = Self::new();
        mesh.push_cuboid(min, max, [color; 6]);
        mesh
    }

    /// A flat quad (two triangles).
    #[must_use]
    pub fn quad(corners: [Vec3; 4], color: Rgb) -> Self {
        let mut mesh = Self::new();
        mesh.push_quad(corners, color);
        mesh
    }

    /// Add a prism: the simple polygon `footprint` (points `[x, z]` in either orientation) raised
    /// from `bottom` to `top`, its walls in `side` and its roof in `roof`. The bottom is left
    /// open (it stands on the ground). A footprint of fewer than three points, or a non-finite
    /// one, adds nothing.
    pub fn push_extruded(
        &mut self,
        footprint: &[[f64; 2]],
        bottom: f64,
        top: f64,
        side: Rgb,
        roof: Rgb,
    ) {
        if footprint.len() < 3
            || footprint
                .iter()
                .any(|point| !(point[0].is_finite() && point[1].is_finite()))
        {
            return;
        }
        let mut points = footprint.to_vec();
        if signed_area(&points) < 0.0 {
            points.reverse();
        }
        let count = points.len();
        for index in 0..count {
            let [x0, z0] = points[index];
            let [x1, z1] = points[(index + 1) % count];
            self.push_quad(
                [
                    Vec3::new(x0, bottom, z0),
                    Vec3::new(x1, bottom, z1),
                    Vec3::new(x1, top, z1),
                    Vec3::new(x0, top, z0),
                ],
                side,
            );
        }
        let first = u32::try_from(self.vertices.len()).unwrap_or(u32::MAX);
        for &[x, z] in &points {
            self.push_vertex(Vec3::new(x, top, z), roof);
        }
        for [a, b, c] in ear_clip(&points) {
            let index = |i: usize| first.saturating_add(u32::try_from(i).unwrap_or(u32::MAX));
            self.push_triangle([index(a), index(b), index(c)], None);
        }
    }

    /// A prism (see [`Self::push_extruded`]).
    #[must_use]
    pub fn extruded(footprint: &[[f64; 2]], bottom: f64, top: f64, side: Rgb, roof: Rgb) -> Self {
        let mut mesh = Self::new();
        mesh.push_extruded(footprint, bottom, top, side, roof);
        mesh
    }

    /// Add a closed cylinder around the `y` axis through `base` (the centre of its bottom), with
    /// `segments` sides (at least 3), smooth side normals (for [`Shading::Gouraud`]) and flat
    /// caps.
    pub fn push_cylinder(
        &mut self,
        base: Vec3,
        radius: f64,
        height: f64,
        segments: u16,
        color: Rgb,
    ) {
        let segments = segments.max(3);
        let ring: Vec<(f64, f64)> = (0..segments)
            .map(|index| {
                let angle = std::f64::consts::TAU * f64::from(index) / f64::from(segments);
                (libm::sin(angle), libm::cos(angle))
            })
            .collect();
        let top = base.y + height;
        let point = |(s, c): (f64, f64), y: f64| {
            Vec3::new(radius.mul_add(s, base.x), y, radius.mul_add(c, base.z))
        };
        for index in 0..ring.len() {
            let (a, b) = (ring[index], ring[(index + 1) % ring.len()]);
            let normal = |(s, c): (f64, f64)| Vec3::new(s, 0.0, c);
            let a0 = self.push_vertex_with_normal(point(a, base.y), color, normal(a));
            let b0 = self.push_vertex_with_normal(point(b, base.y), color, normal(b));
            let b1 = self.push_vertex_with_normal(point(b, top), color, normal(b));
            let a1 = self.push_vertex_with_normal(point(a, top), color, normal(a));
            self.push_triangle([a0, b0, b1], None);
            self.push_triangle([a0, b1, a1], None);
        }
        for (y, up) in [(top, true), (base.y, false)] {
            let normal = if up { Vec3::Y } else { -Vec3::Y };
            let center = self.push_vertex_with_normal(Vec3::new(base.x, y, base.z), color, normal);
            let first = u32::try_from(self.vertices.len()).unwrap_or(u32::MAX);
            for &corner in &ring {
                self.push_vertex_with_normal(point(corner, y), color, normal);
            }
            let count = u32::from(segments);
            for index in 0..count {
                let (a, b) = (first + index, first + (index + 1) % count);
                if up {
                    self.push_triangle([center, a, b], None);
                } else {
                    self.push_triangle([center, b, a], None);
                }
            }
        }
    }

    /// A closed cylinder (see [`Self::push_cylinder`]).
    #[must_use]
    pub fn cylinder(base: Vec3, radius: f64, height: f64, segments: u16, color: Rgb) -> Self {
        let mut mesh = Self::new();
        mesh.push_cylinder(base, radius, height, segments, color);
        mesh
    }

    /// Add every vertex and triangle of `other` through `transform` (normals through its normal
    /// matrix; a mirroring transform reverses the triangles so their fronts stay outside). The
    /// material stays this mesh's.
    pub fn append(&mut self, other: &Self, transform: &Affine) {
        let first = u32::try_from(self.vertices.len()).unwrap_or(u32::MAX);
        let normals = transform.normal_matrix();
        for vertex in &other.vertices {
            self.push(Vertex {
                position: transform.apply(vertex.position),
                color: vertex.color,
                normal: vertex
                    .normal
                    .and_then(|normal| transform_normal(&normals, normal)),
            });
        }
        let mirrored = transform.determinant() < 0.0;
        for triangle in &other.triangles {
            let [a, b, c] = triangle.indices.map(|index| first.saturating_add(index));
            let indices = if mirrored { [a, c, b] } else { [a, b, c] };
            self.push_triangle(indices, triangle.color);
        }
    }
}

/// Twice the polygon's area as seen from above (`+y`), positive when its points turn so that
/// `(b − a) × (c − a)` points up at a convex corner.
fn signed_area(points: &[[f64; 2]]) -> f64 {
    let count = points.len();
    (0..count).fold(0.0, |area, index| {
        let [x0, z0] = points[index];
        let [x1, z1] = points[(index + 1) % count];
        z0.mul_add(x1, -(x0 * z1)) + area
    })
}

/// The `y` component of `(b − a) × (c − a)` for points `[x, z]`.
fn turn(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> f64 {
    let (e1x, e1z) = (b[0] - a[0], b[1] - a[1]);
    let (e2x, e2z) = (c[0] - a[0], c[1] - a[1]);
    e1z.mul_add(e2x, -(e1x * e2z))
}

/// Triangulate a simple polygon whose points turn positively (see [`signed_area`]) by ear
/// clipping. A polygon that is not simple gets the ears that can be found, then a fan.
fn ear_clip(points: &[[f64; 2]]) -> Vec<[usize; 3]> {
    let mut remaining: Vec<usize> = (0..points.len()).collect();
    let mut triangles = Vec::with_capacity(points.len().saturating_sub(2));
    while remaining.len() > 3 {
        let count = remaining.len();
        let ear = (0..count).find(|&i| {
            let (a, b, c) = (
                remaining[(i + count - 1) % count],
                remaining[i],
                remaining[(i + 1) % count],
            );
            turn(points[a], points[b], points[c]) > 0.0
                && remaining.iter().all(|&other| {
                    other == a
                        || other == b
                        || other == c
                        || !inside(points[other], points[a], points[b], points[c])
                })
        });
        let Some(i) = ear else {
            break;
        };
        let count = remaining.len();
        triangles.push([
            remaining[(i + count - 1) % count],
            remaining[i],
            remaining[(i + 1) % count],
        ]);
        remaining.remove(i);
    }
    for i in 1..remaining.len().saturating_sub(1) {
        triangles.push([remaining[0], remaining[i], remaining[i + 1]]);
    }
    triangles
}

/// Whether `p` is inside or on the positively turning triangle `a b c`.
fn inside(p: [f64; 2], a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> bool {
    turn(a, b, p) >= 0.0 && turn(b, c, p) >= 0.0 && turn(c, a, p) >= 0.0
}
