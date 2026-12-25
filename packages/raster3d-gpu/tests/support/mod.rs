//! Seeded scenes of every kind of draw, light and fog: those `bmux_tui_components` pins the CPU
//! renderer's bits with (`raster3d/golden_tests.rs`), but for the decals: there several may lie in
//! one plane at one depth, which only rounding decides between. Here each has a height of its own.

// Each test binary uses part of this.
#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;

use bmux_color::Rgb;
use bmux_gpu::policy::{AdapterRequest, AdapterSelector, GpuClass};
use bmux_gpu::{ContextOptions, GpuContext};
use bmux_raster3d_gpu::GpuBackend;
use bmux_raster3d_gpu::compare::compare;
use bmux_tui::geometry::Size;
use bmux_tui::image::{ImagePayload, ImagePixelFormat};
use bmux_tui_components::raster3d::{
    Background, ColorGrade, CpuBackend, DirectionalLight, Environment, Fog, FrameBuffer, Instance,
    Material, Mesh, PointLight, Recorder, RenderBackend, RenderSpec, Rendered, SceneList, Shading,
    SkyGradient, SpeedLines, Sprite, Stars, Streak, Texture, TextureMaterial, TexturedQuad,
    Transform, View,
};
use bmux_tui_components::world::{Camera, Vec3};

/// A small seeded generator (`SplitMix64`).
pub struct Seeded(pub u64);

