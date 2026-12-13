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
