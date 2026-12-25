mod prepared;

use bmux_color::Rgb;
use bmux_tui::geometry::Size;

use super::fill::{FixedTriangle, byte, covered as cover};
use super::raster::facing;
use super::*;
use crate::world::{Camera, Vec3, direction};

const CELLS: Size = Size::new(48, 16);

/// A small seeded generator (`SplitMix64`), so property loops are the same every run.
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A value in `[low, high)`.
    fn range(&mut self, low: f64, high: f64) -> f64 {
        #[allow(clippy::cast_precision_loss)] // 53 bits, exact.
        let unit = (self.next() >> 11) as f64 / (1_u64 << 53) as f64;
        (high - low).mul_add(unit, low)
    }
}

fn render(camera: &Camera, environment: &Environment, scene: &[(&Mesh, Instance)]) -> FrameBuffer {
    let view = View::new(camera, CELLS, 2.0).expect("a view");
    let mut frame = FrameBuffer::new();
    let mut raster = Rasterizer::new();
    raster.begin(&mut frame, &view, environment);
    for (mesh, instance) in scene {
        raster.draw(&mut frame, &view, environment, mesh, instance);
    }
    raster.finish(&mut frame, environment);
    frame
}

fn stats(camera: &Camera, scene: &[(&Mesh, Instance)]) -> RasterStats {
    let view = View::new(camera, CELLS, 2.0).expect("a view");
    let mut frame = FrameBuffer::new();
    let mut raster = Rasterizer::new();
    let environment = Environment::DEFAULT;
    raster.begin(&mut frame, &view, &environment);
    for (mesh, instance) in scene {
        raster.draw(&mut frame, &view, &environment, mesh, instance);
    }
    raster.stats()
}

fn at(x: f64, y: f64, z: f64) -> Instance {
    Instance::new(Transform::at(Vec3::new(x, y, z)).affine())
}

fn unit_box(color: Rgb) -> Mesh {
    Mesh::cuboid(Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0), color)
}

/// Every pixel's depth is unset or a finite distance between the camera's planes.
fn assert_depths_within(frame: &FrameBuffer, near: f64, far: f64) {
    let size = frame.pixels();
    for y in 0..size.height {
        for x in 0..size.width {
            if let Some(depth) = frame.depth(x, y) {
                assert!(depth.is_finite(), "({x}, {y}) {depth}");
                assert!(
                    depth >= near * (1.0 - 1e-9) && depth <= far * (1.0 + 1e-9),
                    "({x}, {y}) {depth}"
                );
            }
        }
    }
}

const RED: Rgb = Rgb::new(220, 40, 40);
const BLUE: Rgb = Rgb::new(40, 60, 220);

#[test]
fn shared_edges_are_painted_exactly_once() {
    // A jittered grid of triangles covering the whole buffer, in both windings, and a grid with
    // every interior vertex on a pixel centre (edges through many centres): every pixel is
    // covered exactly once.
    let (width, height) = (37_u16, 23_u16);
    for (seed, centred) in [(1, false), (2, false), (3, true), (4, true)] {
        let mut random = Seeded(seed);
        let (columns, rows) = (7_u32, 5_u32);
        let mut points = Vec::new();
        for row in 0..=rows {
            for column in 0..=columns {
                let base = [
                    f64::from(width) * f64::from(column) / f64::from(columns),
                    f64::from(height) * f64::from(row) / f64::from(rows),
                ];
                let interior_x = column != 0 && column != columns;
                let interior_y = row != 0 && row != rows;
                let mut jitter = |value: f64, interior: bool| {
                    if !interior {
                        value
                    } else if centred {
                        value.floor() + 0.5
                    } else {
                        value + random.range(-1.5, 1.5)
                    }
                };
                let x = jitter(base[0], interior_x);
                let y = jitter(base[1], interior_y);
                points.push([x, y]);
            }
        }
        let stride = usize::try_from(columns + 1).expect("small");
        let mut counts = vec![0_u32; usize::from(width) * usize::from(height)];
        for row in 0..usize::try_from(rows).expect("small") {
            for column in 0..stride - 1 {
                let corner = |dx: usize, dy: usize| points[(row + dy) * stride + column + dx];
                let (a, b, c, d) = (corner(0, 0), corner(1, 0), corner(1, 1), corner(0, 1));
                let triangles = if random.next().is_multiple_of(2) {
                    [[a, b, c], [a, c, d]]
                } else {
                    [[a, b, d], [b, c, d]]
                };
                for mut triangle in triangles {
                    if random.next().is_multiple_of(2) {
                        triangle.swap(1, 2);
                    }
                    cover(triangle, width, height, |x, y| {
                        counts[usize::from(y) * usize::from(width) + usize::from(x)] += 1;
                    });
                }
            }
        }
        for (index, count) in counts.iter().enumerate() {
            assert_eq!(*count, 1, "seed {seed} pixel {index}");
        }
    }
}

#[test]
fn a_fan_around_a_pixel_centre_covers_each_pixel_once() {
    let (width, height) = (20_u16, 20_u16);
    let center = [10.5, 10.5];
    let ring: Vec<[f64; 2]> = (0..16)
        .map(|index| {
            let angle = std::f64::consts::TAU * f64::from(index) / 16.0;
            [
                (libm::cos(angle) * 8.0).round() + 10.5,
                (libm::sin(angle) * 8.0).round() + 10.5,
            ]
        })
        .collect();
    let mut counts = vec![0_u32; 400];
    for index in 0..ring.len() {
        let triangle = [center, ring[index], ring[(index + 1) % ring.len()]];
        cover(triangle, width, height, |x, y| {
            counts[usize::from(y) * 20 + usize::from(x)] += 1;
        });
    }
    assert!(counts.iter().all(|count| *count <= 1), "{counts:?}");
    assert_eq!(counts[10 * 20 + 10], 1, "the shared centre is painted once");
}

#[test]
fn degenerate_triangles_cover_nothing() {
    for triangle in [
        [[1.0, 1.0], [5.0, 5.0], [9.0, 9.0]],
        [[3.0, 3.0], [3.0, 3.0], [3.0, 3.0]],
        [[0.0, 2.5], [10.0, 2.5], [5.0, 2.5]],
    ] {
        let mut covered = 0;
        cover(triangle, 12, 12, |_, _| covered += 1);
        assert_eq!(covered, 0, "{triangle:?}");
    }
    assert!(FixedTriangle::snap([[f64::NAN, 0.0], [1.0, 1.0], [2.0, 0.0]]).is_none());
    assert!(FixedTriangle::snap([[1e300, 0.0], [1.0, 1.0], [2.0, 0.0]]).is_none());
}

#[test]
fn nearer_draws_win_whatever_the_order() {
    let camera = Camera::new(Vec3::new(0.0, 0.0, 10.0), Vec3::ZERO);
    let unlit = Material::DEFAULT.shading(Shading::Unlit);
    let near = Mesh::quad(
        [
            Vec3::new(-2.0, -2.0, 1.0),
            Vec3::new(2.0, -2.0, 1.0),
            Vec3::new(2.0, 2.0, 1.0),
            Vec3::new(-2.0, 2.0, 1.0),
        ],
        RED,
    )
    .with_material(unlit);
    let far = Mesh::quad(
        [
            Vec3::new(-5.0, -1.0, -1.0),
            Vec3::new(5.0, -1.0, -1.0),
            Vec3::new(5.0, 1.0, -1.0),
            Vec3::new(-5.0, 1.0, -1.0),
        ],
        BLUE,
    )
    .with_material(unlit);
    let environment = Environment::DEFAULT;
    let id = Instance::IDENTITY;
    let one = render(&camera, &environment, &[(&near, id), (&far, id)]);
    let other = render(&camera, &environment, &[(&far, id), (&near, id)]);
    assert_eq!(one, other);
    // The centre shows the near quad; beside it, the far one.
    assert_eq!(one.pixel(24, 16), Some(RED));
    assert_eq!(one.pixel(12, 16), Some(BLUE));
    assert_eq!(one.pixel(0, 0), Some(environment.sky));
}

