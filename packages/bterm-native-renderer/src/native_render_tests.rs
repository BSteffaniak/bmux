//! The whole renderer on a real adapter without a window: native picture draws, their
//! layering with images, damage after them, texture reuse, and the cells-only path.
//!
//! A machine without a GPU runs them on a software adapter (Mesa's lavapipe on Linux, WARP
//! on Windows): a missing adapter fails them, so they never pass by not running.
//! Where none can be installed, `cargo nextest run --profile no-gpu` leaves them out.
use super::*;
use bmux_gpu::policy::GraphicsApi;
use bmux_tui::{
    damage::Damage,
    geometry::{Point, Rect},
    image::{
        ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat,
        ImagePlacement,
    },
    native_picture::{NativePicture, PictureCapabilities},
    paint::{LocalRect, PaintCx},
    picture::{Picture, PictureRecording},
    presentation::PresentationState,
    projection::{Projection, Quad},
    style::{Color, Style},
    text::Line,
};

const CARD: Rect = Rect::new(0, 0, 12, 5);

pub(super) fn renderer() -> NativeRenderer {
    switchy_async::owned::block_on(NativeRenderer::offscreen(RendererOptions {
        size: PhysicalSize {
            width: 480,
            height: 360,
        },
        ..RendererOptions::default()
    }))
    .unwrap_or_else(|error| no_adapter(&error))
}

/// Fail for the missing adapter.
pub(crate) fn no_adapter(error: &dyn std::fmt::Display) -> ! {
    panic!(
        "no GPU adapter ({error}): install a software one (Mesa lavapipe: \
         mesa-vulkan-drivers, or `eval \"$(scripts/headless-window.sh env)\"`); \
         `cargo nextest run --profile no-gpu` leaves these tests out"
    )
}

/// A renderer whose device is gone fails every frame, saying why, and never panics.
#[test]
fn a_lost_device_fails_frames_and_resizes_quietly() {
    let mut renderer = renderer();
    let prepared = PresentationState::new(area(&renderer))
        .prepare(Damage::Full, |_| {})
        .unwrap();
    renderer.present(&prepared).unwrap();
    renderer.context().abandon("it hangs");
    renderer.resize(PhysicalSize {
        width: 320,
        height: 200,
    });
    for _ in 0..2 {
        let error = renderer.present(&prepared).unwrap_err().to_string();
        assert!(error.contains("it hangs"), "{error}");
    }
}

/// With telemetry the third frame knows how long the GPU took for the first; without it the
/// GPU is asked nothing.
#[test]
fn telemetry_reports_gpu_times_of_an_earlier_frame() {
    let mut renderer = renderer();
    let area = area(&renderer);
    let mut state = PresentationState::new(area);
    let mut frame = |renderer: &mut NativeRenderer, text: &str| {
        let prepared = state.prepare(Damage::Full, |cx| {
            cx.fill(LocalRect::terminal(area), text, Style::new());
        });
        state
            .present_prepared(prepared, |prepared, _| renderer.present(prepared))
            .unwrap()
            .unwrap()
            .telemetry
    };
    assert!(frame(&mut renderer, "a").is_none());
    assert!(!renderer.times_the_gpu());
    renderer.set_telemetry_enabled(true);
    let samples: Vec<FrameTelemetry> = ["b", "c", "d", "e", "f", "g", "h", "i"]
        .into_iter()
        .map(|text| frame(&mut renderer, text).unwrap())
        .collect();
    let can = renderer.context().granted().timestamps;
    assert_eq!(renderer.times_the_gpu(), can);
    let timed: Vec<bool> = samples.iter().map(|sample| sample.gpu_timed == 1).collect();
    if can && renderer.context().info().api == GraphicsApi::Metal {
        // Copied back once the frame is done: up to two frames later than elsewhere.
        let first = timed.iter().position(|timed| *timed);
        assert!(matches!(first, Some(2..=4)), "{timed:?}");
    } else {
        assert_eq!(timed, [false, false, can, can, can, can, can, can]);
    }
    for (sample, timed) in samples.iter().zip(timed) {
        assert!(sample.gpu_scene_ns + sample.gpu_composite_ns <= sample.gpu_frame_ns);
        assert_eq!(sample.gpu_frame_ns > 0, timed, "{sample:?}");
    }
    renderer.set_telemetry_enabled(false);
    assert!(frame(&mut renderer, "j").is_none());
    assert!(!renderer.times_the_gpu());
}

pub(super) fn area(renderer: &NativeRenderer) -> Rect {
    let [cw, ch] = renderer.cell_size();
    Rect::new(0, 0, (480.0 / cw) as u16, (360.0 / ch) as u16)
}

fn card() -> Picture {
    PictureRecording::new(CARD)
        .record(|cx| {
            cx.fill(
                LocalRect::new(0, 0, 12, 5),
                " ",
                Style::new().bg(Color::Blue),
            );
            cx.write_line(LocalRect::new(1, 1, 10, 1), &Line::from("native card"));
            cx.write_line(LocalRect::new(1, 3, 10, 1), &Line::from("0123456789"));
        })
        .unwrap()
}

fn perspective(dx: f64) -> Projection {
    Projection::quad_to_quad(
        Quad::from_cell_rect(CARD),
        Quad {
            corners: [
                [6.0 + dx, 2.0],
                [34.0 + dx, 3.0],
                [36.0 + dx, 14.0],
                [3.0 + dx, 12.0],
            ],
        },
    )
    .unwrap()
}

fn image(key: &'static str, destination: Rect) -> ImageContribution {
    ImageContribution::Present(ImagePlacement {
        key: ImageKey::new(key),
        payload: ImagePayload::Pixels {
            bytes: [255, 0, 255, 255].repeat(4).into(),
            width: 2,
            height: 2,
            format: ImagePixelFormat::Rgba8,
        },
        destination,
        allocation: None,
        clip: destination,
        fit: ImageFit::Stretch,
        lifecycle: ImageLifecycle::Frame,
        z: 0,
    })
}

pub(super) fn prepare(
    area: Rect,
    capabilities: PictureCapabilities,
    paint: impl FnOnce(&mut PaintCx<'_, '_>),
) -> std::sync::Arc<PreparedPresentation> {
    let mut state = PresentationState::new(area);
    state.set_picture_capabilities(capabilities);
    std::sync::Arc::new(
        state
            .prepare(Damage::Full, |cx| {
                cx.fill(LocalRect::terminal(area), "·", Style::new().fg(Color::Red));
                paint(cx);
            })
            .unwrap(),
    )
}

pub(super) fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
    let at = ((y * 480 + x) * 4) as usize;
    [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
}

/// The centre pixel of a cell the draw shows at, well inside the picture.
fn shown_centre(renderer: &NativeRenderer, draw: &NativePicture) -> (u32, u32) {
    let [cw, ch] = renderer.cell_size();
    let visible = draw.visible();
    let centre = Point::new(
        visible.x + visible.width / 2,
        visible.y + visible.height / 2,
    );
    assert!(draw.shows(centre));
    (
        ((f32::from(centre.x) + 0.5) * cw) as u32,
        ((f32::from(centre.y) + 0.5) * ch) as u32,
    )
}

