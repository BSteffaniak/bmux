//! Frames while their images are decoded on other threads: they never wait, and show each
//! image as soon as they can. The decodes here end when the test says so.
use super::*;
use crate::images::{Source, decode_source};
use bmux_decode_pool::Cancel;
use bmux_tui::{
    geometry::{Point, Rect},
    grid_fragment::{GridTransform, PreparedGridFragment},
    image::{ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePlacement},
    native_picture::PictureCapabilities,
    paint::PaintCx,
    presentation::PresentationLimits,
};
use native_render_tests::{area, pixel, prepare, renderer};
use std::sync::{
    Arc,
    mpsc::{Receiver, Sender, channel},
};
use std::time::Duration;

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
/// Drawn through the atlas, and from a texture of its own. Both too big to decode in a frame.
const SIZES: [u32; 2] = [400, 600];
const LIMITS: PresentationLimits = PresentationLimits {
    max_cells: 100_000,
    max_entries: 100_000,
    max_bytes: 1 << 26,
};
const PLACE: Rect = Rect::new(2, 2, 8, 4);
/// Longer than anything here takes; a test that waits this long fails.
const LIMIT: Duration = Duration::from_secs(60);

fn png(color: [u8; 4], side: u32) -> ImagePayload {
    let rgba = color.repeat((side * side) as usize);
    ImagePayload::Png {
        bytes: bmux_raster::encode_png(side, side, 4, &rgba)
            .unwrap()
            .into(),
        width: side,
        height: side,
    }
}

fn placement(key: &'static str, payload: &ImagePayload) -> ImagePlacement {
    ImagePlacement {
        key: ImageKey::new(key),
        payload: payload.clone(),
        destination: PLACE,
        allocation: None,
        clip: PLACE,
        fit: ImageFit::Stretch,
        lifecycle: ImageLifecycle::Frame,
        z: 0,
    }
}

fn show(cx: &mut PaintCx<'_, '_>, key: &'static str, payload: &ImagePayload) {
    cx.push_image(ImageContribution::Present(placement(key, payload)));
}

/// A decode that began: whether it was cancelled is asked, and it ends, when the test says so.
struct Begun {
    payload: ImagePayload,
    cancel: Cancel,
    end: Sender<()>,
}

/// A renderer whose decodes wait for the test, and the wakes it gave.
struct Gated {
    renderer: NativeRenderer,
    area: Rect,
    begun: Receiver<Begun>,
    wakes: Receiver<()>,
}

impl Gated {
    fn new() -> Option<Self> {
        let mut renderer = renderer()?;
        let (begin, begun) = channel();
        let (woken, wakes) = channel();
        renderer.images.decode_in_background_with(
            Arc::new(move || {
                let _ = woken.send(());
            }),
            move |source: &Source, cancel| {
                let (end, ended) = channel();
                begin
                    .send(Begun {
                        payload: source.0.clone(),
                        cancel: cancel.clone(),
                        end,
                    })
                    .ok()?;
                // An error is a test that has ended, or let everything go.
                let _ = ended.recv();
                decode_source(source, || cancel.is_cancelled()).ok()
            },
        );
        renderer.set_telemetry_enabled(true);
        let area = area(&renderer);
        Some(Self {
            renderer,
            area,
            begun,
            wakes,
        })
    }

    /// Present a frame showing `payload` with `text` beside it.
    fn show(&mut self, payload: &ImagePayload) -> Arc<PreparedPresentation> {
        let frame = prepare(self.area, PictureCapabilities::default(), |cx| {
            show(cx, "image", payload);
        });
        self.renderer.present_shared(Arc::clone(&frame)).unwrap();
        frame
    }

    fn begun(&self, payload: &ImagePayload) -> Begun {
        let begun = self.begun.recv_timeout(LIMIT).unwrap();
        assert!(begun.payload == *payload, "another decode began");
        begun
    }

    /// End `decode`, and present `frame` again as the wake asks.
    fn land(&mut self, decode: &Begun, frame: &Arc<PreparedPresentation>) {
        decode.end.send(()).unwrap();
        self.wakes.recv_timeout(LIMIT).unwrap();
        assert!(self.renderer.images_ready());
        self.renderer.present_exposure(Arc::clone(frame)).unwrap();
        assert!(!self.renderer.images_ready());
    }

    /// The pixel in the middle of the image.
    fn shown(&self) -> [u8; 4] {
        let [cw, ch] = self.renderer.cell_size();
        let pixels = self.renderer.readback().unwrap();
        pixel(&pixels, (6.0 * cw) as u32, (4.0 * ch) as u32)
    }
}