#[test]
fn interpenetrating_boxes_resolve_per_pixel() {
    let camera = Camera::new(Vec3::new(3.0, 2.5, 6.0), Vec3::ZERO);
    let environment = Environment::DEFAULT;
    let a = unit_box(RED);
    let b = Mesh::cuboid(Vec3::new(-0.4, -1.6, -0.4), Vec3::new(0.4, 1.6, 0.4), BLUE);
    let id = Instance::IDENTITY;
    let skew = Instance::new(Transform::IDENTITY.rotated(0.5, 0.2, 0.1).affine());
    let alone_a = render(&camera, &environment, &[(&a, id)]);
    let alone_b = render(&camera, &environment, &[(&b, skew)]);
    let both = render(&camera, &environment, &[(&a, id), (&b, skew)]);
    let reversed = render(&camera, &environment, &[(&b, skew), (&a, id)]);
    let size = both.pixels();
    let (mut shows_a, mut shows_b) = (0, 0);
    for y in 0..size.height {
        for x in 0..size.width {
            let (da, db) = (alone_a.depth(x, y), alone_b.depth(x, y));
            let expected = match (da, db) {
                (Some(da), Some(db)) => {
                    assert_ne!(da.to_bits(), db.to_bits(), "a tie at ({x}, {y})");
                    if da < db {
                        shows_a += 1;
                        alone_a.pixel(x, y)
                    } else {
                        shows_b += 1;
                        alone_b.pixel(x, y)
                    }
                }
                (Some(_), None) => alone_a.pixel(x, y),
                (None, Some(_)) => alone_b.pixel(x, y),
                (None, None) => Some(environment.sky),
            };
            assert_eq!(both.pixel(x, y), expected, "({x}, {y})");
            assert_eq!(reversed.pixel(x, y), expected, "({x}, {y})");
        }
    }
    // The boxes really interpenetrate: where both cover a pixel, each wins somewhere.
    assert!(shows_a > 0 && shows_b > 0, "{shows_a} {shows_b}");
}

#[test]
fn near_plane_crossing_draws_only_in_front() {
    // A long ground strip under the camera, running from behind it to far ahead.
    let ground = Mesh::quad(
        [
            Vec3::new(-4.0, 0.0, 50.0),
            Vec3::new(4.0, 0.0, 50.0),
            Vec3::new(4.0, 0.0, -200.0),
            Vec3::new(-4.0, 0.0, -200.0),
        ],
        Rgb::new(90, 90, 100),
    );
    let camera = Camera::new(Vec3::new(0.0, 1.5, 0.0), Vec3::new(0.0, 1.0, -10.0)).clip(0.5, 120.0);
    let scene = [(&ground, Instance::IDENTITY)];
    let frame = render(&camera, &Environment::DEFAULT, &scene);
    let stats = stats(&camera, &scene);
    assert!(stats.triangles_clipped > 0, "{stats:?}");
    assert!(stats.pixels_written > 0, "{stats:?}");
    assert_depths_within(&frame, 0.5, 120.0);
    // The bottom row (the ground just in front of the camera) is covered, the top (sky) not.
    assert!(frame.depth(24, 31).is_some());
    assert!(frame.depth(24, 0).is_none());
}

#[test]
fn points_behind_the_camera_never_draw() {
    let camera = Camera::new(Vec3::new(0.0, 0.0, 10.0), Vec3::ZERO);
    let cube = unit_box(RED);
    let behind = [(&cube, at(0.0, 0.0, 14.0))];
    let frame = render(&camera, &Environment::DEFAULT, &behind);
    let stats = stats(&camera, &behind);
    assert_eq!(stats.instances_culled, 1);
    assert_eq!(stats.pixels_written, 0);
    assert!(
        frame
            .color
            .iter()
            .all(|pixel| *pixel == super::frame::pack(Environment::DEFAULT.sky))
    );
    // A triangle with two corners behind the eye and one in front, below the eye: clipped at
    // the near plane, never wrapped around through infinity into the upper half.
    let mut sliver = Mesh::new().with_material(Material::DEFAULT.cull_back_faces(false));
    let a = sliver.push_vertex(Vec3::new(-1.0, -1.0, 12.0), RED);
    let b = sliver.push_vertex(Vec3::new(1.0, -1.0, 12.0), RED);
    let c = sliver.push_vertex(Vec3::new(0.0, -1.0, 0.0), RED);
    assert!(sliver.push_triangle([a, b, c], None));
    let frame = render(
        &camera,
        &Environment::DEFAULT,
        &[(&sliver, Instance::IDENTITY)],
    );
    assert_depths_within(&frame, 0.1, 10_000.0);
    assert!(frame.depth.iter().any(|depth| *depth > 0.0));
    for y in 0..16 {
        for x in 0..48 {
            assert!(frame.depth(x, y).is_none(), "({x}, {y})");
        }
    }
}

#[test]
fn huge_and_degenerate_input_stays_finite() {
    let camera = Camera::new(Vec3::new(0.0, 2.0, 10.0), Vec3::ZERO);
    let mut mesh = Mesh::new().with_material(
        Material::DEFAULT
            .cull_back_faces(false)
            .shading(Shading::Gouraud),
    );
    let mut push = |points: [Vec3; 3]| {
        let indices = points.map(|point| mesh.push_vertex(point, RED));
        mesh.push_triangle(indices, None);
    };
    // Huge.
    push([
        Vec3::new(-1e12, 0.0, -1e12),
        Vec3::new(1e12, 0.0, -1e12),
        Vec3::new(0.0, 0.0, 1e12),
    ]);
    push([
        Vec3::new(-1e30, -5.0, 0.0),
        Vec3::new(1e30, -5.0, 0.0),
        Vec3::new(0.0, 1e30, 0.0),
    ]);
    // Collinear, a point, edge-on to the camera.
    push([
        Vec3::ZERO,
        Vec3::new(1.0, 1.0, 0.0),
        Vec3::new(2.0, 2.0, 0.0),
    ]);
    push([Vec3::X, Vec3::X, Vec3::X]);
    push([
        Vec3::new(0.0, -1.0, -1.0),
        Vec3::new(0.0, 1.0, -1.0),
        Vec3::new(0.0, 2.0, 10.0),
    ]);
    // Non-finite.
    push([Vec3::new(f64::NAN, 0.0, 0.0), Vec3::Y, Vec3::X]);
    push([Vec3::new(f64::INFINITY, 0.0, 0.0), Vec3::Y, Vec3::X]);
    // Through the eye.
    push([
        Vec3::new(-1.0, 2.0, 10.0),
        Vec3::new(1.0, 2.0, 10.0),
        Vec3::new(0.0, 2.0, 0.0),
    ]);
    let frame = render(
        &camera,
        &Environment::DEFAULT,
        &[(&mesh, Instance::IDENTITY)],
    );
    assert_depths_within(&frame, 0.1, 10_000.0);
    let huge = Instance::new(
        Transform::at(Vec3::new(1e9, 0.0, 0.0))
            .scaled(Vec3::new(1e12, 1e-12, 1e12))
            .affine(),
    );
    let frame = render(&camera, &Environment::DEFAULT, &[(&mesh, huge)]);
    assert_depths_within(&frame, 0.1, 10_000.0);
}