/// A native draw shows over its fallback cells inside its visible cells and changes nothing
/// else; incremental output after it equals a full rebuild; returning to the cell frame
/// repaints exactly what the draw covered.
#[test]
fn native_draws_replace_their_fallback_and_damage_what_they_covered() {
    let mut renderer = renderer();
    renderer.set_telemetry_enabled(true);
    let area = area(&renderer);
    let draw_card = |cx: &mut PaintCx<'_, '_>| {
        cx.draw_picture_projected(&card(), &perspective(0.0))
            .unwrap();
    };
    let cells = prepare(area, PictureCapabilities::CELLS_ONLY, draw_card);
    let native = prepare(area, crate::PICTURE_CAPABILITIES, draw_card);
    assert!(cells.native_pictures().is_empty());
    let [draw] = native.native_pictures() else {
        panic!("one native draw");
    };
    // The cells are the same either way: they hold the fallback.
    assert_eq!(cells.buffer(), native.buffer());
    let report = renderer.present_shared(cells.clone()).unwrap();
    // A cells-only frame takes the unchanged path: one atlas draw, no picture work.
    assert_eq!(renderer.segment_count(), 0);
    assert_eq!(report.telemetry.unwrap().native_picture_draws, 0);
    let cell_pixels = renderer.readback().unwrap();
    let report = renderer.present_shared(native.clone()).unwrap();
    let telemetry = report.telemetry.unwrap();
    assert_eq!(telemetry.native_picture_draws, 1);
    assert_eq!(telemetry.native_texture_renders, 1);
    assert!(renderer.segment_count() > 1);
    let native_pixels = renderer.readback().unwrap();
    let [cw, ch] = renderer.cell_size();
    let visible = draw.visible();
    let (left, top) = (f32::from(visible.x) * cw, f32::from(visible.y) * ch);
    let (right, bottom) = (
        f32::from(visible.right()) * cw,
        f32::from(visible.bottom()) * ch,
    );
    let mut changed = 0;
    for y in 0..360 {
        for x in 0..480 {
            let (a, b) = (pixel(&cell_pixels, x, y), pixel(&native_pixels, x, y));
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            if px < left || px > right || py < top || py > bottom {
                assert_eq!(a, b, "pixel {x},{y} outside the draw changed");
            } else if a != b {
                changed += 1;
            }
        }
    }
    assert!(changed > 1000, "{changed} pixels drawn natively");
    renderer.verify_retained_output(&native).unwrap();
    // Back to cells: the frame after native draws repaints what they covered.
    renderer.present_shared(cells.clone()).unwrap();
    assert_eq!(renderer.readback().unwrap(), cell_pixels);
    renderer.verify_retained_output(&cells).unwrap();
}

/// A pan changes only the mapping: the texture is reused, the old and new visible cells are
/// repainted, and the output equals a full rebuild.
#[test]
fn panning_reuses_the_texture_and_repaints_both_positions() {
    let mut renderer = renderer();
    renderer.set_telemetry_enabled(true);
    let area = area(&renderer);
    let picture = card();
    let at = |dx: f64| {
        let picture = picture.clone();
        prepare(area, crate::PICTURE_CAPABILITIES, move |cx| {
            cx.draw_picture_projected(&picture, &perspective(dx))
                .unwrap();
        })
    };
    renderer.present_shared(at(0.0)).unwrap();
    let panned = at(5.0);
    let report = renderer.present_shared(panned.clone()).unwrap();
    let telemetry = report.telemetry.unwrap();
    assert_eq!(telemetry.native_texture_renders, 0);
    assert_eq!(telemetry.native_texture_reuses, 1);
    assert!(telemetry.repaint_pixels < 480 * 360);
    renderer.verify_retained_output(&panned).unwrap();
}

/// An image contributed after the draw shows above it; one contributed before it is below.
#[test]
fn images_layer_by_the_draw_boundary() {
    let mut renderer = renderer();
    let area = area(&renderer);
    let probe = prepare(area, crate::PICTURE_CAPABILITIES, |cx| {
        cx.draw_picture_projected(&card(), &perspective(0.0))
            .unwrap();
    });
    let (x, y) = shown_centre(&renderer, &probe.native_pictures()[0]);
    let [cw, ch] = renderer.cell_size();
    let cell = Rect::new((x as f32 / cw) as u16, (y as f32 / ch) as u16, 1, 1);
    let magenta = [255, 0, 255, 255];
    let above = prepare(area, crate::PICTURE_CAPABILITIES, |cx| {
        cx.draw_picture_projected(&card(), &perspective(0.0))
            .unwrap();
        cx.push_image(image("above", cell));
    });
    renderer.present_shared(above.clone()).unwrap();
    assert_eq!(pixel(&renderer.readback().unwrap(), x, y), magenta);
    renderer.verify_retained_output(&above).unwrap();
    let below = prepare(area, crate::PICTURE_CAPABILITIES, |cx| {
        cx.push_image(image("below", cell));
        cx.draw_picture_projected(&card(), &perspective(0.0))
            .unwrap();
    });
    assert!(below.native_pictures()[0].shows(Point::new(cell.x, cell.y)));
    renderer.present_shared(below.clone()).unwrap();
    assert_ne!(pixel(&renderer.readback().unwrap(), x, y), magenta);
    renderer.verify_retained_output(&below).unwrap();
}

/// A label painted over the draw hides it at the label's cells: they show the cells.
#[test]
fn cells_painted_over_the_draw_hide_it() {
    let mut renderer = renderer();
    let area = area(&renderer);
    let probe = prepare(area, crate::PICTURE_CAPABILITIES, |cx| {
        cx.draw_picture_projected(&card(), &perspective(0.0))
            .unwrap();
    });
    let (x, y) = shown_centre(&renderer, &probe.native_pictures()[0]);
    let [cw, ch] = renderer.cell_size();
    let cell = Point::new((x as f32 / cw) as u16, (y as f32 / ch) as u16);
    let label = |capabilities| {
        prepare(area, capabilities, |cx| {
            cx.draw_picture_projected(&card(), &perspective(0.0))
                .unwrap();
            cx.fill(
                LocalRect::new(i32::from(cell.x), i64::from(cell.y), 1, 1),
                "#",
                Style::new().fg(Color::White).bg(Color::Rgb(0, 128, 0)),
            );
        })
    };
    let native = label(crate::PICTURE_CAPABILITIES);
    assert!(!native.native_pictures()[0].shows(cell));
    renderer
        .present_shared(label(PictureCapabilities::CELLS_ONLY))
        .unwrap();
    let cells = renderer.readback().unwrap();
    renderer.present_shared(native.clone()).unwrap();
    let drawn = renderer.readback().unwrap();
    // The label's cell is the cell grid's in both.
    let (left, top) = (
        (f32::from(cell.x) * cw).ceil() as u32,
        (f32::from(cell.y) * ch).ceil() as u32,
    );
    for py in top..top + ch as u32 - 1 {
        for px in left..left + cw as u32 - 1 {
            assert_eq!(pixel(&cells, px, py), pixel(&drawn, px, py), "{px},{py}");
        }
    }
    renderer.verify_retained_output(&native).unwrap();
}

/// Along a rotated draw's edges the picture is clipped at pixel precision: a pixel well
/// outside the picture shows exactly what the frame shows without the draw (no staircase of
/// fallback cells beside it), and a pixel well inside shows the card (no cell the picture
/// covers in part is left to the background). Only the antialiased band within a fraction of
/// a cell of the edge is blended.
#[test]
fn rotated_edges_show_the_picture_and_what_lies_under_it() {
    let mut renderer = renderer();
    // Over the default background, and over a backdrop of coloured glyphs on a coloured
    // background, so the cells under the edges reach the GPU glyph and colour alike.
    let backdrops: [fn(&mut PaintCx<'_, '_>, Rect); 2] = [
        |_, _| {},
        |cx, area| {
            cx.fill(
                LocalRect::terminal(area),
                "#",
                Style::new().fg(Color::Yellow).bg(Color::Red),
            );
        },
    ];
    for backdrop in backdrops {
        rotated_edges_over(&mut renderer, backdrop);
    }
}

