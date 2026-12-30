//! Frames while their images are decoded on other threads: they never wait, and show each
//! image as soon as they can. The decodes here end when the test says so.
use super::*;
use crate::images::{Alpha, Source, load};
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
    fn new() -> Self {
        let mut renderer = renderer();
        let uploads = renderer.gpu.uploads();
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
                        payload: source.payload.clone(),
                        cancel: cancel.clone(),
                        end,
                    })
                    .ok()?;
                // An error is a test that has ended, or let everything go.
                let _ = ended.recv();
                load(source, &uploads, || cancel.is_cancelled()).ok()
            },
        );
        renderer.set_telemetry_enabled(true);
        let area = area(&renderer);
        Self {
            renderer,
            area,
            begun,
            wakes,
        }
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
    let mut gated = Gated::new();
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
        let mut gated = Gated::new();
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

/// A new image in the cells of one that is gone shows that one's content until its own is
/// decoded, and so do those that come after it before that; elsewhere it shows the placeholder.
#[test]
fn an_image_that_replaces_another_shows_that_one_until_it_is_decoded() {
    for side in SIZES {
        let Some(mut gated) = Gated::new() else {
            return;
        };
        let [red, green, blue] = [RED, GREEN, BLUE].map(|color| png(color, side));
        let show_as = |gated: &mut Gated, key, payload: &ImagePayload| {
            let frame = prepare(gated.area, PictureCapabilities::default(), |cx| {
                show(cx, key, payload);
            });
            gated.renderer.present_shared(Arc::clone(&frame)).unwrap();
            frame
        };
        let frame = show_as(&mut gated, "one", &red);
        let first = gated.begun(&red);
        gated.land(&first, &frame);

        show_as(&mut gated, "two", &green);
        assert_eq!(gated.shown(), RED, "{side}: until it is decoded");
        let second = gated.begun(&green);
        let frame = show_as(&mut gated, "three", &blue);
        assert_eq!(gated.shown(), RED, "{side}");
        // Gone already, but newer than what shows.
        gated.land(&second, &frame);
        assert_eq!(gated.shown(), GREEN, "{side}");
        let third = gated.begun(&blue);
        gated.land(&third, &frame);
        assert_eq!(gated.shown(), BLUE, "{side}");
        gated.renderer.verify_retained_output(&frame).unwrap();
        assert_eq!(gated.renderer.images.kept_for_successors(), 1);

        // Beside it, or after a frame without it, nothing is replaced.
        let empty = prepare(gated.area, PictureCapabilities::default(), |_| {});
        gated.renderer.present_shared(empty).unwrap();
        assert_eq!(gated.renderer.images.kept_for_successors(), 0);
        show_as(&mut gated, "four", &png([255; 4], side));
        assert!(![BLUE, [255; 4]].contains(&gated.shown()), "{side}");
    }
}

/// An image no frame has any more is not decoded further, and nothing of it is shown.
#[test]
fn a_removed_image_is_cancelled() {
    for side in SIZES {
        let mut gated = Gated::new();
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
    let mut gated = Gated::new();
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
        let mut gated = Gated::new();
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
    let mut gated = Gated::new();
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
    let mut gated = Gated::new();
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
    let mut gated = Gated::new();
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

fn raw(
    color: &[u8],
    width: u32,
    height: u32,
    format: bmux_tui::image::ImagePixelFormat,
) -> ImagePayload {
    ImagePayload::Pixels {
        bytes: color.repeat((width * height) as usize).into(),
        width,
        height,
        format,
    }
}

/// Raw pixels too many to upload within the frame come in like a PNG: until then the image shows
/// what it showed before.
#[test]
fn large_raw_pixels_are_uploaded_in_the_background() {
    use bmux_tui::image::ImagePixelFormat::{Rgb8, Rgba8, Rgba8Opaque};
    let mut gated = Gated::new();
    let mut shown = gated.shown();
    // The last byte of an opaque pixel is not looked at.
    for (color, format, expected) in [
        (&[255, 0, 0][..], Rgb8, RED),
        (&GREEN[..], Rgba8, GREEN),
        (&[0, 0, 255, 255][..], Rgba8Opaque, BLUE),
    ] {
        let payload = raw(color, 2100, 2000, format);
        let frame = gated.show(&payload);
        if format != Rgb8 {
            assert_eq!(gated.shown(), shown, "{format:?}: until it is there");
        }
        let decode = gated.begun(&payload);
        gated.land(&decode, &frame);
        assert_eq!(gated.shown(), expected, "{format:?}");
        shown = expected;
    }
}

/// What `texture` holds, row after row.
fn texels(renderer: &NativeRenderer, texture: &wgpu::Texture) -> Vec<u8> {
    let context = renderer.gpu.context();
    let (device, queue) = (context.device(), context.queue());
    let stride = (texture.width() * 4).next_multiple_of(256);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(stride) * u64::from(texture.height()),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
        },
        texture.size(),
    );
    queue.submit([encoder.finish()]);
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, |mapped| mapped.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let mapped = buffer.slice(..).get_mapped_range().unwrap().to_vec();
    mapped
        .chunks(stride as usize)
        .flat_map(|row| &row[..texture.width() as usize * 4])
        .copied()
        .collect()
}

