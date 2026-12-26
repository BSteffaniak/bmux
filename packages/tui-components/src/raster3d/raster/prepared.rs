//! View-independent geometry for one immutable mesh placement.

use std::mem::size_of_val;
use std::sync::Arc;

use super::{
    Affine, Containment, Environment, Faces, FrameBuffer, Geometry, Instance, Light, Mesh,
    Rasterizer, Rgb, Setup, Shading, Transformed, Vec3, View, face_cross, prepare_triangle,
    transform_normal,
};

/// World-space geometry for [`Rasterizer::draw_prepared`].
///
/// Keep one per static placement, dropping it when the placement leaves the scene.
/// The strong reference freezes the source (including material and topology): edits
/// through [`Arc::make_mut`] create a distinct source. No per-view state is retained.
#[derive(Debug)]
pub struct PreparedMesh {
    mesh: Arc<Mesh>,
    transform: Affine,
    placed: Placed,
}

/// Where a mesh's vertices and faces lie in the world.
#[derive(Debug)]
pub(in crate::raster3d) struct Placed {
    sphere: Option<(Vec3, f64)>,
    positions: Box<[Vec3]>,
    normals: Box<[Option<Vec3>]>,
    // Unit normals cannot be zero; reserve zero for degenerate faces.
    faces: Box<[Vec3]>,
}

impl Placed {
    /// The sphere around `mesh` through `transform`.
    pub(in crate::raster3d) fn sphere(mesh: &Mesh, transform: &Affine) -> Option<(Vec3, f64)> {
        let (center, radius) = mesh.bounding_sphere()?;
        Some((transform.apply(center), radius * transform.stretch()))
    }

    pub(in crate::raster3d) fn new(mesh: &Mesh, transform: &Affine) -> Self {
        let sphere = Self::sphere(mesh, transform);
        let positions: Box<[_]> = mesh
            .vertices()
            .iter()
            .map(|v| transform.apply(v.position))
            .collect();
        let normals = if mesh.material().shading == Shading::Gouraud {
            let matrix = transform.normal_matrix();
            mesh.vertices()
                .iter()
                .map(|v| v.normal.and_then(|n| transform_normal(&matrix, n)))
                .collect()
        } else {
            Box::default()
        };
        let mirrored = transform.determinant() < 0.0;
        let faces = mesh
            .triangles()
            .iter()
            .map(|triangle| {
                face_cross(triangle.indices.map(|i| positions[i as usize]), mirrored)
                    .normalized()
                    .unwrap_or(Vec3::ZERO)
            })
            .collect();
        Self {
            sphere,
            positions,
            normals,
            faces,
        }
    }

    /// The heap payload `mesh` will have.
    pub(in crate::raster3d) fn bytes_for(mesh: &Mesh) -> usize {
        let (vertices, triangles) = (mesh.vertices().len(), mesh.triangles().len());
        let normals = if mesh.material().shading == Shading::Gouraud {
            vertices * size_of::<Option<Vec3>>()
        } else {
            0
        };
        (vertices + triangles) * size_of::<Vec3>() + normals
    }

    /// Its heap payload.
    fn bytes(&self) -> usize {
        size_of_val(&*self.positions) + size_of_val(&*self.normals) + size_of_val(&*self.faces)
    }
}

impl PreparedMesh {
    /// Transform the vertices, smooth normals (when needed) and face normals once.
    #[must_use]
    pub fn new(mesh: Arc<Mesh>, transform: Affine) -> Self {
        let placed = Placed::new(&mesh, &transform);
        Self {
            mesh,
            transform,
            placed,
        }
    }

    /// Constant-time reuse check: identical source allocation and bitwise transform.
    /// Changes to tint, light, fog, camera or pixel density never invalidate geometry.
    #[must_use]
    pub fn matches(&self, mesh: &Arc<Mesh>, transform: &Affine) -> bool {
        let bits = |a: &Affine| {
            let t = a.translation;
            (
                a.matrix.map(|row| row.map(f64::to_bits)),
                [t.x, t.y, t.z].map(f64::to_bits),
            )
        };
        Arc::ptr_eq(&self.mesh, mesh) && bits(&self.transform) == bits(transform)
    }

    /// Draw the requested instance, using this preparation only on an exact match.
    ///
    /// Returns `true` for reuse and `false` after an ordinary [`Rasterizer::draw`].
    /// Either way the draw is complete. A miss never replaces the snapshot; callers
    /// decide whether a changed placement is worth preparing for subsequent frames.
    pub fn draw_or_fallback(
        &self,
        raster: &mut Rasterizer,
        frame: &mut FrameBuffer,
        view: &View,
        environment: &Environment,
        mesh: &Arc<Mesh>,
        instance: &Instance,
    ) -> bool {
        let hit = self.matches(mesh, &instance.transform);
        if hit {
            let look = (instance.tint, instance.tag);
            raster.draw_placed(frame, view, environment, self, look);
        } else {
            raster.draw(frame, view, environment, mesh, instance);
        }
        hit
    }