#[test]
fn clipping_covers_exactly_the_viewport_for_a_huge_plane() {
    // A wall far larger than the view, crossing the four side planes: every pixel is covered
    // once (no crack along a clip line), at the wall's depth.
    let wall = Mesh::quad(
        [
            Vec3::new(-1e6, -1e6, 0.0),
            Vec3::new(1e6, -1e6, 0.0),
            Vec3::new(1e6, 1e6, 0.0),
            Vec3::new(-1e6, 1e6, 0.0),
        ],
        RED,
    );
    let camera = Camera::new(Vec3::new(0.0, 0.0, 5.0), Vec3::ZERO);
    let scene = [(&wall, Instance::IDENTITY)];
    let frame = render(&camera, &Environment::DEFAULT, &scene);
    let stats = stats(&camera, &scene);
    assert!(stats.triangles_clipped > 0);
    assert_eq!(stats.pixels_written, 48 * 32);
    for y in 0..32 {
        for x in 0..48 {
            let depth = frame.depth(x, y).expect("covered");
            assert!((depth - 5.0).abs() < 1e-9, "({x}, {y}) {depth}");
        }
    }
}

#[test]
fn flat_lighting_follows_the_normal() {
    let environment = Environment {
        light: DirectionalLight {
            direction: Vec3::new(0.0, 0.0, -1.0),
            color: Rgb::WHITE,
        },
        ambient: 0.25,
        ..Environment::DEFAULT
    };
    let camera = Camera::new(Vec3::new(0.0, 0.0, 10.0), Vec3::ZERO);
    let base = Rgb::new(200, 100, 40);
    // Facing the light (and the camera): fully lit.
    let facing = Mesh::quad(
        [
            Vec3::new(-1.0, -1.0, 0.0),
            Vec3::new(1.0, -1.0, 0.0),
            Vec3::new(1.0, 1.0, 0.0),
            Vec3::new(-1.0, 1.0, 0.0),
        ],
        base,
    );
    let frame = render(&camera, &environment, &[(&facing, Instance::IDENTITY)]);
    assert_eq!(frame.pixel(24, 16), Some(base));
    // Turned 60° away: ambient + (1 − ambient) · cos 60°.
    let turned = Instance::new(
        Transform::IDENTITY
            .yawed(std::f64::consts::FRAC_PI_3)
            .affine(),
    );
    let frame = render(&camera, &environment, &[(&facing, turned)]);
    let factor = 0.75f64.mul_add(libm::cos(std::f64::consts::FRAC_PI_3), 0.25);
    let pixel = frame.pixel(24, 16).expect("a pixel");
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // In 0..=255.
    let expected = (200.0 * factor).round() as u8;
    assert_eq!(pixel.r, expected);
    // Seen from behind with back faces drawn: lit from its other side (only ambient here).
    let two_sided = facing
        .clone()
        .with_material(Material::DEFAULT.cull_back_faces(false));
    let behind = Camera::new(Vec3::new(0.0, 0.0, -10.0), Vec3::ZERO);
    let frame = render(&behind, &environment, &[(&two_sided, Instance::IDENTITY)]);
    assert_eq!(frame.pixel(24, 16), Some(Rgb::new(50, 25, 10)));
    let frame = render(&behind, &environment, &[(&facing, Instance::IDENTITY)]);
    assert_eq!(
        frame.pixel(24, 16),
        Some(environment.sky),
        "culled from behind"
    );
}

#[test]
fn gouraud_interpolates_vertex_light() {
    let environment = Environment {
        light: DirectionalLight {
            direction: Vec3::new(-1.0, 0.0, 0.0),
            color: Rgb::WHITE,
        },
        ambient: 0.0,
        ..Environment::DEFAULT
    };
    let camera = Camera::new(Vec3::new(0.0, 0.0, 6.0), Vec3::ZERO);
    let cylinder = Mesh::cylinder(
        Vec3::new(0.0, -1.0, 0.0),
        1.0,
        2.0,
        24,
        Rgb::new(200, 200, 200),
    );
    let smooth = cylinder
        .clone()
        .with_material(Material::DEFAULT.shading(Shading::Gouraud));
    let distinct = |frame: &FrameBuffer| {
        let mut colors: Vec<Rgb> = (0..48).filter_map(|x| frame.pixel(x, 16)).collect();
        colors.sort_unstable();
        colors.dedup();
        colors.len()
    };
    let flat = render(&camera, &environment, &[(&cylinder, Instance::IDENTITY)]);
    let gouraud = render(&camera, &environment, &[(&smooth, Instance::IDENTITY)]);
    assert!(
        distinct(&gouraud) > distinct(&flat),
        "{} {}",
        distinct(&gouraud),
        distinct(&flat)
    );
    // Lit from +x: brighter on the right of the silhouette than on its left.
    let lit: Vec<Rgb> = (0..48)
        .filter_map(|x| gouraud.pixel(x, 16))
        .filter(|pixel| *pixel != environment.sky)
        .collect();
    assert!(lit.last().expect("lit").r > lit.first().expect("lit").r);
}

#[test]
fn emissive_ignores_the_light() {
    let environment = Environment {
        ambient: 0.0,
        light: DirectionalLight {
            direction: Vec3::new(0.0, 0.0, 1.0),
            color: Rgb::WHITE,
        },
        ..Environment::DEFAULT
    };
    let camera = Camera::new(Vec3::new(0.0, 0.0, 10.0), Vec3::ZERO);
    let base = Rgb::new(250, 220, 120);
    let glowing = unit_box(base).with_material(Material::DEFAULT.emissive(1.0));
    let frame = render(&camera, &environment, &[(&glowing, Instance::IDENTITY)]);
    assert_eq!(frame.pixel(24, 16), Some(base));
    let dark = render(
        &camera,
        &environment,
        &[(&unit_box(base), Instance::IDENTITY)],
    );
    assert_eq!(dark.pixel(24, 16), Some(Rgb::BLACK));
}

#[test]
fn fog_fades_toward_the_sky_with_distance() {
    let sky = Rgb::new(100, 150, 200);
    let camera = Camera::new(Vec3::ZERO, Vec3::new(0.0, 0.0, -1.0));
    let wall = |z: f64| {
        Mesh::quad(
            [
                Vec3::new(-100.0, -100.0, z),
                Vec3::new(100.0, -100.0, z),
                Vec3::new(100.0, 100.0, z),
                Vec3::new(-100.0, 100.0, z),
            ],
            Rgb::BLACK,
        )
        .with_material(Material::DEFAULT.shading(Shading::Unlit))
    };
    let at_depth = |fog: Fog, depth: f64| {
        let environment = Environment {
            sky,
            fog,
            ..Environment::DEFAULT
        };
        render(
            &camera,
            &environment,
            &[(&wall(-depth), Instance::IDENTITY)],
        )
        .pixel(24, 16)
        .expect("a pixel")
    };
    let linear = Fog::Linear {
        start: 10.0,
        end: 30.0,
    };
    assert_eq!(at_depth(linear, 5.0), Rgb::BLACK);
    assert_eq!(at_depth(linear, 20.0), Rgb::new(50, 75, 100));
    assert_eq!(at_depth(linear, 40.0), sky);
    let exponential = Fog::Exponential { density: 0.05 };
    let reds: Vec<u8> = [2.0, 10.0, 30.0, 90.0]
        .into_iter()
        .map(|depth| at_depth(exponential, depth).r)
        .collect();
    assert!(reds.windows(2).all(|pair| pair[0] < pair[1]), "{reds:?}");
    assert!(reds[3] <= sky.r);
    // Degenerate settings stay within [0, 1], never NaN.
    for fog in [
        Fog::Linear {
            start: 5.0,
            end: 5.0,
        },
        Fog::Linear {
            start: f64::NAN,
            end: 1.0,
        },
        Fog::Exponential { density: -1.0 },
        Fog::Exponential {
            density: f64::INFINITY,
        },
    ] {
        let amount = fog.amount(10.0);
        assert!((0.0..=1.0).contains(&amount), "{fog:?} {amount}");
    }
}

