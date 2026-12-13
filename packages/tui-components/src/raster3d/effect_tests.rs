use bmux_color::Rgb;
use bmux_tui::geometry::Size;

use super::*;
use crate::world::{Camera, Vec3};

const CELLS: Size = Size::new(48, 16);
const WALL: Rgb = Rgb::new(120, 100, 80);
const SPARK: Rgb = Rgb::new(255, 220, 90);

fn camera() -> Camera {
    Camera::new(Vec3::new(0.0, 0.0, 10.0), Vec3::ZERO).clip(0.5, 200.0)
}

/// A wall facing the camera at `z`, wide enough to fill the view.
fn wall(z: f64) -> Mesh {
    Mesh::quad(
        [
            Vec3::new(-40.0, 40.0, z),
            Vec3::new(-40.0, -40.0, z),
            Vec3::new(40.0, -40.0, z),
            Vec3::new(40.0, 40.0, z),
        ],
        WALL,
    )
    .with_material(Material::DEFAULT.shading(Shading::Unlit))
}

fn covered(frame: &FrameBuffer, color: Rgb) -> Vec<(u16, u16)> {
    let size = frame.pixels();
    let mut out = Vec::new();
    for y in 0..size.height {
        for x in 0..size.width {
            if frame.pixel(x, y) == Some(color) {
                out.push((x, y));
            }
        }
    }
    out
}

#[test]
fn sprites_are_depth_tested_and_never_vanish() {
    let view = View::new(&camera(), CELLS, 2.0).expect("a view");
    let environment = Environment::DEFAULT;
    let mut frame = FrameBuffer::new();
    let mut raster = Rasterizer::new();
    raster.begin(&mut frame, &view, &environment);
    raster.draw(
        &mut frame,
        &view,
        &environment,
        &wall(0.0),
        &Instance::IDENTITY,
    );
    // In front of the wall: a square of pixels at the sprite's own depth.
    raster.draw_sprite(
        &mut frame,
        &view,
        &environment,
        &Sprite::new(Vec3::new(0.0, 0.0, 5.0), 1.0, SPARK).tagged(7),
    );
    let shown = covered(&frame, SPARK);
    assert!(shown.len() > 4, "{} pixels", shown.len());
    let (x0, y0) = shown[0];
    let (x1, y1) = shown[shown.len() - 1];
    assert_eq!(
        usize::from(x1 - x0 + 1) * usize::from(y1 - y0 + 1),
        shown.len(),
        "a filled rectangle"
    );
    for &(x, y) in &shown {
        let depth = frame.depth(x, y).expect("drawn");
        assert!((depth - 5.0).abs() < 1e-9, "depth {depth}");
        assert_eq!(frame.tag(x, y), Some(7));
    }
    // Behind the wall: hidden; behind the camera: nothing; far and tiny: one pixel.
    let before = frame.digest();
    raster.draw_sprite(
        &mut frame,
        &view,
        &environment,
        &Sprite::new(Vec3::new(2.0, 0.0, -5.0), 1.0, Rgb::WHITE),
    );
    raster.draw_sprite(
        &mut frame,
        &view,
        &environment,
        &Sprite::new(Vec3::new(0.0, 0.0, 20.0), 1.0, Rgb::WHITE),
    );
    assert_eq!(frame.digest(), before);
    let mut sky = FrameBuffer::new();
    raster.begin(&mut sky, &view, &environment);
    raster.draw_sprite(
        &mut sky,
        &view,
        &environment,
        &Sprite::new(Vec3::new(3.0, 1.0, -150.0), 0.01, SPARK),
    );
    assert_eq!(covered(&sky, SPARK).len(), 1);
    assert_eq!(raster.stats().pixels_written, 1);
}

