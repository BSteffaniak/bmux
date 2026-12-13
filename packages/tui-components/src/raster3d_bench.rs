//! Solid 3D benchmark: what a frame of a city-sized scene costs through `raster3d`, in time and
//! in heap allocations. Ignored by default:
//!
//! ```text
//! cargo test --release -p bmux_tui_components --features all --lib \
//!     raster3d_bench::raster3d_metrics -- --ignored --nocapture
//! ```
//!
//! The scene: 150 buildings (one unit cuboid instanced with a scale and a tint each, 12
//! triangles), 600 ground tiles (one quad instanced, 2 triangles) and 12 cars (one mesh of two
//! cuboids and four 8-sided wheels, 152 triangles): 4,824 triangles. The camera drives down a
//! street, a little further every frame, at 200 x 60 cells (200 x 120 pixels) in linear fog.
//! Static instances are submitted through a [`UniformGrid`] query out to the fog's end; the
//! cars are drawn directly (culled by their spheres).
//!
//! A third scenario, `every-instance`, submits all 750 static instances without the grid (each
//! still culled by its sphere), to show the cost the grid saves.
//!
//! A frame is the render (begin, query, draw, finish) and the paint of the buffer into a reused
//! cell buffer, true colour (`default`) or the dithered xterm palette (`quantized`). The report
//! gives the median and fastest time of each part, the allocations per frame of each, the
//! triangles and pixels drawn, and a digest of the last buffer. The `frame` time it prints is
//! the median render plus the median paint, not the median of whole frames.

use std::time::{Duration, Instant};

use bmux_color::Rgb;
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::PaintCx;

use crate::raster3d::{
    Environment, Fog, FrameBuffer, Instance, Mesh, PaintOptions, Palette, RasterStats, Rasterizer,
    Transform, UniformGrid, View,
};
use crate::world::{Camera, Vec3};

const COLS: u16 = 200;
const ROWS: u16 = 60;
const AREA: Rect = Rect::new(0, 0, COLS, ROWS);
const WARMUP: usize = 8;
const FRAMES: usize = 120;
/// Blocks along `x` and `z`.
const BLOCKS: (i32, i32) = (15, 10);
const BLOCK: f64 = 16.0;
const CARS: i32 = 12;

/// The city: meshes and static instances, built once.
struct City {
    cube: Mesh,
    tile: Mesh,
    car: Mesh,
    /// `(is a building, instance)`, indexed by grid id.
    statics: Vec<(bool, Instance)>,
    grid: UniformGrid,
}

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

    fn unit(&mut self) -> f64 {
        #[allow(clippy::cast_precision_loss)] // 53 bits, exact.
        let unit = (self.next() >> 11) as f64 / (1_u64 << 53) as f64;
        unit
    }
}

fn car_mesh() -> Mesh {
    let mut car = Mesh::new();
    car.push_cuboid(
        Vec3::new(-0.9, 0.35, -2.0),
        Vec3::new(0.9, 1.0, 2.0),
        [Rgb::WHITE; 6],
    );
    car.push_cuboid(
        Vec3::new(-0.8, 1.0, -0.9),
        Vec3::new(0.8, 1.5, 1.0),
        [Rgb::new(60, 70, 90); 6],
    );
    let wheel = Mesh::cylinder(Vec3::new(0.0, -0.2, 0.0), 0.4, 0.4, 8, Rgb::new(30, 30, 30));
    for (x, z) in [(-0.95, -1.3), (0.95, -1.3), (-0.95, 1.3), (0.95, 1.3)] {
        // Turned on its side: the axle along x.
        let transform = Transform::at(Vec3::new(x, 0.4, z))
            .rotated(0.0, 0.0, std::f64::consts::FRAC_PI_2)
            .affine();
        car.append(&wheel, &transform);
    }
    car
}