impl Seeded {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, count: u32) -> u32 {
        u32::try_from(self.next() % u64::from(count)).expect("below a u32")
    }

    pub fn one_in(&mut self, count: u32) -> bool {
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

    /// Three channels' bits.
    pub fn color_word(&mut self) -> u32 {
        self.below(1 << 24)
    }

    pub fn color(&mut self) -> Rgb {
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
pub enum Draw {
    Mesh(Mesh, Instance, f64),
    Quad(TexturedQuad, Texture, TextureMaterial, u32),
    Sprite(Sprite),
    Streak(Streak),
}

/// A scene of every kind of draw.
pub struct Scene {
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
        let tint = random.color();
        instance.tinted(tint).tagged(1_000 + u32::from(tint.r))
    } else {
        instance
    }
}

fn quad(random: &mut Seeded, reach: f64, lift: f64) -> Draw {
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
        TexturedQuad::ground(x - 4.0, x + 4.0, z - 3.0, z + 3.0, GROUND + lift)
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
pub fn scene(seed: u64, cells: Size, density: [u16; 2]) -> Scene {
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
    for index in 0..random.below(30) + 6 {
        draws.push(match random.below(8) {
            0 => quad(&mut random, 8.0, 0.01 * f64::from(index + 1)),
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
    /// Record this scene.
    pub fn record(&self, recorder: &mut Recorder) {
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
pub const SIZES: [(Size, [u16; 2]); 4] = [
    (Size::new(60, 20), [1, 2]),
    (Size::new(1, 1), [3, 5]),
    (Size::new(23, 9), [7, 13]),
    (Size::new(40, 12), [8, 16]),
];

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// `BMUX_GPU_TESTS=off` skips the tests that need an adapter. Nothing else does: a machine
/// without one fails them.
pub fn skipped() -> bool {
    variable("BMUX_GPU_TESTS").is_some_and(|value| value == "off")
}

/// The adapter to test on: a software one, or `BMUX_RASTER3D_GPU`.
pub fn request() -> AdapterRequest {
    variable("BMUX_RASTER3D_GPU").map_or_else(
        || AdapterRequest {
            class: GpuClass::Software,
            ..AdapterRequest::default()
        },
        |adapter| AdapterRequest {
            class: GpuClass::Any,
            adapter: AdapterSelector::parse(&adapter),
            ..AdapterRequest::default()
        },
    )
}

/// A context to test on, unless the tests are skipped.
pub fn context() -> Option<GpuContext> {
    if skipped() {
        return None;
    }
    let context = GpuContext::create(&request(), &ContextOptions::default(), None)
        .expect("these tests need a software Vulkan driver (lavapipe); BMUX_GPU_TESTS=off skips")
        .context;
    eprintln!("{}", context.summary());
    Some(context)
}

/// Keep `frame` as a portable pixmap, with `marks` in red over it darkened if there are any.
pub fn dump(name: &str, frame: &FrameBuffer, marks: &[(u16, u16)]) {
    let Some(dir) = variable("BMUX_RASTER3D_DUMP") else {
        return;
    };
    let size = frame.pixels();
    let mut bytes = format!("P6 {} {} 255\n", size.width, size.height).into_bytes();
    for y in 0..size.height {
        for x in 0..size.width {
            let color = frame.pixel(x, y).expect("a pixel");
            if marks.is_empty() {
                bytes.extend([color.r, color.g, color.b]);
            } else if marks.contains(&(x, y)) {
                bytes.extend([255, 0, 0]);
            } else {
                bytes.extend([color.r / 4, color.g / 4, color.b / 4]);
            }
        }
    }
    std::fs::write(Path::new(&dir).join(name), bytes).expect("written");
}

/// The image of `rendered` as a frame of colours alone.
pub fn pictured(rendered: &Rendered) -> FrameBuffer {
    let Some(ImagePayload::Pixels {
        bytes,
        width,
        height,
        format: ImagePixelFormat::Rgba8,
    }) = rendered.image()
    else {
        panic!("an image was asked for");
    };
    let side = |side: u32| u16::try_from(side).expect("a view's");
    let mut frame = FrameBuffer::new();
    let (colors, _, _) = frame.buffers_mut(Size::new(side(*width), side(*height)));
    for (color, pixel) in colors.iter_mut().zip(bytes.as_chunks().0) {
        *color = u32::from_le_bytes(*pixel);
    }
    frame
}

/// Draw `scene` on the CPU and on `gpu`, and say how the frames or the finished images differ,
/// if by too much.
pub fn disagreement(gpu: &mut GpuBackend, scene: &Arc<SceneList>, name: &str) -> Option<String> {
    let spec = RenderSpec::new().frame().image(ImagePixelFormat::Rgba8);
    let reference = CpuBackend::new().render(scene, &spec).expect("drawn");
    let drawn = gpu.render(scene, &spec).expect("drawn");
    let frames = [&reference, &drawn].map(|drawn| (**drawn.frame().expect("asked for")).clone());
    let images = [&reference, &drawn].map(pictured);
    [("frame", frames), ("image", images)]
        .into_iter()
        .find_map(|(kind, [reference, drawn])| {
            let mut strays = Vec::new();
            let difference =
                compare(&reference, &drawn, |x, y| strays.push((x, y))).expect("of one size");
            difference.verdict().err().map(|error| {
                dump(&format!("{name}-{kind}-cpu.ppm"), &reference, &[]);
                dump(&format!("{name}-{kind}-gpu.ppm"), &drawn, &[]);
                dump(&format!("{name}-{kind}-strays.ppm"), &reference, &strays);
                format!("{name} {kind}: {error}")
            })
        })
}

/// A finish of everything, different for each `seed`.
pub fn finish(seed: u64, view: &View, recorder: &mut Recorder) {
    let mut random = Seeded(!seed);
    let height = f64::from(view.pixels().height);
    if !random.one_in(4) {
        recorder.background(Background::Gradient(SkyGradient {
            horizon: random.color(),
            zenith: random.color(),
            horizon_row: random.range(-0.2, 1.3) * height,
            rise: random.range(0.1, 1.0) * height,
            stars: (!random.one_in(3)).then(|| Stars {
                color: random.color(),
                amount: random.range(0.1, 1.0),
                size: [
                    u16::try_from(random.below(5)).expect("few"),
                    u16::try_from(random.below(5)).expect("few"),
                ],
                shift: i64::from(random.below(2000)) - 1000,
            }),
        }));
    }
    if !random.one_in(3) {
        recorder.speed_lines(Some(SpeedLines {
            color: random.color(),
            strength: random.range(0.1, 1.0),
            phase: random.range(0.0, 9.0),
        }));
    }
    if random.one_in(2) {
        let gamma = random.range(0.5, 2.0);
        recorder.grade(Some(ColorGrade::from_fn(|level| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // In 0..=255.
            let graded = libm::round(libm::pow(f64::from(level) / 255.0, gamma) * 255.0) as u8;
            graded
        })));
    }
}