#[test]
fn dithered_draws_keep_their_share_of_pixels() {
    let view = View::new(&camera(), CELLS, 2.0).expect("a view");
    let environment = Environment::DEFAULT;
    let mut raster = Rasterizer::new();
    let draw = |raster: &mut Rasterizer, coverage: f64| {
        let mut frame = FrameBuffer::new();
        raster.begin(&mut frame, &view, &environment);
        raster.draw_dithered(
            &mut frame,
            &view,
            &environment,
            &wall(0.0),
            &Instance::IDENTITY,
            coverage,
        );
        frame
    };
    let mut full = FrameBuffer::new();
    raster.begin(&mut full, &view, &environment);
    raster.draw(
        &mut full,
        &view,
        &environment,
        &wall(0.0),
        &Instance::IDENTITY,
    );
    assert_eq!(draw(&mut raster, 1.0).digest(), full.digest());
    let pixels = covered(&full, WALL).len();
    assert_eq!(pixels, 48 * 32, "the wall fills the view");
    assert_eq!(covered(&draw(&mut raster, 0.0), WALL).len(), 0);
    for (coverage, sixteenths) in [(0.25, 4), (0.5, 8), (0.8, 13)] {
        let frame = draw(&mut raster, coverage);
        let kept = covered(&frame, WALL);
        assert_eq!(kept.len(), pixels * sixteenths / 16, "coverage {coverage}");
        // Every kept pixel is the full draw's, colour and depth.
        for (x, y) in kept {
            assert_eq!(frame.depth(x, y), full.depth(x, y));
        }
    }
    // A sprite's coverage dithers the same way.
    let mut frame = FrameBuffer::new();
    raster.begin(&mut frame, &view, &environment);
    raster.draw_sprite(
        &mut frame,
        &view,
        &environment,
        &Sprite::new(Vec3::ZERO, 100.0, SPARK).coverage(0.5),
    );
    assert_eq!(covered(&frame, SPARK).len(), pixels / 2);
}

#[test]
fn point_lights_brighten_what_they_reach() {
    let camera = Camera::new(Vec3::new(0.0, 6.0, 20.0), Vec3::ZERO).clip(0.5, 200.0);
    let view = View::new(&camera, CELLS, 2.0).expect("a view");
    let environment = Environment {
        ambient: 0.2,
        ..Environment::DEFAULT
    };
    let ground = Mesh::quad(
        [
            Vec3::new(-60.0, 0.0, -60.0),
            Vec3::new(-60.0, 0.0, 60.0),
            Vec3::new(60.0, 0.0, 60.0),
            Vec3::new(60.0, 0.0, -60.0),
        ],
        Rgb::new(40, 40, 40),
    )
    .with_material(Material::DEFAULT.shading(Shading::Unlit));
    let lit = |lights: &[PointLight]| {
        let mut frame = FrameBuffer::new();
        let mut raster = Rasterizer::new();
        raster.begin(&mut frame, &view, &environment);
        raster.draw(
            &mut frame,
            &view,
            &environment,
            &ground,
            &Instance::IDENTITY,
        );
        raster.light(&mut frame, &view, &environment, lights);
        frame
    };
    let dark = lit(&[]);
    let lamp = PointLight::new(Vec3::new(0.0, 3.0, 0.0), Rgb::new(255, 200, 120), 8.0);
    let frame = lit(&[lamp]);
    assert_eq!(lit(&[lamp]).digest(), frame.digest(), "deterministic");
    let size = frame.pixels();
    let (mut brighter, mut same) = (0, 0);
    for y in 0..size.height {
        for x in 0..size.width {
            let (Some(before), Some(after)) = (dark.pixel(x, y), frame.pixel(x, y)) else {
                continue;
            };
            let Some(depth) = frame.depth(x, y) else {
                assert_eq!(before, after, "the sky is never lit");
                continue;
            };
            // Where the pixel lies on the ground, from its depth along its ray.
            let lens = view.lens();
            let right = (f64::from(x) + 0.5 - lens.cx) / lens.fx * depth;
            let up = -(f64::from(y) + 0.5 - lens.cy) / lens.fy * depth;
            let basis = lens.basis;
            let point = camera
                .eye
                .add_scaled(basis.right, right)
                .add_scaled(basis.up, up)
                .add_scaled(basis.forward, depth);
            let distance = (point - lamp.position).length();
            if distance < 7.0 {
                assert!(
                    after.r > before.r && after.r >= after.b,
                    "({x}, {y}) {after:?}"
                );
                brighter += 1;
            } else if distance > 8.0 + 1e-6 {
                assert_eq!(before, after, "({x}, {y}) beyond reach");
                same += 1;
            }
        }
    }
    assert!(brighter > 20 && same > 20, "{brighter} lit, {same} not");
    // A cone pointing away from the camera lights only the far side of the lamp.
    let spot = lamp.spot(Vec3::new(0.0, -1.0, -1.0), 0.3, 0.5);
    let frame = lit(&[spot]);
    let column = size.width / 2;
    let rows: Vec<u16> = (0..size.height)
        .filter(|&y| frame.pixel(column, y) != dark.pixel(column, y))
        .collect();
    assert_ne!(rows.len(), 0);
    let [_, lamp_row] = view.project(Vec3::new(0.0, 0.0, 0.0)).expect("in view");
    assert!(
        rows.iter().all(|&y| f64::from(y) < lamp_row),
        "only beyond the lamp's foot: {rows:?} vs {lamp_row}"
    );
}

