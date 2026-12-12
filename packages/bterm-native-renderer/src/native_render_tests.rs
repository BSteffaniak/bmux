//! The whole renderer on a real adapter without a window: native picture draws, their
//! layering with images, damage after them, texture reuse, and the cells-only path. Each test
//! is skipped (with a note) where no adapter exists, such as a headless CI machine.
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
        Err(error) => {
            eprintln!("no GPU adapter ({error}): native renderer test skipped");
            None
        }
    }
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