#[test]
fn instances_outside_the_frustum_are_culled() {
    let camera = Camera::new(Vec3::new(0.0, 0.0, 10.0), Vec3::ZERO).clip(0.1, 50.0);
    let cube = unit_box(RED);
    let scene = [
        (&cube, at(0.0, 0.0, 0.0)),
        (&cube, at(40.0, 0.0, 0.0)),
        (&cube, at(0.0, 30.0, 0.0)),
        (&cube, at(0.0, 0.0, 20.0)),
        (&cube, at(0.0, 0.0, -100.0)),
    ];
    let stats = stats(&camera, &scene);
    assert_eq!(stats.instances_drawn, 1, "{stats:?}");
    assert_eq!(stats.instances_culled, 4, "{stats:?}");
    let view = View::new(&camera, CELLS, 2.0).expect("a view");
    assert!(view.sphere_visible(Vec3::new(0.0, 0.0, 9.95), 0.2));
    assert!(view.box_visible(Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0)));
    assert!(!view.box_visible(Vec3::new(30.0, -1.0, -1.0), Vec3::new(31.0, 1.0, 1.0)));
    assert!(!view.sphere_visible(Vec3::new(f64::NAN, 0.0, 0.0), 1.0));
}

#[test]
fn the_grid_returns_each_visible_item_once() {
    let mut items = Vec::new();
    let mut random = Seeded(7);
    for id in 0..600_u32 {
        let center = Vec3::new(
            random.range(-200.0, 200.0),
            0.0,
            random.range(-200.0, 200.0),
        );
        items.push((id, center, random.range(0.5, 12.0)));
    }
    let mut grid = UniformGrid::build(16.0, items.iter().copied());
    assert_eq!(grid.len(), 600);
    let mut out = Vec::new();
    for (index, yaw) in [0.0, 0.7, 2.0, 3.5, 5.0].into_iter().enumerate() {
        let eye = Vec3::new(10.0, 3.0, -20.0);
        let camera = Camera::new(eye, eye + direction(yaw, -0.1)).clip(0.1, 500.0);
        let view = View::new(&camera, Size::new(80, 24), 2.0).expect("a view");
        let max = 120.0;
        grid.query(&view, max, &mut out);
        assert!(out.windows(2).all(|pair| pair[0] < pair[1]), "sorted, once");
        let forward = view.lens().basis.forward;
        for &(id, center, radius) in &items {
            let depth = forward.dot(center - eye);
            let visible = view.sphere_visible(center, radius) && depth - radius <= max;
            let found = out.binary_search(&id).is_ok();
            assert!(!found || visible, "view {index} id {id}");
            // An item whose centre projects inside the viewport within the distance is found.
            let inside = view
                .project(center)
                .is_some_and(|[x, y]| (0.0..80.0).contains(&x) && (0.0..48.0).contains(&y));
            if depth > 0.2 && depth <= max && inside {
                assert!(found, "view {index} id {id} missing");
            }
        }
        assert!(!out.is_empty(), "view {index}");
    }
    // A second query of the same view gives the same answer.
    let camera = Camera::new(Vec3::new(0.0, 3.0, 0.0), Vec3::new(0.0, 3.0, -1.0));
    let view = View::new(&camera, Size::new(80, 24), 2.0).expect("a view");
    grid.query(&view, 100.0, &mut out);
    let first = out.clone();
    grid.query(&view, 100.0, &mut out);
    assert_eq!(first, out);
    // Empty and degenerate grids.
    let mut empty = UniformGrid::build(10.0, std::iter::empty());
    assert!(empty.is_empty());
    empty.query(&view, 100.0, &mut out);
    assert_eq!(out, Vec::<u32>::new());
    let mut odd = UniformGrid::build(
        f64::NAN,
        [
            (1, Vec3::new(f64::NAN, 0.0, 0.0), 1.0),
            (2, Vec3::new(0.0, 0.0, -5.0), 1.0),
        ],
    );
    odd.query(&view, 100.0, &mut out);
    assert_eq!(out, vec![2]);
}

/// A few buildings along a road.
fn street() -> Vec<(Mesh, Instance)> {
    let mut scene = vec![(
        Mesh::quad(
            [
                Vec3::new(-3.0, 0.0, 20.0),
                Vec3::new(3.0, 0.0, 20.0),
                Vec3::new(3.0, 0.0, -80.0),
                Vec3::new(-3.0, 0.0, -80.0),
            ],
            Rgb::new(70, 70, 80),
        ),
        Instance::IDENTITY,
    )];
    for index in 0..8_i32 {
        let z = f64::from(index).mul_add(-10.0, 10.0);
        for side in [-1.0, 1.0] {
            let height = f64::from((index * 7 + 3) % 5).mul_add(2.0, 4.0);
            scene.push((
                Mesh::cuboid(
                    Vec3::new(-2.0, 0.0, -3.0),
                    Vec3::new(2.0, height, 3.0),
                    Rgb::new(150, 130, 110),
                ),
                at(side * 6.0, 0.0, z),
            ));
        }
    }
    scene
}

#[test]
fn the_same_scene_gives_the_same_digest() {
    let scene = street();
    let camera = Camera::new(Vec3::new(2.0, 3.0, 18.0), Vec3::new(0.0, 1.0, -10.0));
    let environment = Environment {
        fog: Fog::Linear {
            start: 10.0,
            end: 60.0,
        },
        ..Environment::DEFAULT
    };
    let draws: Vec<(&Mesh, Instance)> = scene
        .iter()
        .map(|(mesh, instance)| (mesh, *instance))
        .collect();
    let first = render(&camera, &environment, &draws);
    let second = render(&camera, &environment, &draws);
    assert_eq!(first, second);
    // Pinned: the same bits on every system and every run.
    assert_eq!(
        first.digest(),
        0xf00f_b1fb_f79d_c123,
        "digest {:016x}",
        first.digest()
    );
}