#[test]
fn round_sprites_keep_the_pixels_inside_their_disc() {
    let view = View::new(&camera(), CELLS, 2.0).expect("a view");
    let environment = Environment::DEFAULT;
    let mut raster = Rasterizer::new();
    let draw = |raster: &mut Rasterizer, sprite: &Sprite| {
        let mut frame = FrameBuffer::new();
        raster.begin(&mut frame, &view, &environment);
        raster.draw_sprite(&mut frame, &view, &environment, sprite);
        covered(&frame, SPARK)
    };
    let center = Vec3::new(0.0, 0.0, 5.0);
    let square = draw(&mut raster, &Sprite::new(center, 2.0, SPARK));
    let disc = draw(&mut raster, &Sprite::new(center, 2.0, SPARK).round(true));
    assert!(disc.iter().all(|pixel| square.contains(pixel)));
    // About pi / 4 of the square: its corners are gone.
    let (squared, round) = (square.len(), disc.len());
    assert!(squared > 60, "{squared} pixels");
    assert!(
        round * 100 > squared * 70 && round * 100 < squared * 86,
        "{round} of {squared}"
    );
    for corner in [square[0], square[squared - 1]] {
        assert!(!disc.contains(&corner), "{corner:?}");
    }
    // Every kept pixel's centre lies within the disc's radius, in pixels.
    let [cx, cy] = view.project(center).expect("in view");
    let lens = view.lens();
    let [_, _, depth] = view.to_camera(center);
    let (rx, ry) = (lens.fx / depth, lens.fy / depth);
    for &(x, y) in &disc {
        let (dx, dy) = (
            (f64::from(x) + 0.5 - cx) / rx,
            (f64::from(y) + 0.5 - cy) / ry,
        );
        assert!(dx.mul_add(dx, dy * dy) <= 1.0 + 1e-9, "({x}, {y})");
    }
    // A disc smaller than a pixel stays a dot.
    let dot = draw(
        &mut raster,
        &Sprite::new(Vec3::new(3.0, 1.0, -150.0), 0.01, SPARK).round(true),
    );
    assert_eq!(dot.len(), 1);
}

