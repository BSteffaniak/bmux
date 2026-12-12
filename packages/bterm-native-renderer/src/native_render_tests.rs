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
