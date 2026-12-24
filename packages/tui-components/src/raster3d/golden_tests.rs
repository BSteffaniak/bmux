//! Seeded scenes of every kind of draw, light and fog, pinned by digests recorded before the
//! renderer was accelerated: whatever draws them (any instruction tier, any number of workers)
//! must give these bits.

use std::num::NonZeroUsize;

use bmux_color::Rgb;
use bmux_cpu_dispatch::testing::for_each_tier;
use bmux_tui::geometry::Size;

use super::*;
use crate::world::{Camera, Vec3};

/// A small seeded generator (`SplitMix64`).
struct Seeded(u64);

impl Seeded {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, count: u32) -> u32 {
        u32::try_from(self.next() % u64::from(count)).expect("below a u32")
    }

    fn one_in(&mut self, count: u32) -> bool {
        self.below(count) == 0
    }

    fn range(&mut self, low: f64, high: f64) -> f64 {
        #[allow(clippy::cast_precision_loss)] // 53 bits, exact.
        let unit = (self.next() >> 11) as f64 / (1_u64 << 53) as f64;
        (high - low).mul_add(unit, low)
    }

    fn point(&mut self, reach: f64) -> Vec3 {
        Vec3::new(
            self.range(-reach, reach),
            self.range(-0.3 * reach, 0.5 * reach),
            self.range(-reach, reach),
        )
    }

    fn color(&mut self) -> Rgb {
        let bits = self.next().to_le_bytes();
        Rgb::new(bits[0], bits[1], bits[2])
    }

    fn coverage(&mut self) -> f64 {
        if self.one_in(3) {
            self.range(-0.1, 1.1)
        } else {
            1.0
        }
    }
}

/// One draw of a scene.
pub(super) enum Draw {
    Mesh(Mesh, Instance, f64),
    Quad(TexturedQuad, Texture, TextureMaterial, u32),
    Sprite(Sprite),
    Streak(Streak),
}

/// A scene of every kind of draw.
pub(super) struct Scene {
    pub view: View,
    pub environment: Environment,
    pub draws: Vec<Draw>,
    pub lights: Vec<PointLight>,
}

fn mesh(random: &mut Seeded) -> Mesh {
    let mut mesh = match random.below(4) {
        0 => Mesh::cylinder(
            Vec3::new(0.0, -1.0, 0.0),
            random.range(0.3, 2.0),
            random.range(0.5, 3.0),
            u16::try_from(3 + random.below(9)).expect("few"),
            random.color(),
        ),
        1 => Mesh::extruded(
            &[
                [-1.0, -1.0],
                [1.5, -0.8],
                [0.4, 0.2],
                [0.9, 1.4],
                [-1.2, 1.0],
            ],
            -0.5,
            random.range(0.0, 3.0),
            random.color(),
            random.color(),
        ),
        _ => {
            let mut mesh = Mesh::new();
            let colors = std::array::from_fn(|_| random.color());
            mesh.push_cuboid(
                Vec3::new(-1.0, -1.0, -1.0),
                Vec3::new(1.0, 1.0, 1.0),
                colors,
            );
            mesh
        }
    };
    // A loose triangle of three colours, some with a face colour of its own.
    let corners: [Vec3; 3] = std::array::from_fn(|_| random.point(2.5));
    let indices = corners.map(|corner| {
        let color = random.color();
        if random.one_in(2) {
            mesh.push_vertex_with_normal(corner, color, corner)
        } else {
            mesh.push_vertex(corner, color)
        }
    });
    let face = random.one_in(4).then(|| random.color());
    assert!(mesh.push_triangle(indices, face));
    let shading = [Shading::Flat, Shading::Gouraud, Shading::Unlit];
    mesh.with_material(
        Material::DEFAULT
            .shading(shading[random.below(3) as usize])
            .emissive(random.range(-0.2, 0.6))
            .cull_back_faces(!random.one_in(3)),
    )
}

fn instance(random: &mut Seeded, reach: f64) -> Instance {
    let mut scale = Vec3::new(
        random.range(0.3, 3.0),
        random.range(0.3, 3.0),
        random.range(0.3, 3.0),
    );
    if random.one_in(4) {
        scale.x = -scale.x;
    }
    let transform = Transform::at(random.point(reach))
        .rotated(
            random.range(-3.2, 3.2),
            random.range(-1.0, 1.0),
            random.range(-1.0, 1.0),
        )
        .scaled(scale)
        .affine();
    let instance = Instance::new(transform);
    if random.one_in(2) {
        instance.tinted(random.color())
    } else {
        instance
    }
}