#[test]
fn banded_lights_give_flat_rings() {
    let camera = Camera::new(Vec3::new(0.0, 6.0, 20.0), Vec3::ZERO).clip(0.5, 200.0);
    let view = View::new(&camera, CELLS, 2.0).expect("a view");
    let environment = Environment {
        ambient: 0.2,
        ..Environment::DEFAULT
    };
    let ground = Mesh::quad(
        [
            Vec3::new(-60.0, 0.0, -60.0),
            Vec3::new(-60.0, 0.0, 60.0),
            Vec3::new(60.0, 0.0, 60.0),
            Vec3::new(60.0, 0.0, -60.0),
        ],
        Rgb::new(40, 40, 40),
    )
    .with_material(Material::DEFAULT.shading(Shading::Unlit));
    // The distinct colours the light gives the ground, and how many pixels it brightens.
    let levels = |light: PointLight| {
        let mut frame = FrameBuffer::new();
        let mut raster = Rasterizer::new();
        raster.begin(&mut frame, &view, &environment);
        raster.draw(
            &mut frame,
            &view,
            &environment,
            &ground,
            &Instance::IDENTITY,
        );
        raster.light(&mut frame, &view, &environment, &[light]);
        let size = frame.pixels();
        let mut colors = std::collections::BTreeSet::new();
        let mut lit = 0;
        for y in 0..size.height {
            for x in 0..size.width {
                if let Some(color) = frame.pixel(x, y)
                    && frame.depth(x, y).is_some()
                    && color != Rgb::new(40, 40, 40)
                {
                    colors.insert((color.r, color.g, color.b));
                    lit += 1;
                }
            }
        }
        (colors.len(), lit)
    };
    let lamp = PointLight::new(Vec3::new(0.0, 3.0, 0.0), Rgb::new(255, 200, 120), 8.0);
    let (smooth, smooth_lit) = levels(lamp);
    assert!(smooth > 6, "a smooth falloff: {smooth} colours");
    for bands in [1, 3] {
        let (banded, lit) = levels(lamp.bands(bands));
        assert!(
            banded >= 1 && banded <= usize::try_from(bands).expect("small"),
            "{bands} bands: {banded} colours"
        );
        // Rounding drops the faintest edge of the pool and lights nothing beyond it.
        assert!(lit > 0 && lit <= smooth_lit, "{lit} vs {smooth_lit}");
    }
}

/// The pixel a point of the view falls in (it lies inside the view).
fn pixel_of([x, y]: [f64; 2]) -> (u16, u16) {
    // Inside the view: non-negative and below its size.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pixel = (x.floor() as u16, y.floor() as u16);
    pixel
}

/// A frame with a wall at `wall_at` (if any) and then `streak` drawn into it.
fn streak_frame(view: &View, streak: &Streak, wall_at: Option<f64>) -> FrameBuffer {
    let environment = Environment::DEFAULT;
    let mut frame = FrameBuffer::new();
    let mut raster = Rasterizer::new();
    raster.begin(&mut frame, view, &environment);
    if let Some(z) = wall_at {
        raster.draw(
            &mut frame,
            view,
            &environment,
            &wall(z),
            &Instance::IDENTITY,
        );
    }
    raster.draw_streak(&mut frame, view, &environment, streak);
    frame
}