fn rotated_edges_over(renderer: &mut NativeRenderer, backdrop: fn(&mut PaintCx<'_, '_>, Rect)) {
    let area = area(renderer);
    let rotated = Projection::rotate(0.35).unwrap().offset_by(12, 3);
    let native = prepare(area, crate::PICTURE_CAPABILITIES, |cx| {
        backdrop(cx, area);
        cx.draw_picture_projected(&card(), &rotated).unwrap();
    });
    let [draw] = native.native_pictures() else {
        panic!("one native draw");
    };
    assert!(
        !draw.underlays().is_empty(),
        "the rotated edges have underlays"
    );
    let background = prepare(area, crate::PICTURE_CAPABILITIES, |cx| backdrop(cx, area));
    renderer.present_shared(background).unwrap();
    let under = renderer.readback().unwrap();
    renderer.present_shared(native.clone()).unwrap();
    let drawn = renderer.readback().unwrap();
    renderer.verify_retained_output(&native).unwrap();
    let [cw, ch] = renderer.cell_size();
    let visible = draw.visible();
    // Points this far from the edge (in local cells) are clear of the antialiased band.
    let margin = 0.3;
    let (mut outside_in_edge_cells, mut inside_in_edge_cells) = (0, 0);
    for y in (f32::from(visible.y) * ch) as u32..(f32::from(visible.bottom()) * ch) as u32 {
        for x in (f32::from(visible.x) * cw) as u32..(f32::from(visible.right()) * cw) as u32 {
            let centre = [
                (f64::from(x) + 0.5) / f64::from(cw),
                (f64::from(y) + 0.5) / f64::from(ch),
            ];
            let [lx, ly] = draw.mapping().local_point(centre).unwrap();
            let cell = Point::new(centre[0] as u16, centre[1] as u16);
            let edge_cell = draw.underlays().iter().any(|run| run.contains(cell))
                || (draw.shows(cell) && {
                    let corners =
                        [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]].map(|[dx, dy]| {
                            draw.mapping()
                                .local_point([f64::from(cell.x) + dx, f64::from(cell.y) + dy])
                                .is_some_and(|[u, v]| {
                                    (0.0..=12.0).contains(&u) && (0.0..=5.0).contains(&v)
                                })
                        });
                    corners.iter().any(|c| *c) && !corners.iter().all(|c| *c)
                });
            let outside = lx < -margin || ly < -margin || lx > 12.0 + margin || ly > 5.0 + margin;
            let inside = lx > margin && ly > margin && lx < 12.0 - margin && ly < 5.0 - margin;
            if outside {
                assert_eq!(
                    pixel(&drawn, x, y),
                    pixel(&under, x, y),
                    "pixel {x},{y} outside the picture (local {lx},{ly}) shows the frame under it"
                );
                outside_in_edge_cells += usize::from(edge_cell);
            } else if inside {
                // The card's background is blue: its text is light, on blue.
                let [r, g, b, _] = pixel(&drawn, x, y);
                assert!(
                    b > r && b > g || (r > 128 && g > 128 && b > 128),
                    "pixel {x},{y} inside the picture (local {lx},{ly}) shows the card: {r},{g},{b}"
                );
                inside_in_edge_cells += usize::from(edge_cell);
            }
        }
    }
    assert!(
        outside_in_edge_cells > 500 && inside_in_edge_cells > 500,
        "{outside_in_edge_cells} outside and {inside_in_edge_cells} inside pixels in edge cells"
    );
}

/// A picture shrunk onto whole cells covers their pixels to the last: nothing of what lies
/// under it shows at its edges, wherever they fall between two pixels.
#[test]
fn a_picture_on_cell_borders_covers_its_cells() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let area = area(&renderer);
    let blue = PictureRecording::new(Rect::new(0, 0, 12, 6))
        .record(|cx| {
            let whole = LocalRect::new(0, 0, 12, 6);
            cx.fill(whole, " ", Style::new().bg(Color::Blue));
        })
        .unwrap();
    let [cw, ch] = renderer.cell_size();
    for row in 0..8_u8 {
        let half = [0.5, 0.0, 5.0, 0.0, 0.5, f64::from(row), 0.0, 0.0, 1.0];
        let half = Projection::from_matrix(half).unwrap();
        let native = prepare(area, crate::PICTURE_CAPABILITIES, |cx| {
            let red = Style::new().bg(Color::Red);
            cx.fill(LocalRect::terminal(area), " ", red);
            cx.draw_picture_projected(&blue, &half).unwrap();
        });
        assert_eq!(native.native_pictures().len(), 1);
        renderer.present_shared(native).unwrap();
        let drawn = renderer.readback().unwrap();
        let grid = Grid::window([cw, ch]);
        let (left, right) = (grid.left(5.0) as u32, grid.left(11.0) as u32);
        let top = f32::from(row);
        let (top, bottom) = (grid.top(top) as u32, grid.top(top + 3.0) as u32);
        let inside = pixel(&drawn, left + 9, top + 9);
        // As good as the same: filtering rounds.
        let same = |x: u32, y: u32| {
            let near = |(one, other): (u8, u8)| one.abs_diff(other) <= 2;
            let seen = pixel(&drawn, x, y);
            let same = seen.into_iter().zip(inside).all(near);
            assert!(same, "row {row}: {seen:?}, not {inside:?} at {x},{y}");
        };
        for x in left..right {
            same(x, top);
            same(x, bottom - 1);
        }
        for y in top..bottom {
            same(left, y);
            same(right - 1, y);
        }
        assert_ne!(pixel(&drawn, right, top), inside);
    }
}

/// Picture textures are mipmapped: a card of one-cell stripes shrunk to a sixteenth shows a
/// mid grey (its stripes averaged), not scattered texels of either colour.
#[test]
fn minified_pictures_are_filtered_through_their_mips() {
    let mut renderer = renderer();
    let area = area(&renderer);
    let (columns, rows) = (96_u16, 32_u16);
    let striped = PictureRecording::new(Rect::new(0, 0, columns, rows))
        .record(|cx| {
            for column in 0..columns {
                let style = if column % 2 == 0 {
                    Style::new().bg(Color::Rgb(255, 255, 255))
                } else {
                    Style::new().bg(Color::Rgb(0, 0, 0))
                };
                cx.fill(LocalRect::new(i32::from(column), 0, 1, rows), " ", style);
            }
        })
        .unwrap();
    let scale = 1.0 / 16.0;
    let small = prepare(area, crate::PICTURE_CAPABILITIES, |cx| {
        cx.draw_picture_projected(&striped, &Projection::scale(scale).unwrap().offset_by(4, 4))
            .unwrap();
    });
    let [draw] = small.native_pictures() else {
        panic!("one native draw");
    };
    renderer.present_shared(small.clone()).unwrap();
    let drawn = renderer.readback().unwrap();
    // Every pixel well inside the shrunk card is a grey: the stripes averaged in linear light
    // (each screen pixel spans 16 texels of stripes 9.6 texels wide: 40% to 60% white, sRGB
    // 170 to 203). Sampled without mips, the pixels were black or white.
    let [cw, ch] = renderer.cell_size();
    let (left, top) = (4.0 * cw, 4.0 * ch);
    let (width, height) = (
        f32::from(columns) * scale as f32 * cw,
        f32::from(rows) * scale as f32 * ch,
    );
    let mut checked = 0;
    for y in (top + 2.0) as u32..(top + height - 2.0) as u32 {
        for x in (left + 2.0) as u32..(left + width - 2.0) as u32 {
            let cell = Point::new((x as f32 / cw) as u16, (y as f32 / ch) as u16);
            if !draw.shows(cell) {
                continue;
            }
            let [r, g, b, _] = pixel(&drawn, x, y);
            assert!(
                (150..=220).contains(&r) && (150..=220).contains(&g) && (150..=220).contains(&b),
                "pixel {x},{y} is {r},{g},{b}: the stripes are filtered, not aliased"
            );
            checked += 1;
        }
    }
    assert!(checked > 50, "{checked}");
}