impl City {
    fn new() -> Self {
        let cube = Mesh::cuboid(
            Vec3::new(-0.5, 0.0, -0.5),
            Vec3::new(0.5, 1.0, 0.5),
            Rgb::WHITE,
        );
        let tile = Mesh::quad(
            [
                Vec3::new(0.0, 0.0, 0.0),
                Vec3::new(8.0, 0.0, 0.0),
                Vec3::new(8.0, 0.0, -8.0),
                Vec3::new(0.0, 0.0, -8.0),
            ],
            Rgb::WHITE,
        );
        let mut random = Seeded(42);
        let mut statics = Vec::new();
        let tints = [
            Rgb::new(180, 160, 130),
            Rgb::new(130, 150, 180),
            Rgb::new(190, 120, 100),
            Rgb::new(150, 170, 130),
            Rgb::new(200, 200, 190),
        ];
        for bx in 0..BLOCKS.0 {
            for bz in 0..BLOCKS.1 {
                let x = f64::from(bx).mul_add(BLOCK, BLOCK / 2.0);
                let z = -f64::from(bz).mul_add(BLOCK, BLOCK / 2.0);
                let height = random.unit().mul_add(30.0, 6.0);
                let width = random.unit().mul_add(3.0, 8.0);
                #[allow(clippy::cast_possible_truncation)] // < 5.
                let tint = tints[(random.next() % 5) as usize];
                statics.push((
                    true,
                    Instance::new(
                        Transform::at(Vec3::new(x, 0.0, z))
                            .scaled(Vec3::new(width, height, width))
                            .affine(),
                    )
                    .tinted(tint),
                ));
            }
        }
        // Ground: 30 x 20 tiles of 8 units; roads where a tile lies on a block's edge.
        for tx in 0..30_i32 {
            for tz in 0..20_i32 {
                let road = tx % 2 == 0 || tz % 2 == 0;
                let tint = if road {
                    Rgb::new(62, 64, 72)
                } else {
                    Rgb::new(120, 150, 110)
                };
                statics.push((
                    false,
                    Instance::new(
                        Transform::at(Vec3::new(
                            f64::from(tx).mul_add(8.0, -4.0),
                            0.0,
                            -f64::from(tz).mul_add(8.0, -4.0),
                        ))
                        .affine(),
                    )
                    .tinted(tint),
                ));
            }
        }
        let cube_sphere = cube.bounding_sphere().expect("bounds");
        let tile_sphere = tile.bounding_sphere().expect("bounds");
        let grid = UniformGrid::build(
            BLOCK,
            statics
                .iter()
                .enumerate()
                .map(|(id, (building, instance))| {
                    let (center, radius) = if *building { cube_sphere } else { tile_sphere };
                    (
                        u32::try_from(id).expect("few"),
                        instance.transform.apply(center),
                        radius * instance.transform.stretch(),
                    )
                }),
        );
        Self {
            cube,
            tile,
            car: car_mesh(),
            statics,
            grid,
        }
    }
}

struct Bench {
    city: City,
    frame: FrameBuffer,
    raster: Rasterizer,
    visible: Vec<u32>,
    cells: Buffer,
    environment: Environment,
    options: PaintOptions,
    /// Submit statics through the grid (true) or every one of them (false).
    bucketed: bool,
    tick: u32,
}

impl Bench {
    fn new(palette: Palette) -> Self {
        Self {
            city: City::new(),
            frame: FrameBuffer::new(),
            raster: Rasterizer::new(),
            visible: Vec::new(),
            cells: Buffer::empty(AREA),
            environment: Environment {
                fog: Fog::Linear {
                    start: 40.0,
                    end: 140.0,
                },
                ..Environment::DEFAULT
            },
            options: PaintOptions { palette },
            bucketed: true,
            tick: 0,
        }
    }

    fn camera(&self) -> Camera {
        // Down the street at x = 64, toward −z, a little further each frame (looping).
        let travel = f64::from(self.tick % 240) * 0.25;
        let eye = Vec3::new(64.0, 3.0, 10.0 - travel);
        Camera::new(eye, eye + Vec3::new(0.15, -0.12, -1.0)).clip(0.2, 400.0)
    }

    fn cars(tick: u32) -> impl Iterator<Item = Instance> {
        (0..CARS).map(move |index| {
            let lane = if index % 2 == 0 { -2.0 } else { 2.0 };
            let z = -f64::from(index).mul_add(12.0, f64::from(tick % 200) * 0.1);
            Instance::new(
                Transform::at(Vec3::new(64.0 + lane, 0.0, z))
                    .yawed(if index % 2 == 0 {
                        0.0
                    } else {
                        std::f64::consts::PI
                    })
                    .affine(),
            )
            .tinted(
                [
                    Rgb::new(220, 60, 60),
                    Rgb::new(60, 120, 230),
                    Rgb::new(240, 200, 60),
                ][usize::try_from(index % 3).expect("small")],
            )
        })
    }

    /// Render the scene into the pixel buffer.
    fn render(&mut self) -> RasterStats {
        let camera = self.camera();
        let view = View::new(&camera, Size::new(COLS, ROWS), 2.0).expect("a view");
        let environment = self.environment;
        self.raster.begin(&mut self.frame, &view, &environment);
        if self.bucketed {
            self.city.grid.query(&view, 140.0, &mut self.visible);
        } else {
            self.visible.clear();
            self.visible
                .extend((0..self.city.statics.len()).map(|id| u32::try_from(id).expect("few")));
        }
        for &id in &self.visible {
            let (building, instance) = self.city.statics[usize::try_from(id).expect("an id")];
            let mesh = if building {
                &self.city.cube
            } else {
                &self.city.tile
            };
            self.raster
                .draw(&mut self.frame, &view, &environment, mesh, &instance);
        }
        for instance in Self::cars(self.tick) {
            self.raster.draw(
                &mut self.frame,
                &view,
                &environment,
                &self.city.car,
                &instance,
            );
        }
        self.raster.finish(&mut self.frame, &environment);
        self.tick += 1;
        self.raster.stats()
    }