#[test]
fn streaks_are_unbroken_strokes_depth_tested_along_their_length() {
    let view = View::new(&camera(), CELLS, 2.0).expect("a view");
    // A slanted streak receding from the camera, in front of the wall: one unbroken stroke
    // (every column between its ends has a pixel of it), each pixel at a depth between its
    // ends' and nearer than the wall, with its tag.
    let from = Vec3::new(-2.5, -1.0, 4.0);
    let to = Vec3::new(2.5, 1.5, 1.0);
    let streak = Streak::new(from, to, 0.0, SPARK).tagged(7);
    let frame = streak_frame(&view, &streak, Some(-5.0));
    assert_eq!(
        frame.digest(),
        streak_frame(&view, &streak, Some(-5.0)).digest(),
        "deterministic"
    );
    let pixels = covered(&frame, SPARK);
    let (tail_x, tail_y) = pixel_of(view.project(from).expect("in view"));
    let (head_x, head_y) = pixel_of(view.project(to).expect("in view"));
    assert!(tail_x > 2 && head_x + 2 < frame.pixels().width);
    for x in tail_x..=head_x {
        assert!(
            pixels.iter().any(|&(px, _)| px == x),
            "column {x} has a pixel"
        );
    }
    for &(x, y) in &pixels {
        let depth = frame.depth(x, y).expect("drawn");
        assert!(
            (6.0 - 1e-9..=9.0 + 1e-9).contains(&depth),
            "({x}, {y}) at {depth}"
        );
        assert_eq!(frame.tag(x, y), Some(7));
    }
    // Wider than a pixel when it is near enough, its colour going from tail to head.
    let wide = streak_frame(&view, &Streak::new(from, to, 1.2, SPARK).tail(WALL), None);
    let drawn = (0..wide.pixels().height)
        .flat_map(|y| (0..wide.pixels().width).map(move |x| (x, y)))
        .filter(|&(x, y)| wide.depth(x, y).is_some())
        .count();
    assert!(drawn > pixels.len() * 2, "{drawn} and {}", pixels.len());
    let head = wide.pixel(head_x, head_y).expect("a pixel");
    let tail = wide.pixel(tail_x, tail_y).expect("a pixel");
    assert!(
        head.r.abs_diff(SPARK.r) < 30 && tail.r.abs_diff(WALL.r) < 30,
        "{head:?} {tail:?}"
    );
}

#[test]
fn streaks_are_cut_at_the_planes_and_never_vanish() {
    let view = View::new(&camera(), CELLS, 2.0).expect("a view");
    // Behind the wall, nothing shows.
    let hidden = Streak::new(
        Vec3::new(-3.0, 0.0, -8.0),
        Vec3::new(3.0, 1.0, -9.0),
        0.2,
        SPARK,
    );
    assert_eq!(
        covered(&streak_frame(&view, &hidden, Some(-5.0)), SPARK),
        []
    );
    // Partly behind the camera: only what lies past the near plane is drawn.
    let through = Streak::new(
        Vec3::new(0.5, -0.5, 20.0),
        Vec3::new(0.5, -0.5, 0.0),
        0.05,
        SPARK,
    );
    let frame = streak_frame(&view, &through, None);
    let drawn = covered(&frame, SPARK);
    assert_ne!(drawn, []);
    for &(x, y) in &drawn {
        let depth = frame.depth(x, y).expect("drawn");
        assert!((0.5 - 1e-9..=10.0 + 1e-9).contains(&depth), "{depth}");
    }
    // Wholly behind the camera nothing; of no length far away a single pixel.
    let behind = Streak::new(
        Vec3::new(0.0, 0.0, 30.0),
        Vec3::new(1.0, 0.0, 40.0),
        1.0,
        SPARK,
    );
    assert_eq!(covered(&streak_frame(&view, &behind, None), SPARK), []);
    let dot = Streak::new(
        Vec3::new(0.0, 0.0, -150.0),
        Vec3::new(0.0, 0.0, -150.0),
        0.01,
        SPARK,
    );
    assert_eq!(covered(&streak_frame(&view, &dot, None), SPARK).len(), 1);
    // Non-finite ends draw nothing.
    let broken = Streak::new(Vec3::new(f64::NAN, 0.0, 0.0), Vec3::ZERO, 0.1, SPARK);
    assert_eq!(covered(&streak_frame(&view, &broken, None), SPARK), []);
}

#[test]
fn sprites_keep_their_least_size_far_away() {
    let view = View::new(&camera(), CELLS, 2.0).expect("a view");
    let environment = Environment::DEFAULT;
    let mut frame = FrameBuffer::new();
    let mut raster = Rasterizer::new();
    raster.begin(&mut frame, &view, &environment);
    let far = Sprite::new(Vec3::new(0.0, 0.0, -150.0), 0.05, SPARK).at_least(3.0);
    raster.draw_sprite(&mut frame, &view, &environment, &far);
    // Three pixels across: the pixels whose centres lie within one and a half of its centre.
    let count = covered(&frame, SPARK).len();
    assert!([9, 12, 16].contains(&count), "{count}");
}