#[test]
fn transforms_turn_scale_and_mirror() {
    let affine = Transform::IDENTITY.rotated(0.7, 0.3, 1.1).affine();
    let turned = affine.apply_vector(Vec3::Z);
    let expected = direction(0.7, 0.3);
    assert!(
        (turned - expected).length() < 1e-12,
        "{turned:?} {expected:?}"
    );
    // A non-uniform scale keeps normals perpendicular to the surface: the plane x + y = 0
    // (normal (1, 1, 0)) holds the tangent (1, −1, 0).
    let squash = Transform::IDENTITY
        .rotated(0.4, 0.0, 0.0)
        .scaled(Vec3::new(3.0, 1.0, 0.5))
        .affine();
    let tangent = squash.apply_vector(Vec3::new(1.0, -1.0, 0.0));
    let matrix = squash.normal_matrix();
    let normal = Vec3::new(
        matrix[0][0] + matrix[0][1],
        matrix[1][0] + matrix[1][1],
        matrix[2][0] + matrix[2][1],
    );
    assert!(tangent.dot(normal).abs() < 1e-12);
    assert!((squash.stretch() - 3.0).abs() < 1e-12);
    // A mirrored copy of a box still faces outward: it covers what the box covers.
    let mut mirrored = Mesh::new();
    mirrored.append(
        &unit_box(RED),
        &Transform::IDENTITY
            .scaled(Vec3::new(-1.0, 1.0, 1.0))
            .affine(),
    );
    let camera = Camera::new(Vec3::new(3.0, 2.0, 5.0), Vec3::ZERO);
    let cube = unit_box(RED);
    let plain = render(
        &camera,
        &Environment::DEFAULT,
        &[(&cube, Instance::IDENTITY)],
    );
    let copy = render(
        &camera,
        &Environment::DEFAULT,
        &[(&mirrored, Instance::IDENTITY)],
    );
    let flip = Instance::new(
        Transform::IDENTITY
            .scaled(Vec3::new(1.0, -1.0, 1.0))
            .affine(),
    );
    let flipped = render(&camera, &Environment::DEFAULT, &[(&cube, flip)]);
    // The box is symmetric, so a mirrored copy drawn with its front faces is the same picture:
    // the same pixels at the same depth (within the 1/256-pixel snapping of a different
    // triangulation) in the same colours. Drawing the back faces instead would cover the same
    // pixels further away, so comparing coverage alone could not tell them apart.
    for (name, mirror) in [("append", &copy), ("instance", &flipped)] {
        let mut covered = 0;
        for y in 0..32 {
            for x in 0..48 {
                let (expected, actual) = (plain.depth(x, y), mirror.depth(x, y));
                assert_eq!(expected.is_some(), actual.is_some(), "{name} ({x}, {y})");
                if let (Some(expected), Some(actual)) = (expected, actual) {
                    covered += 1;
                    assert!(
                        (expected - actual).abs() < 1e-3 * expected,
                        "{name} ({x}, {y}) {expected} {actual}"
                    );
                    assert_eq!(plain.pixel(x, y), mirror.pixel(x, y), "{name} ({x}, {y})");
                }
            }
        }
        assert!(covered > 100, "{name} {covered}");
    }
}

#[test]
fn builders_face_outward() {
    // An L-shaped (concave) footprint, in the other orientation.
    let footprint = [
        [0.0, 0.0],
        [0.0, 4.0],
        [4.0, 4.0],
        [4.0, 3.0],
        [1.0, 3.0],
        [1.0, 0.0],
    ];
    let prism = Mesh::extruded(&footprint, 0.0, 2.0, RED, BLUE);
    // Six walls of two triangles and a roof of four.
    assert_eq!(prism.triangles().len(), 12 + 4);
    let cylinder = Mesh::cylinder(Vec3::ZERO, 1.0, 2.0, 12, RED);
    let cube = Mesh::cuboid(Vec3::ZERO, Vec3::new(1.0, 2.0, 1.0), RED);
    let positions = |mesh: &Mesh, triangle: &Triangle| {
        triangle
            .indices
            .map(|index| mesh.vertices()[usize::try_from(index).expect("index")].position)
    };
    for mesh in [&prism, &cylinder, &cube] {
        let (center, _) = mesh.bounding_sphere().expect("bounds");
        for yaw in [0.0, 1.5, 3.0, 4.5] {
            let eye = center + direction(yaw, 0.6).scale(12.0);
            let stats = stats(&Camera::new(eye, center), &[(mesh, Instance::IDENTITY)]);
            assert!(stats.pixels_written > 0, "{yaw}");
        }
    }
    // Convex solids: each triangle's normal points away from the centre.
    for mesh in [&cylinder, &cube] {
        let (center, _) = mesh.bounding_sphere().expect("bounds");
        for triangle in mesh.triangles() {
            let [a, b, c] = positions(mesh, triangle);
            let normal = (b - a).cross(c - a);
            let centroid = (a + b + c).scale(1.0 / 3.0);
            assert!(normal.dot(centroid - center) > 0.0, "{triangle:?}");
        }
    }
    // The prism's roof faces up, its walls outward from the footprint.
    for triangle in prism.triangles() {
        let [a, b, c] = positions(&prism, triangle);
        let normal = (b - a).cross(c - a).normalized().expect("a normal");
        if [a.y, b.y, c.y].iter().all(|y| (y - 2.0).abs() < 1e-12) {
            assert!(normal.y > 0.999, "{normal:?}");
        } else {
            assert!(normal.y.abs() < 1e-12, "{normal:?}");
            // Just outside the wall's middle is outside the footprint.
            let probe = (a + b + c).scale(1.0 / 3.0).add_scaled(normal, 0.01);
            let inside = |x: f64, z: f64| {
                (0.0..=1.0).contains(&x) && (0.0..=4.0).contains(&z)
                    || (0.0..=4.0).contains(&x) && (3.0..=4.0).contains(&z)
            };
            assert!(!inside(probe.x, probe.z), "{triangle:?} {normal:?}");
        }
    }
    let mut mesh = Mesh::new();
    let index = mesh.push_vertex(Vec3::ZERO, RED);
    assert!(!mesh.push_triangle([index, index, 5], None));
    assert_eq!(mesh.triangles().len(), 0);
}

#[test]
fn xterm_palette_maps_cube_and_grey_exactly() {
    assert_eq!(xterm_256(Rgb::new(0, 0, 0)), 16);
    assert_eq!(xterm_256(Rgb::new(255, 255, 255)), 231);
    assert_eq!(xterm_256(Rgb::new(255, 0, 0)), 196);
    assert_eq!(xterm_256(Rgb::new(95, 135, 175)), 16 + 36 + 12 + 3);
    assert_eq!(xterm_256(Rgb::new(128, 128, 128)), 244);
    assert_eq!(xterm_256(Rgb::new(8, 8, 8)), 232);
    for value in 0..=255_u8 {
        assert!(xterm_256(Rgb::new(value, value / 2, 255 - value)) >= 16);
        let grey = xterm_256(Rgb::new(value, value, value));
        let shown = bmux_color::ansi::xterm_256(grey);
        assert!(shown.r.abs_diff(value) <= 24, "{value} -> {grey}");
    }
    // Dithering moves some pixels of a flat colour to neighbouring indices; without it, none.
    let color = Rgb::new(115, 115, 160);
    let tile = |dither: bool| -> Vec<_> {
        (0..16_u16)
            .map(|i| Palette::Xterm256 { dither }.color(color, i % 4, i / 4))
            .collect()
    };
    assert!(tile(false).windows(2).all(|pair| pair[0] == pair[1]));
    assert!(tile(true).windows(2).any(|pair| pair[0] != pair[1]));
}

#[test]
fn a_resized_buffer_keeps_its_allocation() {
    let mut frame = FrameBuffer::for_cells(Size::new(40, 10));
    assert_eq!(frame.pixels(), Size::new(40, 20));
    let capacity = frame.color.capacity();
    frame.resize(Size::new(20, 10));
    frame.resize(Size::new(40, 10));
    assert_eq!(frame.color.capacity(), capacity);
    assert_eq!(frame.cells(), Size::new(40, 10));
    assert_eq!(frame.pixel(40, 0), None);
    assert_eq!(frame.depth(0, 20), None);
}