/// A raster3d view drawn at the window's pixel density and staged as an image over its
/// half-block cells (`FrameBuffer::image`, as the city racer does on pixel presenters) is
/// drawn from a texture of its own at its own resolution: every frame pixel inside it lies
/// within the texels around the points it samples (linear filtering), single cells show more
/// than the two colours a half block can, and the next frame's view (another payload of the
/// same size) rewrites the same texture, which is released once no frame has drawn it for a
/// while.
#[test]
fn large_images_show_a_view_at_pixel_resolution() {
    use bmux_color::Rgb;
    use bmux_tui_components::raster3d::{
        Environment, FrameBuffer, Instance, Mesh, PaintOptions, Rasterizer, Transform, View,
    };
    use bmux_tui_components::world::{Camera, Vec3};

    const WIDTH: u32 = 1280;
    let mut renderer = switchy_async::owned::block_on(NativeRenderer::offscreen(RendererOptions {
        size: PhysicalSize {
            width: WIDTH,
            height: 800,
        },
        ..RendererOptions::default()
    }))
    .unwrap_or_else(|error| no_adapter(&error));
    let pixel = |pixels: &[u8], x: u32, y: u32| {
        let at = ((y * WIDTH + x) * 4) as usize;
        [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
    };
    let [cw, ch] = renderer.cell_size();
    let area = Rect::new(0, 0, (1280.0 / cw) as u16, (800.0 / ch) as u16);
    let view_cells = Rect::new(2, 1, area.width - 4, area.height - 2);
    let density = [cw.round() as u16, ch.round() as u16];
    let scene = [
        (
            Mesh::cuboid(
                Vec3::new(-1.0, 0.0, -1.0),
                Vec3::new(1.0, 2.0, 1.0),
                Rgb::new(200, 80, 60),
            ),
            Vec3::new(0.0, 0.0, 0.0),
        ),
        (
            Mesh::cylinder(Vec3::ZERO, 0.6, 3.0, 24, Rgb::new(70, 150, 220)),
            Vec3::new(2.5, 0.0, -1.0),
        ),
        (
            Mesh::cuboid(
                Vec3::new(-8.0, -0.1, -8.0),
                Vec3::new(8.0, 0.0, 8.0),
                Rgb::new(90, 120, 70),
            ),
            Vec3::ZERO,
        ),
    ];
    let render = |eye: Vec3, cells: bool| {
        let camera = Camera::new(eye, Vec3::new(0.5, 1.0, 0.0));
        let view = if cells {
            View::new(&camera, view_cells.size(), 2.0)
        } else {
            View::with_density(&camera, view_cells.size(), 2.0, density)
        }
        .unwrap();
        let environment = Environment::DEFAULT;
        let mut frame = FrameBuffer::new();
        let mut raster = Rasterizer::new();
        raster.begin(&mut frame, &view, &environment);
        for (mesh, at) in &scene {
            raster.draw(
                &mut frame,
                &view,
                &environment,
                mesh,
                &Instance::new(Transform::at(*at).affine()),
            );
        }
        raster.finish(&mut frame, &environment);
        frame
    };
    let mut check = |eye: Vec3| {
        let cells = render(eye, true);
        let pixels = render(eye, false);
        let payload = pixels.image_payload();
        let prepared = prepare(area, PictureCapabilities::CELLS_ONLY, |cx| {
            cells.paint(
                cx,
                i32::from(view_cells.x),
                i64::from(view_cells.y),
                &PaintOptions::default(),
            );
            cx.push_image(FrameBuffer::image(
                ImageKey::new("view"),
                payload.clone(),
                view_cells,
            ));
        });
        renderer.present_shared(prepared).unwrap();
        let drawn = renderer.readback().unwrap();
        let size = pixels.pixels();
        let (left, top) = (f32::from(view_cells.x) * cw, f32::from(view_cells.y) * ch);
        let (width, height) = (
            f32::from(view_cells.width) * cw,
            f32::from(view_cells.height) * ch,
        );
        let (sx, sy) = (
            f32::from(size.width) / width,
            f32::from(size.height) / height,
        );
        let mut checked = 0;
        for y in (top + 1.0) as u32..(top + height - 1.0) as u32 {
            for x in (left + 1.0) as u32..(left + width - 1.0) as u32 {
                // The texel position the pixel centre samples, and the texels around it.
                let u = (x as f32 + 0.5 - left) * sx - 0.5;
                let v = (y as f32 + 0.5 - top) * sy - 0.5;
                let texel = |tx: f32, ty: f32| {
                    let tx = (tx.max(0.0) as u16).min(size.width - 1);
                    let ty = (ty.max(0.0) as u16).min(size.height - 1);
                    pixels.pixel(tx, ty).unwrap()
                };
                // The filter is anisotropic: a driver may take two samples, a quarter of the
                // pixel's size to each side.
                let near = |at: f32, texels: f32| {
                    let first = (at - texels / 4.0).floor() as i32;
                    first..=(at + texels / 4.0).ceil() as i32
                };
                let around: Vec<Rgb> = near(v, sy)
                    .flat_map(|ty| near(u, sx).map(move |tx| (tx, ty)))
                    .map(|(tx, ty)| texel(tx as f32, ty as f32))
                    .collect();
                let [r, g, b, _] = pixel(&drawn, x, y);
                for (value, channel) in [(r, 0), (g, 1), (b, 2)] {
                    let of = |color: Rgb| [color.r, color.g, color.b][channel];
                    let low = around.iter().map(|&c| of(c)).min().unwrap();
                    let high = around.iter().map(|&c| of(c)).max().unwrap();
                    assert!(
                        value + 2 >= low && value <= high.saturating_add(2),
                        "pixel {x},{y}: {value} outside {low}..={high} (channel {channel})"
                    );
                }
                checked += 1;
            }
        }
        assert!(checked > 1000, "{checked}");
        // Detail finer than a cell: some cell shows more than two colours.
        let busiest = (0..view_cells.height)
            .flat_map(|row| (0..view_cells.width).map(move |column| (column, row)))
            .map(|(column, row)| {
                let mut colours = std::collections::BTreeSet::new();
                let x0 = left + f32::from(column) * cw;
                let y0 = top + f32::from(row) * ch;
                for y in (y0 + 1.0) as u32..(y0 + ch - 1.0) as u32 {
                    for x in (x0 + 1.0) as u32..(x0 + cw - 1.0) as u32 {
                        colours.insert(pixel(&drawn, x, y));
                    }
                }
                colours.len()
            })
            .max()
            .unwrap();
        assert!(busiest > 4, "{busiest}");
        assert_eq!(renderer.gpu.image_texture_count(), 1);
    };
    check(Vec3::new(5.0, 4.0, 7.0));
    check(Vec3::new(4.0, 3.5, 7.5));
    // Its texture stays while it shows, however long nothing is drawn, and costs no wakeup.
    let long_after = std::time::Instant::now() + crate::gpu::IDLE_TEXTURE_LIFE * 10;
    assert_eq!(renderer.release_idle(long_after), None);
    assert_eq!(renderer.gpu.image_texture_count(), 1);
    // Once the view stops showing, it is given back after a while, however few frames are
    // drawn, and not before.
    for _ in 0..100 {
        let prepared = prepare(area, PictureCapabilities::CELLS_ONLY, |_| {});
        renderer.present_shared(prepared).unwrap();
    }
    let gone = std::time::Instant::now();
    let due = renderer.release_idle(gone).unwrap();
    assert!(due <= gone + crate::gpu::IDLE_TEXTURE_LIFE);
    assert_eq!(renderer.gpu.image_texture_count(), 1);
    assert_eq!(renderer.release_idle(due), None);
    assert_eq!(renderer.gpu.image_texture_count(), 0);
}

/// A scaled output shows the frame already drawn, larger or smaller, without drawing any of
/// it again; new typography shows it texel for pixel once more.
#[test]
fn output_scale_stretches_the_frame_without_drawing_it() {
    let mut renderer = renderer();
    renderer.set_telemetry_enabled(true);
    let area = area(&renderer);
    let frame = prepare(area, PictureCapabilities::default(), |cx| {
        cx.fill(
            LocalRect::new(0, 0, 10, 4),
            " ",
            Style::new().bg(Color::Rgb(0, 200, 0)),
        );
    });
    let green = [0, 200, 0, 255];
    let edge = |renderer: &NativeRenderer| {
        let pixels = renderer.gpu.output_readback().unwrap();
        (0..480)
            .take_while(|x| pixel(&pixels, *x, 5) == green)
            .count() as f32
    };
    renderer.present_shared(frame.clone()).unwrap();
    assert_eq!(
        renderer.gpu.output_readback().unwrap(),
        renderer.readback().unwrap()
    );
    let natural = edge(&renderer);
    let cell = renderer.cell_size();
    for scale in [1.5, 0.5] {
        renderer.set_output_scale(scale);
        assert_eq!(renderer.shown_cell_size(), cell.map(|side| side * scale));
        assert_eq!(renderer.cell_size(), cell);
        // The same output at another scale is not up to date: it is presented, undrawn.
        let before = renderer.presented_frames();
        let telemetry = renderer
            .present_shared(frame.clone())
            .unwrap()
            .telemetry
            .unwrap();
        assert_eq!((telemetry.damage_regions, telemetry.quad_count), (0, 0));
        assert_eq!(renderer.presented_frames(), before + 1);
        renderer.present_shared(frame.clone()).unwrap();
        assert_eq!(
            renderer.presented_frames(),
            before + 1,
            "nothing changed since"
        );
        assert!((edge(&renderer) - natural * scale).abs() <= 2.0);
    }
    // Past the composition's edge, its background.
    let corner = pixel(&renderer.gpu.output_readback().unwrap(), 479, 359);
    assert_eq!(corner, [0x1a, 0x1a, 0x1a, 255]);
    renderer.set_output_scale(f32::NAN);
    assert_eq!(renderer.output_scale(), 0.5);
    renderer
        .set_typography(RendererTypography {
            font_size: 20.0,
            ..RendererTypography::default()
        })
        .unwrap();
    assert_eq!(renderer.output_scale(), 1.0);
}

/// An unchanged frame is not drawn or presented again; an exposure shows it again.
#[test]
fn unchanged_output_is_presented_only_for_an_exposure() {
    let mut renderer = renderer();
    let area = area(&renderer);
    let frame = prepare(area, PictureCapabilities::default(), |_| {});
    assert!(renderer.present_shared(frame.clone()).unwrap().drawn);
    assert_eq!(renderer.presented_frames(), 1);
    let before = renderer.readback().unwrap();
    assert!(!renderer.present_shared(frame.clone()).unwrap().drawn);
    assert_eq!(renderer.presented_frames(), 1, "nothing changed");
    assert!(renderer.present_exposure(frame.clone()).unwrap().drawn);
    assert_eq!(renderer.presented_frames(), 2, "an exposure presents again");
    assert_eq!(renderer.readback().unwrap(), before);
    renderer.verify_retained_output(&frame).unwrap();
}

/// The window is told of the frames that go to it and of no others: a notice without a frame
/// would have a Wayland window wait for an answer that never comes.
#[test]
fn the_window_is_told_only_of_frames_that_are_presented() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut renderer = renderer();
    let told = std::sync::Arc::new(AtomicUsize::new(0));
    let count = told.clone();
    renderer.set_before_present(move || {
        count.fetch_add(1, Ordering::Relaxed);
    });
    let area = area(&renderer);
    let still = prepare(area, PictureCapabilities::default(), |_| {});
    // Equal content in a snapshot of its own, as a program that repaints everything sends it.
    let again = prepare(area, PictureCapabilities::default(), |_| {});
    let changed = prepare(area, PictureCapabilities::default(), |cx| {
        cx.fill(
            LocalRect::new(0, 0, 3, 1),
            " ",
            Style::new().bg(Color::Rgb(0, 200, 0)),
        );
    });
    for (frame, expected) in [
        (&still, 1),
        (&still, 1),
        (&again, 1),
        (&changed, 2),
        (&changed, 2),
    ] {
        renderer.present_shared(frame.clone()).unwrap();
        assert_eq!(told.load(Ordering::Relaxed), expected);
        assert_eq!(renderer.presented_frames(), expected as u64);
    }
    assert_eq!(
        pixel(&renderer.readback().unwrap(), 2, 2),
        [0, 200, 0, 255],
        "the change is drawn"
    );
    renderer.present_exposure(changed).unwrap();
    assert_eq!(told.load(Ordering::Relaxed), 3, "an exposure is a frame");
}