/// Pixels that differ from their neighbours, the row above and one another's alpha.
fn noise(width: u32, height: u32, channels: u32) -> Vec<u8> {
    let mut state = 0x9e37_79b9_u32;
    (0..width * height * channels)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()[1]
        })
        .collect()
}

fn source(payload: ImagePayload, mips: bool) -> Source {
    Source {
        payload,
        alpha: Alpha::Premultiplied,
        mips,
    }
}

/// A texture filled in strips holds what decoding the whole image gives, for every kind of
/// image, one strip or many, and in a texture that held another image before.
#[test]
fn strips_hold_the_pixels_of_a_whole_decode() {
    use bmux_tui::image::ImagePixelFormat::{Rgb8, Rgba8, Rgba8Opaque};
    let renderer = renderer();
    let uploads = renderer.gpu.uploads();
    for (width, height) in [
        (1, 1),
        (3, 2),
        (257, 1021),
        (4096, 129),
        (1, 4096),
        (700, 900),
    ] {
        let mut payloads: Vec<ImagePayload> = (1..=4_u8)
            .map(|channels| ImagePayload::Png {
                bytes: bmux_raster::encode_png(
                    width,
                    height,
                    channels,
                    &noise(width, height, channels.into()),
                )
                .unwrap()
                .into(),
                width,
                height,
            })
            .collect();
        let sixteen_bit = bmux_raster::png::Layout {
            color: bmux_raster::png::ColorType::Rgba,
            sixteen_bit: true,
        };
        payloads.push(ImagePayload::Png {
            bytes: bmux_raster::png::encode(
                width,
                height,
                sixteen_bit,
                &noise(width, height, 8),
                bmux_raster::png::Compression::Fast,
            )
            .unwrap()
            .into(),
            width,
            height,
        });
        for (channels, format) in [(3, Rgb8), (4, Rgba8), (4, Rgba8Opaque)] {
            payloads.push(ImagePayload::Pixels {
                bytes: noise(width, height, channels).into(),
                width,
                height,
                format,
            });
        }
        for (index, payload) in payloads.into_iter().enumerate() {
            let expected = match &payload {
                // Drawn as they are, whatever their alpha says.
                ImagePayload::Pixels {
                    bytes,
                    format: Rgba8Opaque,
                    ..
                } => bytes.to_vec(),
                ImagePayload::Pixels {
                    bytes,
                    format: Rgb8,
                    ..
                } => bytes
                    .chunks(3)
                    .flat_map(|p| [p[0], p[1], p[2], 255])
                    .collect(),
                _ => {
                    let mut rgba = match &payload {
                        ImagePayload::Pixels { bytes, .. } => bytes.to_vec(),
                        ImagePayload::Png { bytes, .. } => {
                            bmux_raster::decode(bytes, width, height, 1 << 26)
                                .unwrap()
                                .rgba
                        }
                    };
                    crate::images::premultiply(&mut rgba);
                    rgba
                }
            };
            let texture = uploads
                .texture(&source(payload, index % 2 == 0), || false)
                .unwrap();
            assert!(
                texels(&renderer, &texture) == expected,
                "{width}x{height}, image {index}"
            );
            uploads.keep(texture);
        }
    }
}