#[test]
fn colour_is_interpolated_with_perspective() {
    // A ground strip from black at z = 0 to white at z = −100, seen along it: its colour is
    // linear in world z, so with perspective-correct interpolation each pixel shows
    // 255 · depth / 100 (the eye is at z = 0, looking along −z). Screen-linear interpolation
    // would brighten the near rows several-fold.
    let mut strip = Mesh::new().with_material(
        Material::DEFAULT
            .shading(Shading::Unlit)
            .cull_back_faces(false),
    );
    let near_left = strip.push_vertex(Vec3::new(-50.0, 0.0, 0.0), Rgb::BLACK);
    let near_right = strip.push_vertex(Vec3::new(50.0, 0.0, 0.0), Rgb::BLACK);
    let far_right = strip.push_vertex(Vec3::new(50.0, 0.0, -100.0), Rgb::WHITE);
    let far_left = strip.push_vertex(Vec3::new(-50.0, 0.0, -100.0), Rgb::WHITE);
    assert!(strip.push_triangle([near_left, near_right, far_right], None));
    assert!(strip.push_triangle([near_left, far_right, far_left], None));
    let camera = Camera::new(Vec3::new(0.0, 1.0, 0.0), Vec3::new(0.0, 1.0, -10.0)).clip(0.1, 500.0);
    let frame = render(
        &camera,
        &Environment::DEFAULT,
        &[(&strip, Instance::IDENTITY)],
    );
    let mut checked = 0;
    for y in 0..32 {
        for x in 0..48 {
            let Some(depth) = frame.depth(x, y) else {
                continue;
            };
            let pixel = frame.pixel(x, y).expect("in the buffer");
            assert!(
                pixel.r == pixel.g && pixel.g == pixel.b,
                "({x}, {y}) {pixel:?}"
            );
            let expected = 255.0 * depth / 100.0;
            assert!(
                (f64::from(pixel.r) - expected).abs() <= 1.0,
                "({x}, {y}) depth {depth}: {} not {expected}",
                pixel.r
            );
            checked += 1;
        }
    }
    assert!(checked > 200, "{checked}");
    // The bottom row is the ground about 2.4 units ahead: nearly black (screen-linear
    // interpolation between the clipped near edge and the far edge gives several times more).
    let bottom = frame.pixel(24, 31).expect("covered");
    let depth = frame.depth(24, 31).expect("covered");
    assert!(depth < 5.0, "{depth}");
    assert!(bottom.r <= 12, "{bottom:?}");
}

#[test]
fn clipped_shared_edges_stay_watertight() {
    // An oblique wall of jittered, randomly split triangles that fills the view, turned so it
    // runs behind the camera beside the view: triangles there cross the near plane and a side
    // plane at once. Every pixel is covered (no crack along a clipped shared edge), within the
    // planes.
    for seed in 0..300 {
        let mut random = Seeded(seed);
        let yaw = random.range(0.25, 0.5) * if seed % 2 == 0 { 1.0 } else { -1.0 };
        let tilt = random.range(-0.25, 0.25);
        // The wall's in-plane axes and a point on it, 6 units ahead.
        let across = Vec3::new(libm::cos(yaw), 0.0, -libm::sin(yaw));
        let up = Vec3::new(0.0, libm::cos(tilt), libm::sin(tilt));
        let center = Vec3::new(0.0, 0.0, -6.0);
        let mut wall = Mesh::new().with_material(Material::DEFAULT.cull_back_faces(false));
        let size = 8_u32;
        for row in 0..=size {
            for column in 0..=size {
                let interior = |index: u32| index != 0 && index != size;
                let mut u = (f64::from(column) / f64::from(size)).mul_add(400.0, -200.0);
                let mut v = (f64::from(row) / f64::from(size)).mul_add(400.0, -200.0);
                if interior(column) {
                    u += random.range(-15.0, 15.0);
                }
                if interior(row) {
                    v += random.range(-15.0, 15.0);
                }
                wall.push_vertex(center + across.scale(u) + up.scale(v), RED);
            }
        }
        for row in 0..size {
            for column in 0..size {
                let corner = |dx: u32, dy: u32| (row + dy) * (size + 1) + column + dx;
                let (a, b, c, d) = (corner(0, 0), corner(1, 0), corner(1, 1), corner(0, 1));
                let mut triangles = if random.next().is_multiple_of(2) {
                    [[a, b, c], [a, c, d]]
                } else {
                    [[a, b, d], [b, c, d]]
                };
                for triangle in &mut triangles {
                    if random.next().is_multiple_of(2) {
                        triangle.swap(1, 2);
                    }
                    assert!(wall.push_triangle(*triangle, None));
                }
            }
        }
        let camera = Camera::new(Vec3::ZERO, Vec3::new(0.0, 0.0, -1.0)).clip(0.5, 5000.0);
        let scene = [(&wall, Instance::IDENTITY)];
        let frame = render(&camera, &Environment::DEFAULT, &scene);
        let stats = stats(&camera, &scene);
        assert!(stats.triangles_clipped > 0, "seed {seed} {stats:?}");
        assert_depths_within(&frame, 0.5, 5000.0);
        for y in 0..32 {
            for x in 0..48 {
                assert!(
                    frame.depth(x, y).is_some(),
                    "seed {seed} hole at ({x}, {y})"
                );
            }
        }
    }
}

/// A view at any density covers the same scene: its projection is the half-block view's scaled
/// by the density, and a street drawn at 4 x 8 pixels per cell covers the same share of the
/// viewport as at 1 x 2.
#[test]
fn denser_views_show_the_same_scene() {
    let camera = Camera::new(Vec3::new(2.0, 3.0, 18.0), Vec3::new(0.0, 1.0, -10.0));
    for cells in [CELLS, Size::new(47, 15)] {
        let base = View::new(&camera, cells, 2.0).expect("a view");
        assert_eq!(
            View::with_density(&camera, cells, 2.0, [1, 2]),
            Some(base),
            "View::new is a density of [1, 2]"
        );
        let dense = View::with_density(&camera, cells, 2.0, [4, 8]).expect("a view");
        assert_eq!(dense.pixels(), Size::new(cells.width * 4, cells.height * 8));
        let mut seeded = Seeded(7);
        for _ in 0..200 {
            let point = Vec3::new(
                seeded.range(-20.0, 20.0),
                seeded.range(-5.0, 10.0),
                seeded.range(-80.0, 15.0),
            );
            let (Some([x, y]), Some([dx, dy])) = (base.project(point), dense.project(point)) else {
                continue;
            };
            assert!(x.mul_add(4.0, -dx).abs() < 1e-9 && y.mul_add(4.0, -dy).abs() < 1e-9);
        }
    }
    assert_eq!(View::with_density(&camera, CELLS, 2.0, [0, 2]), None);
    assert_eq!(
        View::with_density(&camera, Size::new(9000, 10), 2.0, [8, 16]),
        None
    );

    let scene = street();
    let draws: Vec<(&Mesh, Instance)> = scene
        .iter()
        .map(|(mesh, instance)| (mesh, *instance))
        .collect();
    let covered = |density: [u16; 2]| {
        let view = View::with_density(&camera, CELLS, 2.0, density).expect("a view");
        let mut frame = FrameBuffer::new();
        let mut raster = Rasterizer::new();
        let environment = Environment::DEFAULT;
        raster.begin(&mut frame, &view, &environment);
        for (mesh, instance) in &draws {
            raster.draw(&mut frame, &view, &environment, mesh, instance);
        }
        assert_eq!(frame.pixels(), view.pixels());
        let size = frame.pixels();
        let count = (0..size.height)
            .flat_map(|y| (0..size.width).map(move |x| (x, y)))
            .filter(|&(x, y)| frame.depth(x, y).is_some())
            .count();
        #[allow(clippy::cast_precision_loss)] // Small counts, exact.
        let share = count as f64 / (f64::from(size.width) * f64::from(size.height));
        share
    };
    let (base, dense) = (covered([1, 2]), covered([4, 8]));
    assert!(base > 0.3 && (base - dense).abs() < 0.02, "{base} {dense}");
}