    /// Additional heap payload, excluding the shared source and allocator overhead.
    #[must_use]
    pub fn geometry_bytes(&self) -> usize {
        self.placed.bytes()
    }
}

impl Rasterizer {
    /// Like [`Self::draw`] with the prepared placement and a per-draw tint.
    /// Only camera transforms, visibility, lighting and rasterization depend on the frame.
    pub fn draw_prepared(
        &mut self,
        frame: &mut FrameBuffer,
        view: &View,
        environment: &Environment,
        prepared: &PreparedMesh,
        tint: Option<Rgb>,
    ) {
        self.draw_placed(frame, view, environment, prepared, (tint, 0));
    }

    /// [`Self::draw_prepared`] with the tint and the tag of an instance.
    fn draw_placed(
        &mut self,
        frame: &mut FrameBuffer,
        view: &View,
        environment: &Environment,
        prepared: &PreparedMesh,
        look: (Option<Rgb>, u32),
    ) {
        Self::fit(frame, view, environment);
        self.geometry.clear();
        self.geometry.reserve(prepared.placed.faces.len());
        prepared_prims(&mut self.geometry, view, environment, prepared, look);
        self.fill(frame, None);
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Prepare the triangles of `prepared` with the tint and tag of `look`.
    fn prepared_prims(
        geometry: &mut Geometry,
        view: &View,
        environment: &Environment,
        prepared: &PreparedMesh,
        look: (Option<Rgb>, u32),
    ) {
        let light = Light::new(environment);
        let look = (look.0, look.1, 1.0);
        prepare_placed(geometry, view, &light, &prepared.mesh, &prepared.placed, look);
    }
}

/// Prepare the triangles of `mesh`, which lies as `placed` says, with the tint, the tag and the
/// coverage of `look`: the same as `prepare_mesh`.
#[inline(always)]
pub(super) fn prepare_placed(
    geometry: &mut Geometry,
    view: &View,
    light: &Light,
    mesh: &Mesh,
    placed: &Placed,
    (tint, tag, coverage): (Option<Rgb>, u32, f64),
) {
    let Some((center, radius)) = placed.sphere else {
        return;
    };
    let containment = view.sphere_test(center, radius);
    if containment == Containment::Outside {
        geometry.stats.instances_culled += 1;
        return;
    }
    geometry.stats.instances_drawn += 1;
    let material = mesh.material();
    let setup = Setup::new(view, light, material, tint, tag, coverage);
    if setup.coverage <= 0.0 {
        return;
    }
    geometry.transformed.clear();
    // Loops, here and below: a closure handed to an iterator is not compiled for this function's
    // vector instructions unless it happens to be inlined.
    geometry.transformed.reserve(placed.positions.len());
    for (i, &world) in placed.positions.iter().enumerate() {
        geometry.transformed.push(Transformed {
            world,
            camera: view.to_camera(world),
            normal: placed.normals.get(i).copied().flatten(),
        });
    }
    // Shared vertices pay for the six exact plane tests once per view rather
    // than once per incident triangle. No outcodes survive a change of view.
    let mut outcodes = std::mem::take(&mut geometry.outcodes);
    outcodes.clear();
    if containment == Containment::Crossing {
        outcodes.reserve(geometry.transformed.len());
        for vertex in &geometry.transformed {
            let mut mask = 0_u8;
            for plane in view.planes() {
                mask = (mask << 1) | u8::from(plane.distance(vertex.camera) < 0.0);
            }
            outcodes.push(mask);
        }
    }
    for (triangle, &normal) in mesh.triangles().iter().zip(&placed.faces) {
        geometry.stats.triangles_submitted += 1;
        let faces = StandingFace {
            normal,
            cull_back_faces: material.cull_back_faces,
            outcodes: &outcodes,
        };
        if !prepare_triangle(geometry, view, &setup, mesh, triangle, &faces) {
            geometry.stats.triangles_culled += 1;
        }
    }
    geometry.outcodes = outcodes;
}

/// A face whose normal is known.
struct StandingFace<'f> {
    /// A unit that accounts for mirrored winding already, or zero.
    normal: Vec3,
    cull_back_faces: bool,
    /// The planes each vertex is outside of; empty when all lie inside.
    outcodes: &'f [u8],
}

impl Faces for StandingFace<'_> {
    #[inline(always)]
    fn face(&self, _: &[Transformed; 3], seen: Vec3) -> Option<(Vec3, bool)> {
        let normal = self.normal;
        let back = normal.dot(seen) >= 0.0;
        if normal == Vec3::ZERO || (back && self.cull_back_faces) {
            return None;
        }
        Some((if back { -normal } else { normal }, back))
    }

    #[inline(always)]
    fn crosses(&self, [a, b, c]: [usize; 3], _: [[f64; 3]; 3]) -> Option<bool> {
        if self.outcodes.is_empty() {
            return Some(false);
        }
        let [a, b, c] = [self.outcodes[a], self.outcodes[b], self.outcodes[c]];
        (a & b & c == 0).then_some(a | b | c != 0)
    }
}