/// While an image goes to its texture the window draws on without it, another image goes to its
/// own, and what is given up halfway is never shown.
#[test]
fn a_half_uploaded_image_is_not_shown() {
    let mut renderer = renderer();
    let uploads = renderer.gpu.uploads();
    let (at_half, half) = channel();
    let (woken, wakes) = channel();
    renderer.images.decode_in_background_with(
        Arc::new(move || {
            let _ = woken.send(());
        }),
        move |source: &Source, cancel| {
            // PNGs ask before each row: past the first strips by the 900th.
            let mut asked = 0;
            load(source, &uploads, || {
                asked += 1;
                if asked == 900 && source.payload != png(BLUE, 1000) {
                    let (go_on, wait) = channel::<()>();
                    let _ = at_half.send(go_on);
                    let _ = wait.recv();
                }
                cancel.is_cancelled()
            })
            .ok()
        },
    );
    let area = area(&renderer);
    let beside = Rect::new(20, 2, 8, 4);
    let present = |renderer: &mut NativeRenderer, first: &ImagePayload| {
        let frame = prepare(area, PictureCapabilities::default(), |cx| {
            show(cx, "image", first);
            let mut other = placement("other", &png(BLUE, 1000));
            (other.destination, other.clip) = (beside, beside);
            cx.push_image(ImageContribution::Present(other));
        });
        renderer.present_shared(frame).unwrap();
    };
    let shown = |renderer: &NativeRenderer, x: f32| {
        let [cw, ch] = renderer.cell_size();
        pixel(
            &renderer.readback().unwrap(),
            (x * cw) as u32,
            (4.0 * ch) as u32,
        )
    };
    let [red, green] = [RED, GREEN].map(|color| png(color, 1000));
    present(&mut renderer, &red);
    let placeholder = shown(&renderer, 6.0);
    let go_on = half.recv_timeout(LIMIT).unwrap();
    // The other image, meanwhile.
    wakes.recv_timeout(LIMIT).unwrap();
    present(&mut renderer, &red);
    assert_eq!(shown(&renderer, 6.0), placeholder);
    assert_eq!(shown(&renderer, 24.0), BLUE);
    go_on.send(()).unwrap();
    wakes.recv_timeout(LIMIT).unwrap();
    present(&mut renderer, &red);
    assert_eq!(shown(&renderer, 6.0), RED);

    // Removed halfway: neither shown nor kept.
    present(&mut renderer, &green);
    let go_on = half.recv_timeout(LIMIT).unwrap();
    assert_eq!(shown(&renderer, 6.0), RED);
    let empty = prepare(area, PictureCapabilities::default(), |_| {});
    renderer.present_shared(empty).unwrap();
    go_on.send(()).unwrap();
    present(&mut renderer, &green);
    let go_on = half.recv_timeout(LIMIT).unwrap();
    assert!(shown(&renderer, 6.0) != GREEN, "begun again");
    go_on.send(()).unwrap();
    wakes.recv_timeout(LIMIT).unwrap();
    present(&mut renderer, &green);
    assert_eq!(shown(&renderer, 6.0), GREEN);
}

/// A device lost while an image goes to its texture ends the load, and does not panic. Its
/// renderer fails its next frame by itself, and what replaces it loads the image again.
#[test]
fn a_device_lost_halfway_ends_the_upload() {
    let own = crate::device::own(&crate::device::environment_request()).unwrap();
    let uploads = crate::image_upload::Uploads::new(own.device(), own.queue());
    let mut asked = 0;
    let result = load(&source(png(RED, 1000), true), &uploads, || {
        asked += 1;
        if asked == 900 {
            own.device().destroy();
            let _ = own.device().poll(wgpu::PollType::wait_indefinitely());
            assert!(own.is_lost());
        }
        false
    });
    // Whatever it ends with, its device draws nothing any more.
    drop(result);
    assert_eq!(asked, 1000);
}

/// The texture of an image that was replaced is filled with the next one, and given back when no
/// image comes.
#[test]
fn a_replaced_texture_is_used_again_and_then_given_back() {
    let mut renderer = renderer();
    let (woken, wakes) = channel();
    renderer.decode_images_in_background(move || {
        let _ = woken.send(());
    });
    let area = area(&renderer);
    for shade in 1..8 {
        let payload = png([shade * 30, 0, 0, 255], 600);
        let frame = prepare(area, PictureCapabilities::default(), |cx| {
            show(cx, "image", &payload);
        });
        renderer.present_shared(Arc::clone(&frame)).unwrap();
        wakes.recv_timeout(LIMIT).unwrap();
        renderer.present_exposure(frame).unwrap();
    }
    assert!(renderer.gpu.image_texture_count() <= 2);
    let uploads = renderer.gpu.uploads();
    let bytes = uploads.kept_bytes();
    assert!((600 * 600 * 4..600 * 600 * 6).contains(&bytes), "{bytes}");
    let later = std::time::Instant::now() + Duration::from_secs(60);
    renderer.release_idle(later);
    assert_eq!(uploads.kept_bytes(), 0);
}