/// Frames are drawn while a 4096x4096 image is decoded, whose place shows a placeholder; then
/// it is drawn, and only it.
#[test]
fn a_frame_never_waits_for_a_decode() {
    let Some(mut gated) = Gated::new() else {
        return;
    };
    let payload = png(GREEN, 4096);
    let mut frame = gated.show(&payload);
    let placeholder = gated.shown();
    assert!(placeholder != GREEN);
    let decode = gated.begun(&payload);
    // The same image goes on being decoded while other cells change, and is not asked for twice.
    for shade in 1..5 {
        frame = prepare(gated.area, PictureCapabilities::default(), |cx| {
            show(cx, "image", &payload);
            cx.fill(
                bmux_tui::paint::LocalRect::terminal(Rect::new(0, 0, shade, 1)),
                "x",
                Style::new(),
            );
        });
        gated.renderer.present_shared(Arc::clone(&frame)).unwrap();
        assert_eq!(gated.shown(), placeholder);
    }
    assert!(!decode.cancel.is_cancelled());
    gated.land(&decode, &frame);
    assert_eq!(gated.shown(), GREEN);
    let telemetry = gated.renderer.last_frame_telemetry().unwrap();
    let [cw, ch] = gated.renderer.cell_size();
    assert_eq!(telemetry.image_decode_count, 1);
    assert!(
        telemetry.repaint_pixels as f32 <= (8.0 * cw + 2.0) * (4.0 * ch + 2.0),
        "only the image is drawn: {} pixels",
        telemetry.repaint_pixels
    );
    gated.renderer.verify_retained_output(&frame).unwrap();
    assert!(gated.begun.try_recv().is_err(), "decoded once");
}

/// An image replaced before its content is decoded goes on showing the last there was, each
/// newer one as it comes, and skips those replaced while they waited.
#[test]
fn a_replaced_image_shows_the_last_content_there_was() {
    for side in SIZES {
        let Some(mut gated) = Gated::new() else {
            return;
        };
        let [red, green, blue, white] = [RED, GREEN, BLUE, [255; 4]].map(|color| png(color, side));
        let frame = gated.show(&red);
        let first = gated.begun(&red);
        gated.land(&first, &frame);
        assert_eq!(gated.shown(), RED);

        gated.show(&green);
        assert_eq!(gated.shown(), RED, "{side}: until it is decoded");
        let second = gated.begun(&green);
        gated.show(&blue);
        let frame = gated.show(&white);
        assert_eq!(gated.shown(), RED);
        // Older than the content now, but newer than what shows.
        gated.land(&second, &frame);
        assert_eq!(gated.shown(), GREEN, "{side}");
        let last = gated.begun(&white);
        gated.land(&last, &frame);
        assert_eq!(gated.shown(), [255; 4]);
        gated.renderer.verify_retained_output(&frame).unwrap();
        assert!(gated.begun.try_recv().is_err(), "{side}: blue never was");
    }
}

/// An image no frame has any more is not decoded further, and nothing of it is shown.
#[test]
fn a_removed_image_is_cancelled() {
    for side in SIZES {
        let Some(mut gated) = Gated::new() else {
            return;
        };
        let payload = png(RED, side);
        gated.show(&payload);
        let decode = gated.begun(&payload);
        assert!(!decode.cancel.is_cancelled());
        let empty = prepare(gated.area, PictureCapabilities::default(), |_| {});
        gated.renderer.present_shared(empty).unwrap();
        assert!(decode.cancel.is_cancelled());
        decode.end.send(()).unwrap();
        // Shown again it is decoded again.
        let frame = gated.show(&payload);
        let decode = gated.begun(&payload);
        gated.land(&decode, &frame);
        assert_eq!(gated.shown(), RED);
        assert!(
            gated.wakes.try_recv().is_err(),
            "nothing else woke the window"
        );
    }
}

/// Closing the window cancels the decodes under way and waits for none of them.
#[test]
fn closing_does_not_wait_for_decodes() {
    let Some(mut gated) = Gated::new() else {
        return;
    };
    let payloads = [png(RED, SIZES[0]), png(GREEN, SIZES[1])];
    let frame = prepare(gated.area, PictureCapabilities::default(), |cx| {
        show(cx, "one", &payloads[0]);
        show(cx, "two", &payloads[1]);
    });
    gated.renderer.present_shared(frame).unwrap();
    let running = [0, 1].map(|_| gated.begun.recv_timeout(LIMIT).unwrap());
    drop(gated.renderer);
    for decode in running {
        assert!(decode.cancel.is_cancelled());
        decode.end.send(()).unwrap();
    }
    // The threads end: nothing is left that could begin another decode, or wake.
    assert!(gated.begun.recv_timeout(LIMIT).is_err());
    assert!(gated.wakes.recv_timeout(LIMIT).is_err());
}