fn quad(random: &mut Seeded, reach: f64) -> Draw {
    let texture = Texture::from_fn(
        u16::try_from(1 + random.below(17)).expect("few"),
        u16::try_from(1 + random.below(9)).expect("few"),
        |_, _| (!random.one_in(4)).then(|| random.color()),
    );
    let center = random.point(reach);
    let (right, up) = (random.point(3.0), random.point(3.0));
    let mut quad = if random.one_in(3) {
        // A decal on the ground.
        let (x, z) = (center.x, center.z);
        TexturedQuad::ground(x - 4.0, x + 4.0, z - 3.0, z + 3.0, GROUND)
    } else {
        TexturedQuad::new([
            center - right + up,
            center + right + up,
            center + right - up,
            center - right - up,
        ])
    };
    let mut material = if random.one_in(2) {
        quad = quad.tiled(random.range(0.5, 5.0), random.range(-3.0, 3.0));
        TextureMaterial::DECAL
    } else {
        TextureMaterial::DEFAULT
    };
    material = material.two_sided(!random.one_in(4));
    Draw::Quad(quad, texture, material, 1 + random.below(9))
}

/// The height of the ground.
const GROUND: f64 = -2.0;

/// The scene of `seed`, `cells` large at `density` pixels per cell.
pub(super) fn scene(seed: u64, cells: Size, density: [u16; 2]) -> Scene {
    let mut random = Seeded(seed);
    let eye = random.point(14.0);
    let mut target = random.point(5.0);
    if (target - eye).length() < 1.0 {
        target = target + Vec3::new(3.0, 1.0, 4.0);
    }
    let camera = Camera::new(eye, target).clip(random.range(0.05, 0.6), random.range(25.0, 80.0));
    let view = View::with_density(&camera, cells, 2.0, density).expect("a view");
    let environment = Environment {
        sky: random.color(),
        light: DirectionalLight {
            direction: random.point(1.0),
            color: random.color(),
        },
        ambient: random.range(0.0, 0.7),
        fog: match random.below(3) {
            0 => Fog::None,
            1 => Fog::Linear {
                start: random.range(0.0, 10.0),
                end: random.range(12.0, 50.0),
            },
            _ => Fog::Exponential {
                density: random.range(0.005, 0.1),
            },
        },
    };
    let mut draws = Vec::new();
    for _ in 0..random.below(30) + 6 {
        draws.push(match random.below(8) {
            0 => quad(&mut random, 8.0),
            1 => {
                let size = random.range(0.0, 2.0);
                Draw::Sprite(
                    Sprite::new(random.point(9.0), size, random.color())
                        .at_least(random.range(-1.0, 4.0))
                        .round(random.one_in(2))
                        .coverage(random.coverage())
                        .tagged(random.below(5)),
                )
            }
            2 => {
                let from = random.point(9.0);
                let to = if random.one_in(8) {
                    from
                } else {
                    from + random.point(4.0)
                };
                Draw::Streak(
                    Streak::new(from, to, random.range(0.0, 0.4), random.color())
                        .tail(random.color())
                        .at_least(random.range(0.0, 3.0))
                        .coverage(random.coverage())
                        .tagged(random.below(5)),
                )
            }
            _ => {
                let mesh = mesh(&mut random);
                let instance = instance(&mut random, 9.0);
                Draw::Mesh(mesh, instance, random.coverage())
            }
        });
    }
    // The same mesh again where it already is: the first drawn must keep its pixels.
    if let Some(again) = draws.iter().find_map(|draw| match draw {
        Draw::Mesh(mesh, instance, _) => Some((mesh.clone(), *instance)),
        _ => None,
    }) {
        draws.push(Draw::Mesh(again.0, again.1.tinted(random.color()), 1.0));
    }
    let ground = TexturedQuad::ground(-60.0, 60.0, -60.0, 60.0, GROUND).corners;
    let [far_left, far_right, near_right, near_left] = ground;
    draws.push(Draw::Mesh(
        Mesh::quad([near_left, near_right, far_right, far_left], random.color()),
        Instance::IDENTITY,
        1.0,
    ));
    let lights = (0..random.below(9))
        .map(|_| {
            let light = PointLight::new(random.point(9.0), random.color(), random.range(0.5, 14.0))
                .intensity(random.range(0.2, 3.0))
                .bands([0, 3, 5, 40][random.below(4) as usize]);
            if random.one_in(2) {
                light.spot(
                    random.point(1.0),
                    random.range(0.1, 0.6),
                    random.range(0.3, 1.4),
                )
            } else {
                light
            }
        })
        .collect();
    Scene {
        view,
        environment,
        draws,
        lights,
    }
}

