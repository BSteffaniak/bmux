use std::sync::Arc;
use std::time::Instant;

use super::*;

// A shared-vertex height field with per-face paint and a mix of slopes.
fn terrain(n: u32) -> Arc<Mesh> {
    let mut mesh = Mesh::new();
    for z in 0..=n {
        for x in 0..=n {
            let (u, v) = (f64::from(x) / f64::from(n), f64::from(z) / f64::from(n));
            let h = libm::sin(17.0 * u) * libm::cos(11.0 * v);
            mesh.push_vertex_with_normal(
                Vec3::new(u.mul_add(48.0, -24.0), h, v.mul_add(48.0, -24.0)),
                RED,
                Vec3::new(h, 1.0, 0.0),
            );
        }
    }
    for z in 0..n {
        for x in 0..n {
            let a = z * (n + 1) + x;
            let b = a + n + 1;
            assert!(mesh.push_triangle([a, b, b + 1], Some(BLUE)));
            assert!(mesh.push_triangle([a, b + 1, a + 1], None));
        }
    }
    Arc::new(mesh)
}

fn moving_view(step: i32, density: u16) -> View {
    let t = f64::from(step) * 0.2;
    let eye = Vec3::new(
        15.0 * libm::sin(t),
        libm::cos(t).mul_add(2.0, 4.0),
        16.0 - t,
    );
    let camera = Camera::new(eye, Vec3::new(0.0, 0.0, -10.0)).clip(0.7, 36.0);
    View::with_density(&camera, Size::new(100, 32), 2.0, [density, 2 * density]).unwrap()
}

#[test]
fn prepared_motion_matches_every_pixel_and_counter() {
    let mut mesh = terrain(16);
    let m = Arc::make_mut(&mut mesh);
    assert!(m.push_triangle([0, 0, 0], None));
    let bad = m.push_vertex(Vec3::new(f64::NAN, 0.0, 0.0), RED);
    assert!(m.push_triangle([0, bad, 1], None));
    let mut raster = Rasterizer::new();
    let mut direct = FrameBuffer::new();
    let mut retained = FrameBuffer::new();
    for shading in [Shading::Flat, Shading::Gouraud, Shading::Unlit] {
        Arc::make_mut(&mut mesh).set_material(
            Material::DEFAULT
                .shading(shading)
                .emissive(0.31)
                .cull_back_faces(false),
        );
        for transform in [
            Affine::IDENTITY,
            Transform::IDENTITY
                .yawed(0.2)
                .scaled(Vec3::new(-1.2, 0.6, 1.0))
                .affine(),
            Affine::translation(Vec3::new(300.0, 0.0, 0.0)),
        ] {
            let prepared = PreparedMesh::new(mesh.clone(), transform);
            for i in 0..12 {
                let view = moving_view(i, if i % 2 == 0 { 1 } else { 2 });
                let mut env = Environment {
                    fog: Fog::Exponential { density: 0.02 },
                    ..Environment::DEFAULT
                };
                env.light.direction.x = f64::from(i) - 5.0;
                let tint = (i % 3 == 0).then_some(Rgb::new(120, 231, 152));
                raster.begin(&mut direct, &view, &env);
                raster.draw(
                    &mut direct,
                    &view,
                    &env,
                    &mesh,
                    &Instance {
                        transform,
                        tint,
                        tag: 0,
                    },
                );
                let stats = raster.stats();
                raster.begin(&mut retained, &view, &env);
                raster.draw_prepared(&mut retained, &view, &env, &prepared, tint);
                assert_eq!(stats, raster.stats());
                assert_eq!(direct, retained);
                raster.finish(&mut direct, &env);
                raster.finish(&mut retained, &env);
                assert_eq!(direct, retained);
            }
        }
    }
}

#[test]
fn prepared_identity_is_exact_and_storage_is_bounded() {
    let mut mesh = terrain(64);
    let prepared = PreparedMesh::new(mesh.clone(), Affine::IDENTITY);
    assert!(prepared.matches(&mesh, &Affine::IDENTITY));
    let mut changed = Affine::IDENTITY;
    changed.matrix[1][2] = -0.0;
    assert!(!prepared.matches(&mesh, &changed));
    changed = Affine::IDENTITY;
    changed.translation.x = f64::from_bits(1);
    assert!(!prepared.matches(&mesh, &changed));
    let old = Arc::downgrade(&mesh);
    Arc::make_mut(&mut mesh).set_material(Material::DEFAULT.emissive(1.0));
    assert!(!prepared.matches(&mesh, &Affine::IDENTITY));
    let bytes = (65 * 65 + 2 * 64 * 64) * size_of::<Vec3>();
    assert_eq!(prepared.geometry_bytes(), bytes);
    let mut raster = Rasterizer::new();
    let mut frame = FrameBuffer::new();
    for i in 0..16 {
        let view = moving_view(i, 1);
        raster.begin(&mut frame, &view, &Environment::DEFAULT);
        raster.draw_prepared(&mut frame, &view, &Environment::DEFAULT, &prepared, None);
        assert_eq!(prepared.geometry_bytes(), bytes);
    }
    drop(prepared);
    assert!(old.upgrade().is_none());
}

