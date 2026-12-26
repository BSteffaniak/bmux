//! What a frame of an open-world game costs to draw, on every path `raster3d` has: a scene of
//! terrain tiles, a far horizon, thousands of tinted boxes (a tenth of them moving) and night
//! lights, seen by one player or by two on a split screen.
//!
//! ```text
//! cargo run --release -p bmux_raster3d_gpu --example raster3d_gtt -- [FRAMES] [FILTER]
//! ```
//!
//! `FRAMES` (60) frames are measured after a third as many to warm up. `FILTER` keeps the lines
//! containing it (`boxes=2000`, `1.5M`, `gpu`). Each line gives the median and the 95th
//! percentile in milliseconds from the first recorded draw to the finished picture, how many
//! thousand instructions this thread retired for a frame (where the machine counts them), and a
//! digest of the last frame, equal for every CPU path. `BMUX_RASTER3D_GPU` names the GPU to measure too
//! (a part of its name); without it no GPU driver is loaded.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::hash::{DefaultHasher, Hash, Hasher};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Instant;

use bmux_bench::instructions::InstructionCounter;
use bmux_color::Rgb;
use bmux_gpu::policy::{AdapterRequest, AdapterSelector, GpuClass};
use bmux_gpu::{ContextOptions, GpuContext};
use bmux_raster3d_gpu::GpuBackend;
use bmux_tui::geometry::Size;
use bmux_tui::image::{ImagePayload, ImagePixelFormat};
use bmux_tui_components::raster3d::{
    Affine, CpuBackend, Environment, Fog, FrameBuffer, Instance, Mesh, MeshRef, Part, PointLight,
    PreparedMesh, Rasterizer, Recorder, RenderBackend, RenderSpec, SceneList, Transform, View,
    Wait,
};
use bmux_tui_components::world::{Camera, Vec3};

/// Terrain tiles along one side of the square around the player.
const TILES: i32 = 9;
/// A tile's side in metres, and the vertices along it.
const TILE: f64 = 48.0;
const TILE_STEPS: u32 = 16;
/// How far the horizon reaches.
const FAR: f64 = 8500.0;
const LIGHTS: u32 = 24;
const BOXES: [u32; 4] = [100, 2_000, 8_000, 16_000];

/// `x` in `[0, 1)`, the same for the same `seed` and `index`.
fn random(seed: u32, index: u32) -> f64 {
    let mut z = (u64::from(seed) << 32 | u64::from(index)).wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    let high = u32::try_from((z ^ (z >> 31)) >> 32).unwrap_or_default();
    f64::from(high) / 4_294_967_296.0
}

fn height(x: f64, z: f64) -> f64 {
    2.5f64.mul_add(libm::sin(x * 0.021), 2.0 * libm::cos(z * 0.017)) - 4.0
}

