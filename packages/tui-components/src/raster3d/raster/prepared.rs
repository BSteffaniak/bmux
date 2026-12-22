//! View-independent geometry for one immutable mesh placement.

use std::mem::size_of_val;
use std::sync::Arc;

use super::{
    Affine, Containment, Environment, FrameBuffer, Geometry, Instance, Light, Mesh, Rasterizer,
    Rgb, Setup, Shading, Transformed, Vec3, View, face_cross, map, prepare_triangle,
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
    sphere: Option<(Vec3, f64)>,
    positions: Box<[Vec3]>,
    normals: Box<[Option<Vec3>]>,
    // Unit normals cannot be zero; reserve zero for degenerate faces.
    faces: Box<[Vec3]>,
}

impl PreparedMesh {
    /// Transform the vertices, smooth normals (when needed) and face normals once.
    #[must_use]
    pub fn new(mesh: Arc<Mesh>, transform: Affine) -> Self {
        let sphere = mesh
            .bounding_sphere()
            .map(|(center, radius)| (transform.apply(center), radius * transform.stretch()));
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
            mesh,
            transform,
            sphere,
            positions,
            normals,
            faces,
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
            raster.draw_prepared(frame, view, environment, self, instance.tint);
        } else {
            raster.draw(frame, view, environment, mesh, instance);
        }
        hit
    }

    /// Additional heap payload, excluding the shared source and allocator overhead.
    #[must_use]
    pub fn geometry_bytes(&self) -> usize {
        size_of_val(&*self.positions) + size_of_val(&*self.normals) + size_of_val(&*self.faces)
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
        Self::fit(frame, view, environment);
        self.geometry.clear();
        self.geometry.reserve(prepared.faces.len());
        prepared_prims(&mut self.geometry, view, environment, prepared, tint);
        self.fill(frame, None);
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Prepare the triangles of `prepared` in `tint`.
    fn prepared_prims(
        geometry: &mut Geometry,
        view: &View,
        environment: &Environment,
        prepared: &PreparedMesh,
        tint: Option<Rgb>,
    ) {
        let Some((center, radius)) = prepared.sphere else {
            return;
        };
        let containment = view.sphere_test(center, radius);
        if containment == Containment::Outside {
            geometry.stats.instances_culled += 1;
            return;
        }
        geometry.stats.instances_drawn += 1;
        geometry.transformed.clear();
        geometry
            .transformed
            .extend(prepared.positions.iter().enumerate().map(|(i, &world)| Transformed {
                world,
                camera: view.to_camera(world),
                normal: prepared.normals.get(i).copied().flatten(),
            }));
        // Shared vertices pay for the six exact plane tests once per view rather
        // than once per incident triangle. No outcodes survive a change of view.
        let mut outcodes = std::mem::take(&mut geometry.outcodes);
        outcodes.clear();
        if containment == Containment::Crossing {
            outcodes.extend(geometry.transformed.iter().map(|v| {
                view.planes().iter().fold(0_u8, |mask, plane| {
                    (mask << 1) | u8::from(plane.distance(v.camera) < 0.0)
                })
            }));
        }
        let mesh = &prepared.mesh;
        let material = mesh.material();
        let setup = Setup::new(view, &Light::new(environment), material, tint, 1.0);
        for (triangle, &normal) in mesh.triangles().iter().zip(&prepared.faces) {
            geometry.stats.triangles_submitted += 1;
            // The stored normals are units and already account for mirrored winding.
            let face = |_: &[Transformed; 3], seen: Vec3| {
                let back = normal.dot(seen) >= 0.0;
                if normal == Vec3::ZERO || (back && material.cull_back_faces) {
                    return None;
                }
                Some((if back { -normal } else { normal }, back))
            };
            let crosses = |indices: [usize; 3], _: [[f64; 3]; 3]| {
                if containment == Containment::Inside {
                    return Some(false);
                }
                let [a, b, c] = map(indices, |index| outcodes[index]);
                (a & b & c == 0).then_some(a | b | c != 0)
            };
            if !prepare_triangle(geometry, view, &setup, mesh, triangle, face, crosses) {
                geometry.stats.triangles_culled += 1;
            }
        }
        geometry.outcodes = outcodes;
    }
}