#[test]
fn stale_preparation_draws_current_source_once_in_submission_order() {
    let mut mesh = Arc::new(unit_box(RED));
    let prepared = PreparedMesh::new(mesh.clone(), Affine::IDENTITY);
    let camera = Camera::new(Vec3::new(0.0, 0.0, 6.0), Vec3::ZERO);
    let view = View::new(&camera, CELLS, 2.0).unwrap();
    let env = Environment::DEFAULT;
    let mut raster = Rasterizer::new();
    let mut direct = FrameBuffer::new();
    let mut actual = FrameBuffer::new();
    let tinted = Instance::IDENTITY.tinted(BLUE);
    for (i, instance) in [tinted, at(1.0, 0.0, 0.5), tinted].iter().enumerate() {
        if i == 2 {
            *Arc::make_mut(&mut mesh) = unit_box(BLUE);
        }
        raster.begin(&mut direct, &view, &env);
        raster.draw(&mut direct, &view, &env, &mesh, instance);
        let stats = raster.stats();
        assert!(stats.pixels_written > 0);
        raster.begin(&mut actual, &view, &env);
        let hit = prepared.draw_or_fallback(&mut raster, &mut actual, &view, &env, &mesh, instance);
        assert_eq!(hit, i == 0);
        assert_eq!(stats, raster.stats());
        assert_eq!(direct, actual);
        // A later coplanar draw must lose ties to both the fast path and fallback.
        let other = unit_box(Rgb::WHITE);
        raster.draw(&mut actual, &view, &env, &other, instance);
        assert_eq!(direct, actual);
    }
}

#[test]
#[ignore = "release timing probe; not a timing assertion"]
fn prepared_terrain_cost() {
    use std::hint::black_box;
    let mesh = terrain(64);
    let views: Vec<_> = (0..24).map(|i| moving_view(i, 2)).collect();
    let mut builds = Vec::new();
    for _ in 0..25 {
        let start = Instant::now();
        let prepared = PreparedMesh::new(mesh.clone(), Affine::IDENTITY);
        builds.push(start.elapsed());
        black_box(prepared);
    }
    builds.sort_unstable();
    let prepared = PreparedMesh::new(mesh.clone(), Affine::IDENTITY);
    let mut raster = Rasterizer::new();
    let mut frame = FrameBuffer::new();
    let env = Environment::DEFAULT;
    let mut samples = [Vec::new(), Vec::new()];
    for round in 0..12 {
        for path in [round % 2, 1 - round % 2] {
            let start = Instant::now();
            for view in &views {
                raster.begin(&mut frame, view, &env);
                if path == 0 {
                    raster.draw(&mut frame, view, &env, &mesh, &Instance::IDENTITY);
                } else {
                    assert!(prepared.matches(&mesh, &Affine::IDENTITY));
                    raster.draw_prepared(&mut frame, view, &env, &prepared, None);
                }
                raster.finish(&mut frame, &env);
                black_box(&frame);
            }
            if round != 0 {
                samples[path].push(start.elapsed() / 24);
            }
        }
    }
    let [direct, retained] = samples.map(|mut s| {
        s.sort_unstable();
        s[5]
    });
    eprintln!(
        "terrain: build {:?}, direct {direct:?}, prepared {retained:?}, bytes {}",
        builds[12],
        prepared.geometry_bytes()
    );
}

/// Once a mesh was drawn, however little of it showed, showing the rest needs no more room.
#[test]
fn a_mesh_that_comes_into_view_grows_nothing() {
    let mesh = terrain(24);
    let view = |eye: Vec3, target: Vec3| {
        let camera = Camera::new(eye, target).clip(0.5, 200.0);
        View::new(&camera, CELLS, 2.0).expect("a view")
    };
    // At a corner of the ground, looking out; then above all of it.
    let little = view(Vec3::new(23.0, 2.0, 23.0), Vec3::new(40.0, 2.0, 40.0));
    let all = view(Vec3::new(0.0, 60.0, 1.0), Vec3::ZERO);
    let environment = Environment::DEFAULT;
    let instance = Instance::new(Affine::IDENTITY);
    let prepared = PreparedMesh::new(Arc::clone(&mesh), Affine::IDENTITY);
    for retained in [false, true] {
        let mut raster = Rasterizer::new();
        let mut frame = FrameBuffer::new();
        let mut draw = |view: &View| {
            raster.begin(&mut frame, view, &environment);
            if retained {
                raster.draw_prepared(&mut frame, view, &environment, &prepared, None);
            } else {
                raster.draw(&mut frame, view, &environment, &mesh, &instance);
            }
            (raster.stats().triangles_rasterized, raster.geometry.room())
        };
        let (few, room) = draw(&little);
        let (many, after) = draw(&all);
        assert!(few * 4 < many, "{few} then {many}");
        assert_eq!(room, after, "retained: {retained}");
    }
}
