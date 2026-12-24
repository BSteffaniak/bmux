//! The whole renderer on a real adapter without a window: native picture draws, their
//! layering with images, damage after them, texture reuse, and the cells-only path.
//!
//! A machine without a GPU runs them on a software adapter (Mesa's lavapipe on Linux, WARP
//! on Windows): a missing adapter fails them, so they never pass by not running. Set
//! `BTERM_RENDER_TESTS_ALLOW_NO_ADAPTER=1` to skip them instead, where no adapter can be
//! installed.
use super::*;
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

fn renderer() -> Option<NativeRenderer> {
    match switchy_async::owned::block_on(NativeRenderer::offscreen(RendererOptions {
        size: PhysicalSize {
            width: 480,
            height: 360,
        },
        ..RendererOptions::default()
    })) {
        Ok(renderer) => Some(renderer),
        Err(error) => no_adapter(&error),
    }
}

/// Whether a test may skip for want of an adapter (`BTERM_RENDER_TESTS_ALLOW_NO_ADAPTER=1`).
pub(crate) fn adapter_optional() -> bool {
    std::env::var_os("BTERM_RENDER_TESTS_ALLOW_NO_ADAPTER").is_some_and(|value| value == "1")
}

/// Fail for the missing adapter, or skip (returning `None`) when that was allowed.
pub(crate) fn no_adapter<T>(error: &dyn std::fmt::Display) -> Option<T> {
    assert!(
        adapter_optional(),
        "no GPU adapter ({error}): install a software one (Mesa lavapipe: \
         mesa-vulkan-drivers, or `eval \"$(scripts/headless-window.sh env)\"`), or set \
         BTERM_RENDER_TESTS_ALLOW_NO_ADAPTER=1 to skip"
    );
    eprintln!("no GPU adapter ({error}): native renderer test skipped (allowed)");
    None
}

fn area(renderer: &NativeRenderer) -> Rect {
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

fn prepare(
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

fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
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
    let Some(mut renderer) = renderer() else {
        return;
    };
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
    let Some(mut renderer) = renderer() else {
        return;
    };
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
    let Some(mut renderer) = renderer() else {
        return;
    };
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
    let Some(mut renderer) = renderer() else {
        return;
    };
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
    let Some(mut renderer) = renderer() else {
        return;
    };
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

/// Picture textures are mipmapped: a card of one-cell stripes shrunk to a sixteenth shows a
/// mid grey (its stripes averaged), not scattered texels of either colour.
#[test]
fn minified_pictures_are_filtered_through_their_mips() {
    let Some(mut renderer) = renderer() else {
        return;
    };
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
/// within the texels around the point it samples (linear filtering), single cells show more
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
    let mut renderer =
        match switchy_async::owned::block_on(NativeRenderer::offscreen(RendererOptions {
            size: PhysicalSize {
                width: WIDTH,
                height: 800,
            },
            ..RendererOptions::default()
        })) {
            Ok(renderer) => renderer,
            Err(error) => {
                no_adapter::<()>(&error);
                return;
            }
        };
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
                let around = [
                    texel(u.floor(), v.floor()),
                    texel(u.ceil(), v.floor()),
                    texel(u.floor(), v.ceil()),
                    texel(u.ceil(), v.ceil()),
                ];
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
        assert!(crate::gpu::streams_image(
            u32::from(size.width),
            u32::from(size.height)
        ));
        assert_eq!(renderer.gpu.image_texture_count(), 1);
    };
    check(Vec3::new(5.0, 4.0, 7.0));
    check(Vec3::new(4.0, 3.5, 7.5));
    // Once the view stops showing, its texture is given back.
    for _ in 0..=crate::gpu::IMAGE_TEXTURE_IDLE_FRAMES {
        let prepared = prepare(area, PictureCapabilities::CELLS_ONLY, |_| {});
        renderer.present_shared(prepared).unwrap();
    }
    assert_eq!(renderer.gpu.image_texture_count(), 0);
}

/// An unchanged frame is not drawn or presented again; an exposure shows it again.
#[test]
fn unchanged_output_is_presented_only_for_an_exposure() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let area = area(&renderer);
    let frame = prepare(area, PictureCapabilities::default(), |_| {});
    renderer.present_shared(frame.clone()).unwrap();
    assert_eq!(renderer.presented_frames(), 1);
    let before = renderer.readback().unwrap();
    renderer.present_shared(frame.clone()).unwrap();
    assert_eq!(renderer.presented_frames(), 1, "nothing changed");
    renderer.present_exposure(frame.clone()).unwrap();
    assert_eq!(renderer.presented_frames(), 2, "an exposure presents again");
    assert_eq!(renderer.readback().unwrap(), before);
    renderer.verify_retained_output(&frame).unwrap();
}

/// Consecutive frames draw from alternating vertex buffers, so each waits only for the frame
/// two back: the previous frame's submission is still tracked (not waited for) while the
/// next is encoded, and every frame draws exactly what a full rebuild would.
#[test]
fn consecutive_frames_alternate_vertex_buffers() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let area = area(&renderer);
    let frame = |label: &'static str| {
        prepare(area, PictureCapabilities::CELLS_ONLY, move |cx| {
            cx.write_line(LocalRect::new(0, 0, area.width, 1), &Line::from(label));
        })
    };
    assert_eq!(renderer.gpu.vertex_slots_in_use(), (0, [false, false]));
    renderer.present_shared(frame("first")).unwrap();
    assert_eq!(renderer.gpu.vertex_slots_in_use(), (1, [true, false]));
    renderer.present_shared(frame("second")).unwrap();
    // The first frame's work was not waited for by the second.
    assert_eq!(renderer.gpu.vertex_slots_in_use(), (0, [true, true]));
    let third = frame("third");
    renderer.present_shared(third.clone()).unwrap();
    assert_eq!(renderer.gpu.vertex_slots_in_use(), (1, [true, true]));
    renderer.verify_retained_output(&third).unwrap();
}

/// An image that cannot be decoded shows a placeholder instead of failing the frame, and
/// everything around it still draws.
#[test]
fn malformed_images_show_a_placeholder_and_the_frame_still_draws() {
    let Some(mut renderer) = renderer() else {
        return;
    };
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
    let Some(mut renderer) = renderer() else {
        return;
    };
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
    let Some(mut renderer) = renderer() else {
        return;
    };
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