/// Consecutive frames draw from alternating instance buffers, so each waits only for the frame
/// two back: the previous frame's submission is still tracked (not waited for) while the
/// next is encoded, and every frame draws exactly what a full rebuild would.
#[test]
fn consecutive_frames_alternate_instance_buffers() {
    let mut renderer = renderer();
    let area = area(&renderer);
    let frame = |label: &'static str| {
        prepare(area, PictureCapabilities::CELLS_ONLY, move |cx| {
            cx.write_line(LocalRect::new(0, 0, area.width, 1), &Line::from(label));
        })
    };
    assert_eq!(renderer.gpu.instance_slots_in_use(), (0, [false, false]));
    renderer.present_shared(frame("first")).unwrap();
    assert_eq!(renderer.gpu.instance_slots_in_use(), (1, [true, false]));
    renderer.present_shared(frame("second")).unwrap();
    // The first frame's work was not waited for by the second.
    assert_eq!(renderer.gpu.instance_slots_in_use(), (0, [true, true]));
    let third = frame("third");
    renderer.present_shared(third.clone()).unwrap();
    assert_eq!(renderer.gpu.instance_slots_in_use(), (1, [true, true]));
    renderer.verify_retained_output(&third).unwrap();
}

/// An image that cannot be decoded shows a placeholder instead of failing the frame, and
/// everything around it still draws.
#[test]
fn malformed_images_show_a_placeholder_and_the_frame_still_draws() {
    let mut renderer = renderer();
    let area = area(&renderer);
    let destination = Rect::new(2, 2, 4, 2);
    let frame = prepare(area, PictureCapabilities::default(), |cx| {
        cx.push_image(ImageContribution::Present(ImagePlacement {
            key: ImageKey::new("broken"),
            payload: ImagePayload::Png {
                bytes: b"not a png".to_vec().into(),
                width: 2,
                height: 2,
            },
            destination,
            allocation: None,
            clip: destination,
            fit: ImageFit::Stretch,
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        }));
    });
    assert_eq!(frame.image_scene().placements().count(), 1);
    let [cw, ch] = renderer.cell_size();
    let (x, y) = ((3.5 * cw) as u32, (2.5 * ch) as u32);
    renderer
        .present_shared(prepare(area, PictureCapabilities::default(), |_| {}))
        .unwrap();
    let without = pixel(&renderer.readback().unwrap(), x, y);
    renderer.present_shared(frame).unwrap();
    let with = pixel(&renderer.readback().unwrap(), x, y);
    assert_ne!(with, without, "the placeholder shows where the image would");
}

/// A frame of blank cells with the cursor at (2, 1) drawn in `style`.
fn cursor_frame(
    area: Rect,
    style: bmux_tui::frame::CursorStyle,
) -> std::sync::Arc<PreparedPresentation> {
    let state = PresentationState::new(area);
    std::sync::Arc::new(
        state
            .prepare(Damage::Full, |cx| {
                cx.fill(LocalRect::terminal(area), " ", Style::new());
                cx.set_cursor(Point::new(2, 1), true);
                cx.set_cursor_style(style);
            })
            .unwrap(),
    )
}

/// The cursor cell's pixels: its centre, its bottom row's centre, and its left column's centre.
fn cursor_probes(renderer: &NativeRenderer, pixels: &[u8]) -> ([u8; 4], [u8; 4], [u8; 4]) {
    let [cw, ch] = renderer.cell_size();
    let (x, y) = (2.0 * cw, ch);
    let at = |dx: f32, dy: f32| pixel(pixels, (x + dx) as u32, (y + dy) as u32);
    (
        at(cw / 2.0, ch / 2.0),
        at(cw / 2.0, ch - 1.0),
        at(0.5, ch / 2.0),
    )
}