    /// Paint the pixel buffer into the cell buffer.
    fn paint(&mut self) {
        self.cells.reset(AREA);
        let mut frame = Frame::new(&mut self.cells);
        self.frame
            .paint(&mut PaintCx::new(&mut frame), 0, 0, &self.options);
    }
}

struct Measured {
    render: (Duration, Duration),
    paint: (Duration, Duration),
    render_allocations: u64,
    paint_allocations: u64,
    paint_bytes: u64,
    stats: RasterStats,
    digest: u64,
}

fn median_and_best(mut times: Vec<Duration>) -> (Duration, Duration) {
    times.sort_unstable();
    (times[times.len() / 2], times[0])
}

fn measure(palette: Palette, bucketed: bool) -> Measured {
    let mut bench = Bench::new(palette);
    bench.bucketed = bucketed;
    for _ in 0..WARMUP {
        bench.render();
        bench.paint();
    }
    let mut render_times = Vec::with_capacity(FRAMES);
    let mut paint_times = Vec::with_capacity(FRAMES);
    let mut render_cost = bmux_bench::allocations::Allocations::default();
    let mut paint_cost = bmux_bench::allocations::Allocations::default();
    let mut stats = RasterStats::default();
    for _ in 0..FRAMES {
        let started = Instant::now();
        let (frame_stats, cost) = bmux_bench::allocations::measure(|| bench.render());
        render_times.push(started.elapsed());
        render_cost += cost;
        stats = frame_stats;
        let started = Instant::now();
        let ((), cost) = bmux_bench::allocations::measure(|| bench.paint());
        paint_times.push(started.elapsed());
        paint_cost += cost;
    }
    let frames = u64::try_from(FRAMES).unwrap_or(1);
    Measured {
        render: median_and_best(render_times),
        paint: median_and_best(paint_times),
        render_allocations: render_cost.count / frames,
        paint_allocations: paint_cost.count / frames,
        paint_bytes: paint_cost.bytes / frames,
        stats,
        digest: bench.frame.digest(),
    }
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn raster3d_metrics() {
    let city = City::new();
    let triangles = 150 * city.cube.triangles().len()
        + 600 * city.tile.triangles().len()
        + 12 * city.car.triangles().len();
    println!("raster3d: {triangles} triangles in the scene, {COLS}x{ROWS} cells");
    for (name, palette, bucketed) in [
        ("default", Palette::TrueColor, true),
        ("quantized", Palette::Xterm256 { dither: true }, true),
        ("every-instance", Palette::TrueColor, false),
    ] {
        let m = measure(palette, bucketed);
        let ms = |duration: Duration| duration.as_secs_f64() * 1e3;
        println!(
            "raster3d/{name}: render median {:.3} ms (best {:.3}), paint median {:.3} ms (best \
             {:.3}), frame {:.3} ms; allocations per frame: render {}, paint {} ({} bytes); last \
             frame: {} instances drawn, {} culled, {} triangles rasterized, {} clipped, {} \
             pixels written; digest {:016x}",
            ms(m.render.0),
            ms(m.render.1),
            ms(m.paint.0),
            ms(m.paint.1),
            ms(m.render.0) + ms(m.paint.0),
            m.render_allocations,
            m.paint_allocations,
            m.paint_bytes,
            m.stats.instances_drawn,
            m.stats.instances_culled,
            m.stats.triangles_rasterized,
            m.stats.triangles_clipped,
            m.stats.pixels_written,
            m.digest,
        );
    }
}

#[test]
fn steady_state_frames_allocate_nothing() {
    let mut bench = Bench::new(Palette::TrueColor);
    for _ in 0..3 {
        bench.render();
        bench.paint();
    }
    if !bmux_bench::allocations::installed() {
        return;
    }
    for _ in 0..5 {
        let (stats, cost) = bmux_bench::allocations::measure(|| bench.render());
        assert_eq!(cost.count, 0, "render {cost:?}");
        assert!(
            stats.pixels_written > 0 && stats.instances_drawn > 0,
            "{stats:?}"
        );
        let ((), cost) = bmux_bench::allocations::measure(|| bench.paint());
        assert_eq!(cost.count, 0, "paint {cost:?}");
    }
    // The quantized, dithered paint allocates nothing either.
    let mut quantized = Bench::new(Palette::Xterm256 { dither: true });
    quantized.render();
    quantized.paint();
    for _ in 0..3 {
        quantized.render();
        let ((), cost) = bmux_bench::allocations::measure(|| quantized.paint());
        assert_eq!(cost.count, 0, "quantized paint {cost:?}");
    }
    // The same frames every run.
    let mut again = Bench::new(Palette::TrueColor);
    for _ in 0..8 {
        again.render();
    }
    assert_eq!(again.frame.digest(), bench.frame.digest());
}