/// The image of a buffer is its pixels, three bytes each, rows top to bottom, with the sky
/// replaced only where nothing was drawn.
#[test]
fn a_buffer_becomes_an_image_of_its_pixels() {
    let camera = Camera::new(Vec3::new(0.0, 0.0, 6.0), Vec3::ZERO);
    let view = View::with_density(&camera, Size::new(10, 4), 2.0, [3, 5]).expect("a view");
    let mut frame = FrameBuffer::new();
    let mut raster = Rasterizer::new();
    let environment = Environment::DEFAULT;
    raster.begin(&mut frame, &view, &environment);
    raster.draw(
        &mut frame,
        &view,
        &environment,
        &unit_box(RED),
        &Instance::IDENTITY,
    );
    let pixel_bytes = |payload: &bmux_tui::image::ImagePayload| match payload {
        bmux_tui::image::ImagePayload::Pixels {
            bytes,
            width,
            height,
            format: bmux_tui::image::ImagePixelFormat::Rgb8,
        } => {
            assert_eq!((*width, *height), (30, 20));
            bytes.to_vec()
        }
        other => panic!("{other:?}"),
    };
    let plain = pixel_bytes(&frame.image_payload());
    let sky = SkyGradient {
        horizon: Rgb::new(1, 2, 3),
        zenith: Rgb::new(200, 100, 50),
        horizon_row: 15.0,
        rise: 12.0,
        stars: None,
    };
    let mut recorder = Recorder::new();
    recorder.begin(&view, &environment);
    recorder.draw(&unit_box(RED).into(), &Instance::IDENTITY);
    recorder.background(Background::Gradient(sky));
    let spec = RenderSpec::new().image(bmux_tui::image::ImagePixelFormat::Rgb8);
    let drawn = CpuBackend::new().render(&recorder.finish(), &spec);
    let graded = pixel_bytes(drawn.expect("drawn").image().expect("an image"));
    assert_eq!(plain.len(), 30 * 20 * 3);
    let mut drawn = 0;
    for y in 0..20_u16 {
        for x in 0..30_u16 {
            let at = (usize::from(y) * 30 + usize::from(x)) * 3;
            let color = frame.pixel(x, y).expect("a pixel");
            assert_eq!(plain[at..at + 3], [color.r, color.g, color.b]);
            let expected = if frame.depth(x, y).is_none() {
                sky.row(y)
            } else {
                color
            };
            drawn += usize::from(frame.depth(x, y).is_some());
            assert_eq!(graded[at..at + 3], [expected.r, expected.g, expected.b]);
        }
    }
    assert!(drawn > 0 && drawn < 600, "{drawn}");
    let area = bmux_tui::geometry::Rect::new(2, 1, 10, 4);
    let bmux_tui::image::ImageContribution::Present(placement) =
        FrameBuffer::image("view".into(), frame.image_payload(), area)
    else {
        panic!("a placement");
    };
    assert_eq!((placement.destination, placement.clip), (area, area));
    assert_eq!(placement.fit, bmux_tui::image::ImageFit::Stretch);
    assert_eq!(placement.lifecycle, bmux_tui::image::ImageLifecycle::Frame);
}

/// The bytes of an RGB image of `size`.
fn rgb_bytes(payload: &bmux_tui::image::ImagePayload, size: (u32, u32)) -> Vec<u8> {
    let bmux_tui::image::ImagePayload::Pixels {
        bytes,
        width,
        height,
        format: bmux_tui::image::ImagePixelFormat::Rgb8,
    } = payload
    else {
        panic!("{payload:?}");
    };
    assert_eq!((*width, *height), size);
    bytes.to_vec()
}

#[test]
fn payload_closures_see_every_pixel_in_order_and_shade_what_they_say() {
    let camera = Camera::new(Vec3::new(0.0, 0.0, 6.0), Vec3::ZERO);
    let view = View::new(&camera, Size::new(30, 10), 2.0).expect("a view");
    let mut raster = Rasterizer::new();
    let mut frame = FrameBuffer::new();
    let environment = Environment::default();
    raster.begin(&mut frame, &view, &environment);
    raster.draw(
        &mut frame,
        &view,
        &environment,
        &unit_box(RED),
        &Instance::IDENTITY,
    );
    let size = (30, 20);
    let plain = rgb_bytes(&frame.image_payload(), size);

    // A shade that changes nothing gives the plain image, and is asked for each pixel once, row
    // by row, with its colour or `None` for the sky.
    let mut asked = Vec::new();
    let same = frame.image_payload_shaded(|x, y, scene| {
        asked.push((x, y));
        assert_eq!(scene, frame.depth(x, y).and_then(|_| frame.pixel(x, y)));
        scene.unwrap_or(environment.sky)
    });
    assert_eq!(rgb_bytes(&same, size), plain);
    let order: Vec<_> = (0..20).flat_map(|y| (0..30).map(move |x| (x, y))).collect();
    assert_eq!(asked, order);

    // Shading after the fact equals the plain image of a frame painted with those colours.
    let shade = |x: u16, y: u16, scene: Option<Rgb>| {
        let [column, row] = [x, y].map(|at| u8::try_from(at).expect("a small frame"));
        let sky = Rgb::new(column, row, 7);
        scene.map_or(sky, |color| {
            Rgb::new(color.r ^ column, color.g / 2, color.b.wrapping_add(row))
        })
    };
    let mut painted = frame.clone();
    let (colors, _, _) = painted.buffers_mut(frame.pixels());
    for (color, &(x, y)) in colors.iter_mut().zip(&order) {
        let scene = frame.depth(x, y).and_then(|_| frame.pixel(x, y));
        *color = super::frame::pack(shade(x, y, scene));
    }
    let shaded = rgb_bytes(&frame.image_payload_shaded(shade), size);
    assert_eq!(shaded, rgb_bytes(&painted.image_payload(), size));
    assert_ne!(shaded, plain);

    // The sky by rows: asked once per row, `None` leaves the row as it is.
    let sky = |row: u16| row.is_multiple_of(2).then(|| Rgb::new(9, 8, 200));
    let mut rows = Vec::new();
    let graded = frame.image_payload_with(|row| {
        rows.push(row);
        sky(row)
    });
    assert_eq!(rows, (0..20).collect::<Vec<_>>());
    let expected = frame.image_payload_shaded(|_, y, scene| {
        scene.unwrap_or_else(|| sky(y).unwrap_or(environment.sky))
    });
    assert_eq!(rgb_bytes(&graded, size), rgb_bytes(&expected, size));
    assert_eq!(rgb_bytes(&frame.image_payload_with(|_| None), size), plain);

    // Nothing to shade.
    let empty = FrameBuffer::new();
    let none = empty.image_payload_shaded(|_, _, _| unreachable!("no pixels"));
    assert_eq!(rgb_bytes(&none, (0, 0)), [0_u8; 0]);
}