/// Programs' cursor shapes are drawn as asked, in the palette's colors: a filled block, a line
/// under the cell, a bar at its left; hollow in an unfocused window; hidden in a blink's off
/// phase; the configured default where the program leaves it.
#[test]
fn cursor_shapes_focus_and_blinking_are_drawn() {
    use bmux_tui::frame::{CursorShape, CursorStyle};
    let mut renderer = renderer();
    let area = area(&renderer);
    let palette = crate::palette::TerminalPalette {
        foreground: [200, 200, 200],
        background: [10, 20, 30],
        cursor: Some([0, 255, 0]),
        ..crate::palette::TerminalPalette::default()
    };
    renderer.set_palette(palette);
    let background = [10, 20, 30, 255];
    let green = [0, 255, 0, 255];
    let style = |shape| CursorStyle {
        shape,
        blinking: false,
        color: None,
    };
    let probe = |renderer: &mut NativeRenderer, frame| {
        renderer.present_shared(frame).unwrap();
        cursor_probes(renderer, &renderer.readback().unwrap())
    };
    assert_eq!(
        probe(&mut renderer, cursor_frame(area, style(CursorShape::Block))),
        (green, green, green),
        "block"
    );
    assert_eq!(
        probe(
            &mut renderer,
            cursor_frame(area, style(CursorShape::Underline))
        ),
        (background, green, background),
        "underline"
    );
    assert_eq!(
        probe(&mut renderer, cursor_frame(area, style(CursorShape::Bar))),
        (background, background, green),
        "bar"
    );
    // The program's own color (OSC 12) wins over the palette's.
    let red = CursorStyle {
        color: Some([255, 0, 0]),
        ..style(CursorShape::Block)
    };
    assert_eq!(
        probe(&mut renderer, cursor_frame(area, red)).0,
        [255, 0, 0, 255]
    );
    // Left to the terminal: the configured default shape.
    renderer.set_cursor_options(crate::palette::CursorOptions {
        shape: crate::palette::DefaultCursorShape::Bar,
        blinking: false,
    });
    let default = cursor_frame(area, CursorStyle::DEFAULT);
    assert_eq!(
        probe(&mut renderer, default.clone()),
        (background, background, green)
    );
    // Unfocused: a hollow box, repainted by an exposure without a new frame.
    renderer.set_cursor_options(crate::palette::CursorOptions::default());
    renderer
        .present_shared(cursor_frame(area, style(CursorShape::Block)))
        .unwrap();
    renderer.set_focused(false);
    let blocked = cursor_frame(area, style(CursorShape::Block));
    renderer.present_exposure(blocked.clone()).unwrap();
    let (centre, bottom, left) = cursor_probes(&renderer, &renderer.readback().unwrap());
    assert_eq!((centre, bottom, left), (background, green, green), "hollow");
    renderer.set_focused(true);
    // Blinking: hidden in the off phase, only while focused.
    let blinking = cursor_frame(
        area,
        CursorStyle {
            blinking: true,
            ..style(CursorShape::Block)
        },
    );
    renderer.present_shared(blinking.clone()).unwrap();
    assert!(renderer.cursor_blinks(&blinking));
    // The same without a renderer, and by the options where the program leaves it to them.
    let steady = crate::palette::CursorOptions::default();
    let blinks = crate::palette::CursorOptions {
        blinking: true,
        ..steady
    };
    assert!(steady.blinks(&blinking, true) && !steady.blinks(&blinking, false));
    assert!(
        !blinks.blinks(&blocked, true),
        "the program asked for steady"
    );
    assert!(blinks.blinks(&default, true) && !steady.blinks(&default, true));
    renderer.set_cursor_blink_on(false);
    renderer.present_exposure(blinking.clone()).unwrap();
    assert_eq!(
        cursor_probes(&renderer, &renderer.readback().unwrap()).0,
        background
    );
    renderer.set_cursor_blink_on(true);
    renderer.present_exposure(blinking.clone()).unwrap();
    assert_eq!(
        cursor_probes(&renderer, &renderer.readback().unwrap()).0,
        green
    );
    renderer.set_focused(false);
    assert!(
        !renderer.cursor_blinks(&blinking),
        "an unfocused cursor is steady"
    );
}

/// Default-colored cells and the window's edge are drawn in the palette's background, and the
/// visual bell lays its color over everything until it ends.
#[test]
fn the_palette_background_and_the_visual_bell_are_drawn() {
    let mut renderer = renderer();
    let area = area(&renderer);
    renderer.set_palette(crate::palette::TerminalPalette {
        background: [40, 0, 80],
        ..crate::palette::TerminalPalette::default()
    });
    let state = PresentationState::new(area);
    let blank = std::sync::Arc::new(
        state
            .prepare(Damage::Full, |cx| {
                cx.fill(LocalRect::terminal(area), " ", Style::new());
            })
            .unwrap(),
    );
    renderer.present_shared(blank.clone()).unwrap();
    let pixels = renderer.readback().unwrap();
    assert_eq!(pixel(&pixels, 5, 5), [40, 0, 80, 255]);
    // Past the last whole cell, the edge is the background too.
    assert_eq!(pixel(&pixels, 479, 359), [40, 0, 80, 255]);
    renderer.set_flash(Some([255, 255, 255, 128]));
    renderer.present_exposure(blank.clone()).unwrap();
    let flashed = pixel(&renderer.readback().unwrap(), 5, 5);
    assert!(flashed[0] > 100 && flashed[1] > 100, "flashed: {flashed:?}");
    renderer.set_flash(None);
    renderer.present_exposure(blank).unwrap();
    assert_eq!(pixel(&renderer.readback().unwrap(), 5, 5), [40, 0, 80, 255]);
}

/// A frame's text, uncached glyphs and all, equals a full rebuild after every kind of change.
fn check(
    renderer: &mut NativeRenderer,
    frame: &std::sync::Arc<PreparedPresentation>,
) -> FrameTelemetry {
    renderer.set_telemetry_enabled(true);
    let telemetry = renderer
        .present_shared(frame.clone())
        .unwrap()
        .telemetry
        .unwrap();
    renderer.verify_retained_output(frame).unwrap();
    telemetry
}

/// Lines that make rows differ in every way a row can: plain, coloured, wide, underlined,
/// struck through, box drawing, blocks and powerline.
fn sample_line(index: usize) -> Line {
    let text = format!("{index:04} The quick brown fox, jumps over 0123456789 lazy dogs again");
    match index % 8 {
        0 => Line::raw(text).patch_style(Style::new().fg(Color::Green)),
        1 => Line::raw(format!("{index:04} \u{754c}\u{9762} wide \u{754c} text")),
        2 => Line::raw(text).patch_style(
            Style::new()
                .add_modifier(Modifier::UNDERLINE)
                .fg(Color::Cyan),
        ),
        3 => Line::raw(format!(
            "{index:04} \u{2502}\u{2500}\u{253c}\u{256d} \u{2588}\u{2584}\u{2592} \u{e0b0}"
        )),
        4 => Line::raw(text).patch_style(
            Style::new()
                .add_modifier(Modifier::CROSSED_OUT)
                .bg(Color::Blue),
        ),
        _ => Line::raw(text),
    }
}