impl Scene {
    /// Draw this scene directly.
    fn rasterize(&self, raster: &mut Rasterizer, frame: &mut FrameBuffer) {
        let (view, environment) = (&self.view, &self.environment);
        raster.begin(frame, view, environment);
        for draw in &self.draws {
            match draw {
                Draw::Mesh(mesh, instance, coverage) => {
                    raster.draw_dithered(frame, view, environment, mesh, instance, *coverage);
                }
                Draw::Quad(quad, texture, material, tag) => {
                    raster.draw_textured(frame, view, environment, quad, texture, material, *tag);
                }
                Draw::Sprite(sprite) => raster.draw_sprite(frame, view, environment, sprite),
                Draw::Streak(streak) => raster.draw_streak(frame, view, environment, streak),
            }
        }
        raster.light(frame, view, environment, &self.lights);
        raster.finish(frame, environment);
    }

    /// Record this scene.
    pub(super) fn record(&self, recorder: &mut Recorder) {
        recorder.begin(&self.view, &self.environment);
        for draw in &self.draws {
            match draw {
                Draw::Mesh(mesh, instance, coverage) => {
                    recorder.draw_dithered(&mesh.clone().into(), instance, *coverage);
                }
                Draw::Quad(quad, texture, material, tag) => {
                    recorder.draw_textured(quad, &texture.clone().into(), material, *tag);
                }
                Draw::Sprite(sprite) => recorder.draw_sprite(sprite),
                Draw::Streak(streak) => recorder.draw_streak(streak),
            }
        }
        recorder.light(&self.lights);
    }
}

/// The sizes the scenes are drawn at: half blocks, odd sizes, dense pixels.
pub(super) const SIZES: [(Size, [u16; 2]); 4] = [
    (Size::new(60, 20), [1, 2]),
    (Size::new(1, 1), [3, 5]),
    (Size::new(23, 9), [7, 13]),
    (Size::new(40, 12), [8, 16]),
];

/// Seeds per size.
pub(super) const SEEDS: u64 = 48;

/// A digest of `frame` (colours, depths), its tags and `stats`, folded into `hash`.
pub(super) fn fold(hash: u64, frame: &FrameBuffer, stats: RasterStats) -> u64 {
    let mut hash = hash;
    let mut feed = |value: u64| {
        for byte in value.to_le_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    };
    feed(frame.digest());
    let size = frame.pixels();
    for y in 0..size.height {
        for x in 0..size.width {
            feed(u64::from(frame.tag(x, y).expect("a pixel")));
        }
    }
    for count in [
        stats.instances_drawn,
        stats.instances_culled,
        stats.triangles_submitted,
        stats.triangles_culled,
        stats.triangles_clipped,
        stats.triangles_rasterized,
        stats.pixels_written,
    ] {
        feed(count);
    }
    hash
}

/// The digest of every seed at each of [`SIZES`], from the renderer as it was before any
/// kernel was dispatched, tiled or threaded.
pub(super) const GOLDEN: [u64; 4] = [
    0xfa0f_3f67_70be_8add,
    0x3023_6877_4ff3_1971,
    0x4160_8432_0dc4_5a27,
    0x3d41_b045_b91b_6240,
];

#[test]
fn seeded_scenes_keep_the_digests_of_the_reference() {
    let mut raster = Rasterizer::new();
    let mut frame = FrameBuffer::new();
    let digests = SIZES.map(|(cells, density)| {
        (0..SEEDS).fold(0xcbf2_9ce4_8422_2325, |hash, seed| {
            scene(seed, cells, density).rasterize(&mut raster, &mut frame);
            fold(hash, &frame, raster.stats())
        })
    });
    assert_eq!(digests, GOLDEN, "{digests:#018x?}");
}

/// The digests of the seeded scenes recorded and drawn by `backend`.
pub(super) fn backend_digests(backend: &mut dyn RenderBackend) -> [u64; 4] {
    let mut recorder = Recorder::new();
    SIZES.map(|(cells, density)| {
        (0..SEEDS).fold(0xcbf2_9ce4_8422_2325, |hash, seed| {
            scene(seed, cells, density).record(&mut recorder);
            let drawn = backend
                .render(&recorder.finish(), &RenderSpec::new().frame())
                .expect("drawn");
            fold(hash, drawn.frame().expect("asked for"), drawn.stats())
        })
    })
}

#[test]
fn recorded_scenes_keep_the_digests_of_the_reference() {
    let digests = backend_digests(&mut CpuBackend::new());
    assert_eq!(digests, GOLDEN, "{digests:#018x?}");
}