fn color(seed: u32, index: u32) -> Rgb {
    let channel = |offset: u32| {
        let value = 180.0f64.mul_add(random(seed, index * 3 + offset), 60.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 60 to 240.
        let value = value as u8;
        value
    };
    Rgb::new(channel(0), channel(1), channel(2))
}

/// A box of the game: a building, a crate, a car's body.
struct Block {
    transform: Transform,
    tint: Rgb,
    moving: bool,
}

impl Block {
    fn instance(&self, frame: u32) -> Instance {
        let mut transform = self.transform;
        if self.moving {
            let t = f64::from(frame) / 30.0;
            let swing = libm::sin(t + transform.translation.z);
            transform.translation.x = 6.0f64.mul_add(swing, transform.translation.x);
            transform.yaw += t;
        }
        Instance::new(transform.affine()).tinted(self.tint)
    }
}

struct World {
    /// Terrain and horizon: they never move.
    ground: Vec<(MeshRef, PreparedMesh, Part)>,
    cube: MeshRef,
    blocks: Vec<Block>,
    lights: Vec<PointLight>,
}

/// A square of ground between two corners, `steps` quads a side.
fn ground(low: [f64; 2], high: [f64; 2], steps: u32, seed: u32) -> Mesh {
    let mut mesh = Mesh::new();
    let at = |axis: usize, step: u32| {
        (high[axis] - low[axis]).mul_add(f64::from(step) / f64::from(steps), low[axis])
    };
    let mut ids = Vec::new();
    for row in 0..=steps {
        for column in 0..=steps {
            let (x, z) = (at(0, column), at(1, row));
            let shade = color(seed, row * (steps + 1) + column);
            let green = Rgb::new(shade.r / 3, 60 + shade.g / 3, shade.b / 4);
            ids.push(mesh.push_vertex(Vec3::new(x, height(x, z), z), green));
        }
    }
    let id = |row: u32, column: u32| ids[(row * (steps + 1) + column) as usize];
    for row in 0..steps {
        for column in 0..steps {
            let corners = [
                id(row, column),
                id(row + 1, column),
                id(row + 1, column + 1),
                id(row, column + 1),
            ];
            mesh.push_triangle([corners[0], corners[1], corners[2]], None);
            mesh.push_triangle([corners[0], corners[2], corners[3]], None);
        }
    }
    mesh
}

impl World {
    fn new(boxes: u32) -> Self {
        let half = f64::from(TILES) * TILE / 2.0;
        let mut meshes = Vec::new();
        for row in 0..TILES {
            for column in 0..TILES {
                let low = [column, row].map(|at| f64::from(at).mul_add(TILE, -half));
                let high = low.map(|at| at + TILE);
                let seed = u32::try_from(row * TILES + column).unwrap_or_default();
                meshes.push(ground(low, high, TILE_STEPS, seed));
            }
        }
        for (side, (low, high)) in [
            ([-FAR, -FAR], [FAR, -half]),
            ([-FAR, half], [FAR, FAR]),
            ([-FAR, -half], [-half, half]),
            ([half, -half], [FAR, half]),
        ]
        .into_iter()
        .enumerate()
        {
            let seed = 1_000 + u32::try_from(side).unwrap_or_default();
            meshes.push(ground(low, high, 2 * TILE_STEPS, seed));
        }
        let ground = meshes
            .into_iter()
            .map(|mesh| {
                let mesh = Arc::new(mesh);
                let prepared = PreparedMesh::new(Arc::clone(&mesh), Affine::IDENTITY);
                let mesh = MeshRef::new((*mesh).clone());
                let part = Part::record(|part| part.draw(&mesh, &Instance::IDENTITY));
                (mesh, prepared, part)
            })
            .collect();
        let unit = Mesh::cuboid(
            Vec3::new(-0.5, 0.0, -0.5),
            Vec3::new(0.5, 1.0, 0.5),
            Rgb::WHITE,
        );
        let blocks = (0..boxes)
            .map(|index| {
                let place = |offset: u32| (random(7, index * 6 + offset) - 0.5) * 1.8 * half;
                let (x, z) = (place(0), place(1));
                let side = |offset: u32| 5.0f64.mul_add(random(7, index * 6 + offset), 0.4);
                Block {
                    transform: Transform::at(Vec3::new(x, height(x, z), z))
                        .yawed(6.0 * random(7, index * 6 + 5))
                        .scaled(Vec3::new(side(2), 1.5 * side(3), side(4))),
                    tint: color(8, index),
                    moving: index % 10 == 0,
                }
            })
            .collect();
        let lights = (0..LIGHTS)
            .map(|index| {
                let place = |offset: u32| (random(9, index * 2 + offset) - 0.5) * 120.0;
                let (x, z) = (place(0), place(1));
                let position = Vec3::new(x, height(x, z) + 6.0, z);
                let lamp = PointLight::new(position, Rgb::new(255, 214, 150), 16.0).bands(16);
                if index % 3 == 0 {
                    lamp.spot(Vec3::new(0.0, -1.0, 0.0), 0.85, 1.4)
                } else {
                    lamp
                }
            })
            .collect();
        Self {
            ground,
            cube: MeshRef::new(unit),
            blocks,
            lights,
        }
    }

    /// The view of `player` in `frame`: driving through the middle, looking around.
    fn view(player: u32, frame: u32, cells: Size, density: [u16; 2]) -> View {
        let t = f64::from(frame) / 30.0;
        let angle = 0.3f64.mul_add(t, f64::from(player) * 2.0);
        let eye = Vec3::new(3.0 * t, 5.0, f64::from(player) * 12.0);
        let ahead = Vec3::new(libm::sin(angle), -0.12, -libm::cos(angle));
        let camera = Camera::new(eye, eye.add_scaled(ahead, 1.0))
            .fov(60_f64.to_radians())
            .clip(0.08, FAR);
        View::with_density(&camera, cells, 2.0, density).expect("a view")
    }
}

const fn environment() -> Environment {
    Environment {
        sky: Rgb::new(40, 50, 80),
        ambient: 0.4,
        fog: Fog::Linear {
            start: 150.0,
            end: 6000.0,
        },
        ..Environment::DEFAULT
    }
}

/// One way to draw a frame of some views, giving each view's pixels.
enum Path {
    /// [`Rasterizer`]: how the game draws today, its ground prepared, or without that.
    Rasterizer(Box<Rasterizer>, Vec<FrameBuffer>, bool),
    /// A recorder per view, and a backend.
    Recorded(Vec<Recorder>, Box<dyn RenderBackend>),
    /// Recording alone, which gives no pixels.
    Recording(Vec<Recorder>),
}

/// Record a frame of `world`, seen through `view`.
fn record(world: &World, frame: u32, recorder: &mut Recorder, view: &View) -> Arc<SceneList> {
    recorder.begin(view, &environment());
    for (_, _, part) in &world.ground {
        recorder.part(part);
    }
    let instances = world.blocks.iter().map(|block| block.instance(frame));
    recorder.draw_many(&world.cube, instances);
    recorder.light(&world.lights);
    recorder.finish()
}

impl Path {
    fn draw(&mut self, world: &World, frame: u32, views: &[View]) -> Vec<ImagePayload> {
        let environment = environment();
        match self {
            Self::Rasterizer(raster, buffers, prepare) => {
                buffers.resize_with(views.len(), FrameBuffer::new);
                buffers
                    .iter_mut()
                    .zip(views)
                    .map(|(buffer, view)| {
                        raster.begin(buffer, view, &environment);
                        for (mesh, prepared, _) in &world.ground {
                            if *prepare {
                                raster.draw_prepared(buffer, view, &environment, prepared, None);
                            } else {
                                raster.draw(buffer, view, &environment, mesh, &Instance::IDENTITY);
                            }
                        }
                        for block in &world.blocks {
                            let instance = block.instance(frame);
                            raster.draw(buffer, view, &environment, &world.cube, &instance);
                        }
                        raster.light(buffer, view, &environment, &world.lights);
                        raster.finish(buffer, &environment);
                        buffer.image_payload()
                    })
                    .collect()
            }
            Self::Recording(recorders) => {
                recorders.resize_with(views.len(), Recorder::new);
                for (recorder, view) in recorders.iter_mut().zip(views) {
                    std::hint::black_box(record(world, frame, recorder, view));
                }
                Vec::new()
            }
            Self::Recorded(recorders, backend) => {
                recorders.resize_with(views.len(), Recorder::new);
                let spec = RenderSpec::new().image(ImagePixelFormat::Rgb8);
                let tickets: Vec<_> = recorders
                    .iter_mut()
                    .zip(views)
                    .zip(0..)
                    .map(|((recorder, view), stream)| {
                        let scene = record(world, frame, recorder, view);
                        backend
                            .submit(&scene, &spec.stream(stream))
                            .expect("submitted")
                    })
                    .collect();
                tickets
                    .into_iter()
                    .map(|ticket| {
                        let drawn = backend.collect(ticket, Wait::Block).expect("drawn");
                        drawn
                            .and_then(|drawn| drawn.image().cloned())
                            .expect("an image")
                    })
                    .collect()
            }
        }
    }
}

fn digest(images: &[ImagePayload]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for image in images {
        if let ImagePayload::Pixels { bytes, .. } = image {
            bytes.hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// The GPU the variable `BMUX_RASTER3D_GPU` selects; without it none is touched.
fn gpu() -> Option<GpuContext> {
    let request = AdapterRequest {
        class: GpuClass::Any,
        adapter: AdapterSelector::parse(&std::env::var("BMUX_RASTER3D_GPU").ok()?),
        ..AdapterRequest::default()
    };
    match GpuContext::create(&request, &ContextOptions::default(), None) {
        Ok(created) => {
            println!("{}", created.context.summary());
            Some(created.context)
        }
        Err(error) => {
            println!("no GPU: {error}");
            None
        }
    }
}

fn main() {
    let mut arguments = std::env::args().skip(1).peekable();
    let frames = arguments
        .peek()
        .and_then(|first| first.parse::<u32>().ok())
        .inspect(|_| drop(arguments.next()))
        .unwrap_or(60)
        .max(1);
    let filter = arguments.next().unwrap_or_default();
    let gpu = gpu();
    let counter = InstructionCounter::new();
    // Two pixels per cell, and the densities a picture of the view is drawn at.
    let sizes = [
        ("30x10 cells", Size::new(30, 10), [1, 2]),
        ("120x40 cells", Size::new(120, 40), [1, 2]),
        ("200x60 cells", Size::new(200, 60), [1, 2]),
        ("600k pixels", Size::new(200, 60), [5, 10]),
        ("1.5M pixels", Size::new(200, 60), [8, 16]),
    ];
    let one = NonZeroUsize::MIN;
    let eight = NonZeroUsize::new(8).unwrap_or(one);
    for boxes in BOXES {
        let world = World::new(boxes);
        for (name, cells, density) in sizes {
            for players in [1_u16, 2] {
                let cells = Size::new(cells.width / players, cells.height);
                let mut paths = vec![
                    (
                        "rasterizer",
                        Path::Rasterizer(Box::default(), Vec::new(), true),
                    ),
                    (
                        "rasterizer unprepared",
                        Path::Rasterizer(Box::default(), Vec::new(), false),
                    ),
                    ("recording", Path::Recording(Vec::new())),
                    (
                        "cpu 1",
                        Path::Recorded(Vec::new(), Box::new(CpuBackend::new().threads(one))),
                    ),
                    (
                        "cpu 8",
                        Path::Recorded(Vec::new(), Box::new(CpuBackend::new().threads(eight))),
                    ),
                ];
                if let Some(backend) = gpu.as_ref().and_then(|gpu| GpuBackend::new(gpu).ok()) {
                    paths.push(("gpu", Path::Recorded(Vec::new(), Box::new(backend))));
                }
                for (drawn_by, mut path) in paths {
                    let line = format!("boxes={boxes} {name} views={players} {drawn_by}");
                    if !line.contains(&filter) {
                        continue;
                    }
                    let warm = frames.div_ceil(3);
                    let mut times = Vec::new();
                    let mut instructions = 0;
                    let mut last = 0;
                    for frame in 0..warm + frames {
                        let views: Vec<View> = (0..u32::from(players))
                            .map(|player| World::view(player, frame, cells, density))
                            .collect();
                        let before = counter.as_ref().map_or(0, InstructionCounter::read);
                        let start = Instant::now();
                        let images = path.draw(&world, frame, &views);
                        if frame >= warm {
                            times.push(start.elapsed().as_secs_f64() * 1e3);
                            let now = counter.as_ref().map_or(0, InstructionCounter::read);
                            instructions += now.saturating_sub(before);
                        }
                        if frame + 1 == warm + frames {
                            last = digest(&images);
                        }
                    }
                    times.sort_by(f64::total_cmp);
                    let median = times[times.len() / 2];
                    let late = times[times.len() * 95 / 100];
                    let thousands = instructions / u64::from(frames) / 1_000;
                    println!(
                        "{line:<56} {median:8.2} ms  p95 {late:8.2} ms  {thousands:>7}k  {last:016x}"
                    );
                }
            }
        }
    }
}