#[test]
fn quantizing_rounds_each_channel_to_its_step() {
    assert_eq!(quantize(Rgb::new(1, 2, 3), 0), Rgb::new(1, 2, 3));
    assert_eq!(quantize(Rgb::new(1, 2, 3), 1), Rgb::new(1, 2, 3));
    assert_eq!(quantize(Rgb::new(1, 2, 3), 4), Rgb::new(0, 4, 4));
    assert_eq!(
        quantize(Rgb::new(254, 253, 130), 8),
        Rgb::new(255, 255, 128)
    );
    for value in 0..=255_u8 {
        for step in [2_u8, 3, 4, 6, 8, 16] {
            let q = quantize(Rgb::new(value, value, value), step).r;
            assert!(q.abs_diff(value) <= step / 2 + 1, "{value} {step} {q}");
        }
    }
    let options = PaintOptions {
        quantize: 8,
        ..PaintOptions::default()
    };
    assert_eq!(
        options.color(Rgb::new(101, 99, 3), 0, 0),
        bmux_tui::style::Color::Rgb(104, 96, 0)
    );
}

/// A held cell keeps what it showed while both pixels stay within the threshold, never drifts
/// farther than that from the scene, and repaints as soon as either pixel moves farther.
#[test]
fn a_hold_keeps_cells_that_barely_change() {
    let mut hold = ColorHold::new(4);
    hold.resize(Size::new(2, 1));
    let a = [Rgb::new(100, 100, 100), Rgb::new(10, 20, 30)];
    assert_eq!(hold.hold(0, 0, a), a);
    let near = [Rgb::new(104, 97, 100), Rgb::new(12, 20, 26)];
    assert_eq!(hold.hold(0, 0, near), a);
    let far = [Rgb::new(105, 100, 100), Rgb::new(10, 20, 30)];
    assert_eq!(hold.hold(0, 0, far), far);
    // Outside the tracked size, nothing is held.
    assert_eq!(hold.hold(5, 0, a), a);
    // A slow drift is followed within the threshold.
    let mut seeded = Seeded(3);
    let mut scene = 100.0_f64;
    for _ in 0..500 {
        scene = (scene + seeded.range(-1.5, 2.0)).clamp(0.0, 255.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within 0..=255.
        let value = scene.round() as u8;
        let pixels = [Rgb::new(value, value, value); 2];
        let shown = hold.hold(1, 0, pixels);
        assert!(shown[0].r.abs_diff(value) <= 4);
    }
    hold.clear();
    assert_eq!(hold.hold(0, 0, near), near);
}

/// Painting through a hold writes the same cells for a slightly changed buffer, and every cell
/// of a changed one.
#[test]
fn held_paints_skip_small_changes() {
    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;
    let cells = Size::new(6, 3);
    let paint = |frame: &FrameBuffer, hold: &mut ColorHold| {
        let mut buffer = Buffer::empty(bmux_tui::geometry::Rect::new(0, 0, 6, 3));
        let mut target = Frame::new(&mut buffer);
        frame.paint_held(
            &mut bmux_tui::paint::PaintCx::new(&mut target),
            0,
            0,
            &PaintOptions::default(),
            hold,
        );
        drop(target);
        buffer
    };
    let mut frame = FrameBuffer::for_cells(cells);
    frame.clear(Rgb::new(100, 120, 140));
    let mut hold = ColorHold::new(3);
    let first = paint(&frame, &mut hold);
    frame.clear(Rgb::new(102, 118, 141));
    assert_eq!(paint(&frame, &mut hold), first);
    frame.clear(Rgb::new(110, 120, 140));
    assert_ne!(paint(&frame, &mut hold), first);
    let mut fresh = ColorHold::new(3);
    assert_eq!(paint(&frame, &mut hold), paint(&frame, &mut fresh));
}

/// The back-face test on the raw cross product accepts, turns and rejects exactly the triangles
/// that normalizing first does: random ones, nearly edge-on and edge-on ones, ones of no size,
/// huge, tiny and not finite ones.
#[test]
fn back_faces_are_those_of_the_normalized_test() {
    let normalized = |cross: Vec3, seen: Vec3, cull: bool| {
        let normal = cross.normalized()?;
        let back = normal.dot(seen) >= 0.0;
        if back && cull {
            return None;
        }
        Some((if back { -normal } else { normal }, back))
    };
    let bits = |facing: Option<(Vec3, bool)>| {
        facing.map(|(normal, back)| ([normal.x, normal.y, normal.z].map(f64::to_bits), back))
    };
    let mut counts = [0_u32; 3];
    let mut check = |cross: Vec3, seen: Vec3| {
        for cull in [false, true] {
            let expected = normalized(cross, seen, cull);
            assert_eq!(
                bits(facing(cross, seen, cull)),
                bits(expected),
                "{cross:?} seen along {seen:?}, culling {cull}"
            );
            counts[expected.map_or(0, |(_, back)| 1 + usize::from(back))] += 1;
        }
    };
    let mut random = Seeded(7);
    let mut vector = |size: f64| {
        Vec3::new(
            random.range(-size, size),
            random.range(-size, size),
            random.range(-size, size),
        )
    };
    let scales = [1.0, 1e-3, 1e3, 1e-150, 1e-160, 1e-310, 1e150, 1e160, 1e300];
    for round in 0..20_000 {
        let (cross, seen) = (vector(1.0), vector(1.0));
        let scale = scales[round % scales.len()];
        let other = scales[round / scales.len() % scales.len()];
        check(cross.scale(scale), seen.scale(other));
        // Edge-on but for rounding, and a few last bits to either side.
        let along = cross.cross(seen);
        check(cross.scale(scale), along.scale(other));
        let nudge = f64::from(i32::try_from(round % 9).expect("few") - 4) * 1e-16;
        check(
            cross.scale(scale),
            (along + cross.scale(nudge)).scale(other),
        );
    }
    let odd = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
        f64::MAX,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    for &x in &odd {
        for &y in &odd {
            for &z in &odd {
                let vector = Vec3::new(x, y, z);
                check(vector, Vec3::new(1.0, -2.0, 0.5));
                check(vector, Vec3::new(0.0, 0.0, 0.0));
                check(vector, vector);
                check(Vec3::new(1.0, -2.0, 0.5), vector);
                check(Vec3::new(0.0, 0.0, 0.0), vector);
            }
        }
    }
    assert!(counts.iter().all(|&count| count > 1000), "{counts:?}");
}

/// Rounding a channel is clamping it and [`f64::round`], next to every half and whole number.
#[test]
fn channels_round_as_the_standard_library_does() {
    let reference = |value: f64| {
        if value > 0.0 {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped.
            let byte = value.min(255.0).round() as u32;
            byte
        } else {
            0
        }
    };
    for step in -10..=530 {
        let mut value = f64::from(step) * 0.5;
        for _ in 0..4 {
            value = value.next_down();
        }
        for _ in 0..9 {
            assert_eq!(byte(value), reference(value), "{value:?}");
            value = value.next_up();
        }
    }
    let mut random = Seeded(3);
    for _ in 0..100_000 {
        let value = random.range(-20.0, 280.0);
        assert_eq!(byte(value), reference(value), "{value:?}");
    }
    for value in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        1e300,
        -1e300,
        5e-324,
    ] {
        assert_eq!(byte(value), reference(value), "{value:?}");
    }
}