/// A small seeded generator for the scenes below.
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        f64::from(u32::try_from(self.0 >> 40).unwrap_or(0)) / f64::from(1_u32 << 24)
    }

    fn range(&mut self, low: f64, high: f64) -> f64 {
        self.next().mul_add(high - low, low)
    }

    fn color(&mut self, low: f64) -> Rgb {
        let mut channel = || {
            // Within 0..=255.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let byte = self.range(low, 255.0) as u8;
            byte
        };
        Rgb::new(channel(), channel(), channel())
    }
}

#[test]
fn binned_lights_match_every_light_on_every_pixel() {
    // Random streets of boxes on a ground, lit by random lamps and cones (some reaching
    // behind the camera, some huge, some tiny, some banded), at several densities: the tiled
    // path gives exactly the buffer of every light visiting every pixel of its rectangle.
    let mut random = Seeded(0x004C_4947_4854);
    let mut lit_somewhere = 0;
    for scene in 0..24 {
        let eye = Vec3::new(random.range(-4.0, 4.0), random.range(1.0, 8.0), 24.0);
        let target = Vec3::new(random.range(-6.0, 6.0), 0.0, random.range(-20.0, 0.0));
        let camera = Camera::new(eye, target).clip(0.5, 300.0);
        let density = [[1, 2], [3, 5], [8, 16]][scene % 3];
        let view = View::with_density(&camera, Size::new(40, 14), 2.0, density).expect("a view");
        let environment = Environment {
            ambient: random.range(0.0, 0.4),
            ..Environment::DEFAULT
        };
        let mut frame = FrameBuffer::new();
        let mut raster = Rasterizer::new();
        raster.begin(&mut frame, &view, &environment);
        let ground = Mesh::quad(
            [
                Vec3::new(-80.0, 0.0, -120.0),
                Vec3::new(-80.0, 0.0, 40.0),
                Vec3::new(80.0, 0.0, 40.0),
                Vec3::new(80.0, 0.0, -120.0),
            ],
            Rgb::new(50, 52, 60),
        );
        raster.draw(
            &mut frame,
            &view,
            &environment,
            &ground,
            &Instance::IDENTITY,
        );
        for _ in 0..12 {
            let size = Vec3::new(
                random.range(1.0, 8.0),
                random.range(1.0, 14.0),
                random.range(1.0, 8.0),
            );
            let at = Vec3::new(random.range(-30.0, 30.0), 0.0, random.range(-90.0, 20.0));
            let block = Mesh::cuboid(at, at + size, random.color(30.0));
            raster.draw(&mut frame, &view, &environment, &block, &Instance::IDENTITY);
        }
        let lights: Vec<PointLight> = (0..30)
            .map(|k| {
                let position = Vec3::new(
                    random.range(-30.0, 30.0),
                    random.range(0.2, 9.0),
                    random.range(-100.0, 30.0),
                );
                let radius = [0.3, 4.0, 14.0, 30.0, 120.0][k % 5] * random.range(0.6, 1.4);
                let mut light = PointLight::new(position, random.color(80.0), radius)
                    .intensity(random.range(0.1, 1.5))
                    .bands([0, 40, 5, 3][k % 4]);
                if k % 3 == 0 {
                    let direction = Vec3::new(
                        random.range(-1.0, 1.0),
                        random.range(-1.0, 0.2),
                        random.range(-1.0, 1.0),
                    );
                    let inner = random.range(0.05, 0.7);
                    light = light.spot(direction, inner, inner + random.range(0.0, 0.6));
                }
                light
            })
            .collect();
        let unlit = frame.clone();
        let mut naive = frame.clone();
        super::effects::light_naive(&mut naive, &view, &environment, &lights);
        raster.light(&mut frame, &view, &environment, &lights);
        assert!(frame == naive, "scene {scene}");
        lit_somewhere += usize::from(frame != unlit);
    }
    assert!(lit_somewhere > 20, "{lit_somewhere} scenes lit");
}