/// A PNG that cannot be decoded is tried once, not again by every frame its failure wakes.
#[test]
fn a_failed_decode_is_not_repeated() {
    for side in SIZES {
        let Some(mut gated) = Gated::new() else {
            return;
        };
        let good = png(RED, side);
        let ImagePayload::Png {
            bytes,
            width,
            height,
        } = &good
        else {
            unreachable!()
        };
        let damaged = ImagePayload::Png {
            bytes: bytes[..bytes.len() / 2].into(),
            width: *width,
            height: *height,
        };
        let frame = gated.show(&good);
        let decode = gated.begun(&good);
        gated.land(&decode, &frame);
        let frame = gated.show(&damaged);
        assert_eq!(gated.shown(), RED);
        let decode = gated.begun(&damaged);
        gated.land(&decode, &frame);
        let placeholder = gated.shown();
        assert!(placeholder != RED, "what it is now cannot be shown");
        for _ in 0..3 {
            gated.renderer.damage.invalidate();
            gated.renderer.present_shared(Arc::clone(&frame)).unwrap();
            assert_eq!(gated.shown(), placeholder);
        }
        assert!(gated.begun.try_recv().is_err(), "{side}: tried once");
    }
}

/// Small images and raw pixels (a view redrawn every frame) show in the frame that has them.
#[test]
fn what_is_quick_is_decoded_within_the_frame() {
    let Some(mut gated) = Gated::new() else {
        return;
    };
    gated.show(&png(RED, 64));
    assert_eq!(gated.shown(), RED);
    gated.show(&ImagePayload::Pixels {
        bytes: BLUE.repeat(600 * 600).into(),
        width: 600,
        height: 600,
        format: bmux_tui::image::ImagePixelFormat::Rgba8,
    });
    assert_eq!(gated.shown(), BLUE);
    assert!(gated.begun.try_recv().is_err());
}

/// Several images show one content: it is decoded once, and all of them are repainted.
#[test]
fn one_content_is_decoded_once() {
    let Some(mut gated) = Gated::new() else {
        return;
    };
    let payload = png(RED, SIZES[0]);
    let beside = Rect::new(20, 2, 8, 4);
    let frame = prepare(gated.area, PictureCapabilities::default(), |cx| {
        show(cx, "one", &payload);
        let mut other = placement("two", &payload);
        (other.destination, other.clip) = (beside, beside);
        cx.push_image(ImageContribution::Present(other));
    });
    gated.renderer.present_shared(Arc::clone(&frame)).unwrap();
    let decode = gated.begun(&payload);
    gated.land(&decode, &frame);
    assert_eq!(gated.shown(), RED);
    let [cw, ch] = gated.renderer.cell_size();
    let pixels = gated.renderer.readback().unwrap();
    assert_eq!(pixel(&pixels, (24.0 * cw) as u32, (4.0 * ch) as u32), RED);
    assert!(gated.begun.try_recv().is_err());
}

/// An image in a retained local grid (a zoomed pane) is repainted when it comes in.
#[test]
fn images_of_a_local_grid_come_in_too() {
    let Some(mut gated) = Gated::new() else {
        return;
    };
    let payload = png(RED, SIZES[1]);
    let buffer = bmux_tui::buffer::Buffer::empty(Rect::new(0, 0, 16, 8));
    let grid = PreparedGridFragment::new(
        "pane".to_owned(),
        Arc::new(buffer),
        GridTransform::new(Point::new(0, 0), 1000).unwrap(),
        vec![Rect::new(0, 0, 16, 8)],
    )
    .unwrap()
    .with_images(vec![Arc::new(placement("image", &payload))])
    .unwrap();
    let mut frame = prepare(gated.area, PictureCapabilities::default(), |_| {});
    Arc::make_mut(&mut frame)
        .set_grid_fragments(vec![grid], LIMITS)
        .unwrap();
    gated.renderer.present_shared(Arc::clone(&frame)).unwrap();
    assert!(gated.shown() != RED);
    let decode = gated.begun(&payload);
    gated.land(&decode, &frame);
    assert_eq!(gated.shown(), RED);
    gated.renderer.verify_retained_output(&frame).unwrap();
}