/// Scrolling output moves the rows already drawn and draws only the new one, exactly as a full
/// rebuild would, at whole and fractional cell heights and with the cursor and images in the
/// way.
#[test]
fn scrolling_moves_rows_and_draws_only_new_ones() {
    let mut whole_heights = 0;
    // The last pair makes cells a whole number of pixels tall.
    for (scale, font_size) in [(1.0, 16.0), (1.25, 16.0), (1.5, 16.0), (1.0, 25.0)] {
        let mut renderer = renderer();
        let typography = RendererTypography {
            font_size,
            ..RendererTypography::default()
        };
        renderer
            .set_typography_and_scale(typography, scale)
            .unwrap();
        let area = area(&renderer);
        let last = usize::from(area.height) - 1;
        let write = |cx: &mut PaintCx<'_, '_>, row: usize, index: usize| {
            let at = LocalRect::new(0, row as i64, area.width, 1);
            cx.fill(at, " ", Style::default());
            cx.write_line(at, &sample_line(index));
        };
        let mut state = PresentationState::new(area);
        let height = renderer.cell_size()[1];
        let whole = (height - height.round()).abs() < 1e-3;
        whole_heights += u32::from(whole);
        let mut present = |state: &mut PresentationState,
                           prepared: Option<PreparedPresentation>| {
            let prepared = prepared.unwrap();
            let shown = std::sync::Arc::new(prepared.clone());
            state
                .present_prepared(Some(prepared), |_, _| Ok::<_, RenderError>(()))
                .unwrap();
            check(&mut renderer, &shown)
        };
        let first = state.prepare(Damage::Full, |cx| {
            (0..=last).for_each(|row| write(cx, row, row));
            cx.set_cursor(Point::new(3, 4), true);
        });
        present(&mut state, first);
        for step in 1..=9 {
            let next = state.prepare_over(|cx| {
                cx.move_cells(LocalRect::terminal(area), 1);
                write(cx, last, last + step);
                // Still, then moving with the text, then moving across it.
                let row = if step < 4 { 4 } else { 4 + step as u16 % 3 };
                cx.set_cursor(Point::new(3, row), true);
                if step > 5 {
                    cx.push_image(image("over", Rect::new(5, 6, 4, 2)));
                }
            });
            let telemetry = present(&mut state, next);
            // Rows as tall where they land as they were move; at a fractional cell height the
            // others, a pixel taller or shorter there, are drawn.
            let window = 480 * 360;
            let (moved, drawn) = (telemetry.moved_pixels, telemetry.repaint_pixels);
            let least = if whole { window / 2 } else { window / 6 };
            assert!(
                moved > least && drawn < window - least,
                "scale {scale} step {step}: {moved} moved, {drawn} drawn"
            );
        }
    }
    assert!(whole_heights > 0);
}

/// The cursor's shape, blinking and focus, the visual bell and the palette change while the
/// output scrolls under a cursor on narrow and wide cells: what is moved and what is drawn
/// still add up to a full rebuild.
#[test]
fn scrolling_with_a_changing_cursor_matches_a_full_rebuild() {
    use bmux_tui::frame::{CursorShape, CursorStyle};
    let palettes = [[10, 20, 30], [250, 240, 230]].map(|background| TerminalPalette {
        background,
        cursor: Some([0, 255, 0]),
        cursor_text: Some([90, 0, 90]),
        ..TerminalPalette::default()
    });
    let shapes = [CursorShape::Block, CursorShape::Underline, CursorShape::Bar];
    for scale in [1.0, 1.25] {
        let mut renderer = renderer();
        renderer
            .set_typography_and_scale(RendererTypography::default(), scale)
            .unwrap();
        renderer.set_palette(palettes[0]);
        let area = area(&renderer);
        let last = usize::from(area.height) - 1;
        let write = |cx: &mut PaintCx<'_, '_>, row: usize, index: usize| {
            let at = LocalRect::new(0, row as i64, area.width, 1);
            cx.fill(at, " ", Style::default());
            cx.write_line(at, &sample_line(index));
        };
        let mut state = PresentationState::new(area);
        let first = state
            .prepare(Damage::Full, |cx| {
                (0..=last).for_each(|row| write(cx, row, row));
            })
            .unwrap();
        let shown = std::sync::Arc::new(first.clone());
        state
            .present_prepared(Some(first), |_, _| Ok::<_, RenderError>(()))
            .unwrap();
        check(&mut renderer, &shown);
        let mut moved = 0;
        for step in 1..=48_usize {
            let next = state
                .prepare_over(|cx| {
                    cx.move_cells(LocalRect::terminal(area), 1);
                    write(cx, last, last + step);
                    // Column 5 starts a wide character on every eighth line.
                    let row = if step % 5 == 0 { 3 } else { 6 };
                    cx.set_cursor(Point::new(5, row), step % 11 != 0);
                    cx.set_cursor_style(CursorStyle {
                        shape: shapes[step / 16 % 3],
                        blinking: true,
                        color: None,
                    });
                })
                .unwrap();
            // Before the frame that scrolls, so both reach one present.
            renderer.set_cursor_blink_on(step % 2 == 0);
            renderer.set_focused(step % 7 != 0);
            renderer.set_flash((step % 9 == 0).then_some([255, 255, 255, 80]));
            renderer.set_palette(palettes[step / 24 % 2]);
            let shown = std::sync::Arc::new(next.clone());
            state
                .present_prepared(Some(next), |_, _| Ok::<_, RenderError>(()))
                .unwrap();
            moved += u32::from(check(&mut renderer, &shown).moved_pixels > 0);
        }
        assert!(moved > 24, "scale {scale}: {moved} frames moved rows");
    }
}

/// A palette change redraws native pictures too, whose textures hold the old colors.
#[test]
fn native_pictures_follow_the_palette() {
    let (mut changed, mut fresh) = (renderer(), renderer());
    let mut palette = TerminalPalette::default();
    palette.ansi[4] = [0, 90, 0];
    let frame = prepare(area(&changed), crate::PICTURE_CAPABILITIES, |cx| {
        cx.draw_picture_projected(&card(), &perspective(0.0))
            .unwrap();
    });
    assert_eq!(frame.native_pictures().len(), 1);
    changed.present_shared(frame.clone()).unwrap();
    let before = changed.readback().unwrap();
    changed.set_palette(palette);
    changed.present_shared(frame.clone()).unwrap();
    fresh.set_palette(palette);
    fresh.present_shared(frame).unwrap();
    let after = changed.readback().unwrap();
    assert_ne!(after, before);
    assert!(after == fresh.readback().unwrap(), "stale picture colors");
}

/// Moves of part of the screen, down as well as up and with a wide cell across the edge, leave
/// what is beside them alone.
#[test]
fn part_of_the_screen_scrolls_beside_the_rest() {
    let mut renderer = renderer();
    let area = area(&renderer);
    let mut state = PresentationState::new(area);
    let first = state
        .prepare(Damage::Full, |cx| {
            for row in 0..area.height {
                cx.write_line(
                    LocalRect::new(0, i64::from(row), area.width, 1),
                    &sample_line(usize::from(row)),
                );
            }
        })
        .unwrap();
    let mut shown = std::sync::Arc::new(first.clone());
    state
        .present_prepared(Some(first), |_, _| Ok::<_, RenderError>(()))
        .unwrap();
    check(&mut renderer, &shown);
    for (band, rows) in [
        (Rect::new(6, 1, 20, 12), 2),
        (Rect::new(10, 0, 30, area.height), -3),
        (Rect::new(0, 2, 7, 10), 1),
    ] {
        let next = state
            .prepare_over(|cx| cx.move_cells(LocalRect::terminal(band), rows))
            .unwrap();
        shown = std::sync::Arc::new(next.clone());
        state
            .present_prepared(Some(next), |_, _| Ok::<_, RenderError>(()))
            .unwrap();
        check(&mut renderer, &shown);
    }
    // Two frames prepared, one shown: the move is relative to a frame never drawn.
    for _ in 0..2 {
        let next = state
            .prepare_over(|cx| cx.move_cells(LocalRect::terminal(area), 1))
            .unwrap();
        shown = std::sync::Arc::new(next.clone());
        state
            .present_prepared(Some(next), |_, _| Ok::<_, RenderError>(()))
            .unwrap();
    }
    check(&mut renderer, &shown);
}