#[test]
fn every_tier_gives_the_digests_of_the_reference() {
    let mut raster = Rasterizer::new();
    let mut frame = FrameBuffer::new();
    for_each_tier(|tier| {
        let digests = SIZES.map(|(cells, density)| {
            (0..SEEDS).fold(0xcbf2_9ce4_8422_2325, |hash, seed| {
                scene(seed, cells, density).rasterize(&mut raster, &mut frame);
                fold(hash, &frame, raster.stats())
            })
        });
        assert_eq!(digests, GOLDEN, "direct, {tier:?}: {digests:#018x?}");
        let digests = backend_digests(&mut CpuBackend::new());
        assert_eq!(digests, GOLDEN, "recorded, {tier:?}: {digests:#018x?}");
    });
}

/// However many threads draw the scenes, and with whichever kernels, they are the same.
#[test]
fn every_number_of_threads_gives_the_digests_of_the_reference() {
    let machine = std::thread::available_parallelism().map_or(4, NonZeroUsize::get);
    for threads in [1, 2, 7, machine] {
        let threads = NonZeroUsize::new(threads).expect("some");
        for_each_tier(|tier| {
            let mut backend = CpuBackend::new().threads(threads).splitting_small_frames();
            let digests = backend_digests(&mut backend);
            assert_eq!(
                digests, GOLDEN,
                "{threads} threads, {tier:?}: {digests:#018x?}"
            );
        });
    }
}

/// Frames submitted before any is collected are drawn together, each as if alone.
#[test]
fn frames_drawn_together_are_those_drawn_alone() {
    let threads = NonZeroUsize::new(3).expect("some");
    let mut recorder = Recorder::new();
    let cells = RenderSpec::new().frame().cells(CellOptions::new().hold(3));
    for seeds in 0..12 {
        let mut alone = CpuBackend::new().threads(NonZeroUsize::MIN);
        // Two streams that hold colours, one of them twice, and a frame of no cells.
        let views = [
            (seeds * 4, SIZES[0], cells.stream(1)),
            (seeds * 4 + 1, SIZES[3], RenderSpec::new().frame()),
            (seeds * 4 + 2, SIZES[0], cells.stream(2)),
            (seeds * 4 + 3, SIZES[0], cells.stream(1)),
        ];
        let mut together = CpuBackend::new().threads(threads).splitting_small_frames();
        let mut tickets = Vec::new();
        let mut expected = Vec::new();
        for (seed, (size, density), spec) in views {
            scene(seed, size, density).record(&mut recorder);
            let list = recorder.finish();
            expected.push(alone.render(&list, &spec).expect("drawn"));
            tickets.push(together.submit(&list, &spec).expect("submitted"));
        }
        for (ticket, expected) in tickets.into_iter().zip(expected) {
            let drawn = together
                .collect(ticket, Wait::Poll)
                .expect("drawn")
                .expect("ready");
            assert_eq!(drawn.stats(), expected.stats());
            assert_eq!(drawn.frame(), expected.frame());
            assert_eq!(drawn.cells(), expected.cells());
        }
    }
}

/// Where a second thread starts to pay, for `tiles::PER_THREAD`: frames of a few sizes drawn on
/// one and on two threads, split whatever their size.
#[test]
#[ignore = "a measurement; run in release with --ignored --nocapture"]
fn two_threads_against_one() {
    println!("| pixels | 1 thread, median us | 2 threads, median us |");
    println!("| ---: | ---: | ---: |");
    let mut recorder = Recorder::new();
    for (cells, density) in [
        (Size::new(40, 12), [4, 8]),
        (Size::new(80, 24), [4, 8]),
        (Size::new(60, 20), [8, 16]),
        (Size::new(80, 24), [8, 16]),
        (Size::new(100, 40), [8, 16]),
    ] {
        let lists: Vec<_> = (0..SEEDS)
            .map(|seed| {
                scene(seed, cells, density).record(&mut recorder);
                recorder.finish()
            })
            .collect();
        let [one, two] = [1, 2].map(|threads| {
            let threads = NonZeroUsize::new(threads).expect("some");
            let mut backend = CpuBackend::new().threads(threads).splitting_small_frames();
            let spec = RenderSpec::new().image(bmux_tui::image::ImagePixelFormat::Rgb8);
            let mut times = Vec::new();
            for _ in 0..20 {
                for list in &lists {
                    let started = std::time::Instant::now();
                    std::hint::black_box(backend.render(list, &spec).expect("drawn"));
                    times.push(started.elapsed());
                }
            }
            times.sort_unstable();
            times[times.len() / 2].as_micros()
        });
        let pixels = u32::from(cells.width * density[0]) * u32::from(cells.height * density[1]);
        println!("| {pixels} | {one} | {two} |");
    }
}