/// Full blocks and box lines join from row to row at every row height, and a shade is even.
#[test]
fn blocks_and_lines_join_across_rows() {
    let mut renderer = renderer();
    for size in [9.0, 13.0, 16.0, 17.5] {
        renderer
            .set_typography(RendererTypography {
                font_size: size,
                ..RendererTypography::default()
            })
            .unwrap();
        let area = area(&renderer);
        let style = Style::new()
            .fg(Color::Rgb(255, 255, 255))
            .bg(Color::Rgb(0, 0, 0));
        let frame = prepare(area, PictureCapabilities::default(), |cx| {
            for (column, symbol) in ["\u{2588}", "\u{2502}", "\u{2592}", "\u{258c}"]
                .iter()
                .enumerate()
            {
                cx.fill(
                    LocalRect::new(column as i32 * 2, 0, 1, area.height),
                    symbol,
                    style,
                );
            }
        });
        renderer.present_shared(frame).unwrap();
        let pixels = renderer.readback().unwrap();
        let [cw, ch] = renderer.cell_size();
        let bottom = (f32::from(area.height) * ch) as u32 - 1;
        let centre = |column: f32| ((column + 0.5) * cw) as u32;
        let shade = pixel(&pixels, centre(4.0), 0);
        assert!(shade[0] > 50 && shade[0] < 250);
        for y in 0..bottom {
            assert_eq!(
                pixel(&pixels, centre(0.0), y),
                [255; 4],
                "block at {size}, row {y}"
            );
            assert_eq!(
                pixel(&pixels, centre(4.0), y),
                shade,
                "shade at {size}, row {y}"
            );
            assert_eq!(pixel(&pixels, (6.25 * cw) as u32, y), [255; 4]);
            let line = (cw * 2.0) as u32..(cw * 3.0) as u32;
            let brightest = line.map(|x| pixel(&pixels, x, y)[0]).max().unwrap();
            assert!(
                brightest > 120,
                "line broken at {size}, row {y}: {brightest}"
            );
        }
    }
}

/// Lines and the cursor are as thick as the display's scale asks, in whole pixels.
#[test]
fn lines_and_cursor_follow_the_display_scale() {
    let mut renderer = renderer();
    for (scale, line, cursor) in [(1.0, 1, 2), (1.25, 1, 3), (2.0, 2, 4), (3.0, 3, 6)] {
        renderer.set_scale_factor(scale).unwrap();
        let mut state = PresentationState::new(area(&renderer));
        let frame = state
            .prepare(Damage::Full, |cx| {
                let style = Style::new().fg(Color::Rgb(255, 255, 255));
                cx.fill(
                    LocalRect::new(0, 0, 1, 1),
                    " ",
                    style.add_modifier(Modifier::UNDERLINE),
                );
                cx.fill(
                    LocalRect::new(1, 0, 1, 1),
                    " ",
                    style.add_modifier(Modifier::CROSSED_OUT),
                );
                cx.set_cursor(Point::new(2, 0), true);
                cx.set_cursor_style(bmux_tui::frame::CursorStyle {
                    shape: bmux_tui::frame::CursorShape::Underline,
                    blinking: false,
                    color: Some([255; 3]),
                });
            })
            .unwrap();
        renderer.present(&frame).unwrap();
        let _ = &mut state;
        let pixels = renderer.readback().unwrap();
        let [cw, ch] = renderer.cell_size();
        let lit = |column: f32| {
            (0..ch as u32)
                .filter(|y| pixel(&pixels, ((column + 0.5) * cw) as u32, *y) == [255; 4])
                .count()
        };
        assert_eq!(
            [lit(0.0), lit(1.0), lit(2.0)],
            [line, line, cursor],
            "scale {scale}"
        );
    }
}

/// Backgrounds of one colour are one quad per row, and blank cells of the default background
/// none; repeated glyphs and images are uploaded once.
#[test]
fn quads_and_uploads_are_only_what_the_frame_needs() {
    let mut renderer = renderer();
    let area = area(&renderer);
    let mut state = PresentationState::new(area);
    let blank = state.prepare(Damage::Full, |_| {}).unwrap();
    let telemetry = check(&mut renderer, &std::sync::Arc::new(blank));
    assert_eq!((telemetry.quad_count, telemetry.text_cell_visits), (1, 0));
    let paint = |shift: u16| {
        let state = PresentationState::new(area);
        std::sync::Arc::new(
            state
                .prepare(Damage::Full, |cx| {
                    cx.fill(
                        LocalRect::new(0, 1, area.width, 2),
                        " ",
                        Style::new().bg(Color::Red),
                    );
                    cx.write_line(
                        LocalRect::new(i32::from(shift), 4, 4, 1),
                        &Line::raw("aaaa"),
                    );
                    cx.push_image(image("small", Rect::new(shift, 6, 2, 1)));
                })
                .unwrap(),
        )
    };
    let first = check(&mut renderer, &paint(0));
    assert!(first.atlas_upload_count >= 2, "{first:?}");
    // The region, two rows, four glyphs, one image; regions may split them.
    assert!(first.quad_count < 20, "{first:?}");
    // A whole pixel cell width apart by five cells: the same phases, the same bitmaps.
    let second = check(&mut renderer, &paint(5));
    assert_eq!(second.atlas_upload_count, 0, "{second:?}");
    assert_eq!(second.text_cache_misses, 0);
    let _ = &mut state;
}

/// Frames that draw ever new glyphs never fail for want of atlas room, and stay exact.
#[test]
fn endless_new_glyphs_are_always_drawn() {
    let mut renderer = renderer();
    renderer.set_scale_factor(3.0).unwrap();
    let area = area(&renderer);
    let mut next = 0_u32;
    let mut frame = None;
    for _ in 0..200 {
        let start = next;
        next += u32::from(area.width) / 2 * u32::from(area.height);
        let prepared = prepare(area, PictureCapabilities::default(), |cx| {
            for row in 0..area.height {
                let text: String = (0..u32::from(area.width) / 2)
                    .filter_map(|column| {
                        let index = start + u32::from(row) * u32::from(area.width) / 2 + column;
                        char::from_u32(0x4e00 + index % 0x5000)
                    })
                    .collect();
                cx.write_line(
                    LocalRect::new(0, i64::from(row), area.width, 1),
                    &Line::raw(text),
                );
            }
        });
        renderer.present_shared(prepared.clone()).unwrap();
        frame = Some(prepared);
    }
    renderer.verify_retained_output(&frame.unwrap()).unwrap();
}

/// What a window's thread lays out without the renderer is what the renderer draws.
#[test]
fn a_cell_layout_agrees_with_the_renderer() {
    use crate::text::{CellLayout, RendererTypography};
    let mut renderer = renderer();
    let mut layout = CellLayout::new(renderer.typography().clone(), 1.0).unwrap();
    assert_eq!(layout.geometry(), renderer.geometry());
    let mut larger = 0;
    for family in [None, Some(bmux_fonts::DIAGRAM_FONT_FAMILY.to_owned())] {
        for (font_size, line_height, letter_spacing) in
            [(1.0, 1.0, 0.0), (13.5, 1.25, 0.5), (200.0, 0.75, -1.0)]
        {
            for scale in [1.0, 1.25, 2.0] {
                for (width, height) in [(1, 1), (1280, 800), (7680, 4320)] {
                    let asked = RendererTypography {
                        font_size,
                        family: family.clone(),
                        line_height,
                        letter_spacing,
                        ..RendererTypography::default()
                    };
                    let size = PhysicalSize { width, height };
                    // A refused font leaves this one, which every scale takes.
                    layout
                        .set(RendererTypography::default(), scale, size, u32::MAX)
                        .unwrap();
                    let fitted = layout.set(asked.clone(), scale, size, 100_000);
                    let typography = layout.typography().clone();
                    larger += usize::from(typography.font_size > asked.font_size);
                    renderer
                        .set_typography_and_scale(typography, scale)
                        .unwrap();
                    assert_eq!(layout.geometry(), renderer.geometry());
                    // Refused by one, refused by the other.
                    let accepted = renderer.set_typography_and_scale(asked, scale).is_ok();
                    assert_eq!(accepted, fitted.is_ok(), "{font_size} at {scale}");
                    renderer
                        .set_typography_and_scale(layout.typography().clone(), scale)
                        .unwrap();
                    // As the renderer hands it out, too.
                    assert_eq!(renderer.cell_layout().geometry(), layout.geometry());
                }
            }
        }
    }
    assert!(larger > 0, "the limit was never reached");
}
