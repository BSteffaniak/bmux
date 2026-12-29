//! Images drawn from textures of their own: what they show, and how long they keep them.
use super::*;
use bmux_tui::{
    geometry::{Point, Rect},
    grid_fragment::{GridTransform, PreparedGridFragment},
    image::{
        ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat,
        ImagePlacement,
    },
    native_picture::PictureCapabilities,
    paint::{LocalRect, PaintCx},
    presentation::PresentationLimits,
    style::{Color, Style},
    text::Line,
};
use native_render_tests::{area, pixel, prepare, renderer};
use std::sync::Arc;

fn solid(color: [u8; 4], width: u32, height: u32) -> ImagePayload {
    ImagePayload::Pixels {
        bytes: color.repeat((width * height) as usize).into(),
        width,
        height,
        format: ImagePixelFormat::Rgba8,
    }
}

fn placement(key: String, payload: &ImagePayload, destination: Rect) -> ImagePlacement {
    ImagePlacement {
        key: ImageKey::new(key),
        payload: payload.clone(),
        destination,
        allocation: None,
        clip: destination,
        fit: ImageFit::Stretch,
        lifecycle: ImageLifecycle::Frame,
        z: 0,
    }
}

fn show(cx: &mut PaintCx<'_, '_>, key: &str, payload: &ImagePayload, destination: Rect) {
    cx.push_image(ImageContribution::Present(placement(
        key.to_owned(),
        payload,
        destination,
    )));
}

fn draw(renderer: &mut NativeRenderer, frame: &Arc<PreparedPresentation>) -> FrameTelemetry {
    renderer.set_telemetry_enabled(true);
    let report = renderer.present_shared(Arc::clone(frame)).unwrap();
    report.telemetry.unwrap()
}

/// Draw the text behind every frame of [`prepare`], so that later ones upload only images.
fn draw_background(renderer: &mut NativeRenderer) {
    let frame = prepare(area(renderer), PictureCapabilities::default(), |_| {});
    draw(renderer, &frame);
}

/// The pixel in the middle of `cells`.
fn middle(renderer: &NativeRenderer, cells: Rect) -> [u8; 4] {
    middle_of(renderer, &renderer.readback().unwrap(), cells)
}

fn middle_of(renderer: &NativeRenderer, pixels: &[u8], cells: Rect) -> [u8; 4] {
    let [cw, ch] = renderer.cell_size();
    let x = (f32::from(cells.x) + f32::from(cells.width) / 2.0) * cw;
    let y = (f32::from(cells.y) + f32::from(cells.height) / 2.0) * ch;
    pixel(pixels, x as u32, y as u32)
}

/// A translucent image shows the same at any size, from a texture of its own and from the
/// colour atlas: its colour mixed with what is behind it in linear light.
#[test]
fn translucent_images_show_the_same_at_any_size() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let area = area(&renderer);
    let place = Rect::new(0, 0, 20, 10);
    for (color, expected) in [
        ([200, 100, 50, 128], [147, 72, 35]),
        ([255, 255, 255, 64], [137, 137, 137]),
        ([10, 240, 128, 200], [9, 216, 115]),
    ] {
        for (limit, side) in [(256, 8), (256, 500), (256, 600), (0, 8), (0, 500), (0, 600)] {
            renderer.gpu.limit_image_textures(limit);
            let payload = solid(color, side, side);
            let frame = prepare(area, PictureCapabilities::default(), |cx| {
                cx.fill(
                    LocalRect::terminal(area),
                    " ",
                    Style::new().bg(Color::Black),
                );
                show(cx, "translucent", &payload, place);
            });
            renderer.damage.invalidate();
            draw(&mut renderer, &frame);
            assert_eq!(renderer.gpu.image_texture_count(), limit.min(1));
            let shown = middle(&renderer, place);
            assert!(
                shown
                    .iter()
                    .zip(&expected)
                    .all(|(a, b)| a.abs_diff(*b) <= 2),
                "{color:?} at {side}, {limit} textures: {shown:?}, not {expected:?}"
            );
        }
    }
}

/// A small animation takes no room in the atlas: it uploads itself and nothing else, and never
/// has the atlas emptied. Its frames take turns in one texture.
#[test]
fn an_animation_leaves_the_atlas_alone() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let area = area(&renderer);
    let place = Rect::new(2, 4, 20, 8);
    for step in 0..200_u8 {
        let color = [step, 255 - step, 100, 255];
        let payload = solid(color, 480, 270);
        let frame = prepare(area, PictureCapabilities::default(), |cx| {
            cx.write_line(LocalRect::new(0, 0, 20, 1), &Line::from("text \u{1f600}"));
            show(cx, "animation", &payload, place);
        });
        let sample = draw(&mut renderer, &frame);
        assert_eq!(sample.atlas_resets, 0, "{step}");
        if step > 0 {
            assert_eq!(sample.atlas_upload_count, 1, "{step}");
            assert_eq!(sample.atlas_upload_bytes, 480 * 270 * 4);
        }
        assert_eq!(middle(&renderer, place), color);
        assert_eq!(renderer.gpu.image_texture_count(), 1);
    }
}

/// An image on screen keeps its texture, though newer ones of its size come and go and it is
/// not drawn again itself.
#[test]
fn an_image_on_screen_keeps_its_texture() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    draw_background(&mut renderer);
    let area = area(&renderer);
    let still = solid([255, 0, 0, 255], 64, 64);
    let places = [Rect::new(0, 0, 8, 4), Rect::new(12, 0, 8, 4)];
    let mut last = None;
    for step in 0..5 {
        let other = solid([0, step, 255, 255], 64, 64);
        let frame = prepare(area, PictureCapabilities::default(), |cx| {
            show(cx, "still", &still, places[0]);
            show(cx, "changing", &other, places[1]);
        });
        let sample = draw(&mut renderer, &frame);
        assert_eq!(sample.atlas_upload_count, if step == 0 { 2 } else { 1 });
        assert_eq!(middle(&renderer, places[0]), [255, 0, 0, 255]);
        assert_eq!(middle(&renderer, places[1]), [0, step, 255, 255]);
        last = Some(frame);
    }
    assert_eq!(renderer.gpu.image_texture_count(), 2);
    // However late, all of it can be drawn again without an upload.
    let long_after = std::time::Instant::now() + crate::gpu::IDLE_TEXTURE_LIFE * 10;
    assert_eq!(renderer.release_idle(long_after), None);
    renderer.damage.invalidate();
    let sample = draw(&mut renderer, &last.unwrap());
    assert_eq!(sample.atlas_upload_count, 0);
}

/// At the limit a new image takes the texture least recently drawn among those not on screen.
/// One on screen keeps its own even if it was drawn before all others, and what finds no room
/// is drawn from the atlas.
#[test]
fn the_limit_frees_what_was_drawn_longest_ago_but_nothing_on_screen() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    renderer.gpu.limit_image_textures(3);
    draw_background(&mut renderer);
    let area = area(&renderer);
    let places = [0, 10, 20, 30].map(|x| Rect::new(x, 0, 8, 4));
    // Sizes all differ, so none is rewritten in place of another.
    let colors: [[u8; 4]; 5] = [
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [255, 255, 0, 255],
        [0, 255, 255, 255],
    ];
    let images: Vec<_> = (16..)
        .zip(colors)
        .map(|(side, color)| solid(color, side, side))
        .collect();
    let present = |renderer: &mut NativeRenderer, shown: &[usize]| {
        let frame = prepare(area, PictureCapabilities::default(), |cx| {
            for (index, place) in shown.iter().zip(places) {
                show(cx, &index.to_string(), &images[*index], place);
            }
        });
        let sample = draw(renderer, &frame);
        for (index, place) in shown.iter().zip(places) {
            assert_eq!(middle(renderer, place), colors[*index], "{shown:?}");
        }
        sample.atlas_upload_count
    };
    // Image 0 stays where it is, so it is drawn once and never again.
    assert_eq!(present(&mut renderer, &[0, 1]), 2);
    assert_eq!(present(&mut renderer, &[0, 2]), 1);
    let holds = |renderer: &NativeRenderer| {
        [0, 1, 2, 3, 4].map(|index: usize| renderer.gpu.holds_image(&images[index]))
    };
    assert_eq!(holds(&renderer), [true, true, true, false, false]);
    assert_eq!(present(&mut renderer, &[0, 3]), 1);
    assert_eq!(holds(&renderer), [true, false, true, true, false]);
    // All three textures are on screen, and stay: the fourth image goes to the atlas.
    present(&mut renderer, &[0, 3, 2]);
    present(&mut renderer, &[0, 3, 2, 4]);
    assert_eq!(holds(&renderer), [true, false, true, true, false]);
}

/// Images that only move, pictures that only move and an animation make nothing on the GPU.
#[test]
fn moving_images_and_pictures_makes_no_gpu_objects() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let area = area(&renderer);
    let bounds = Rect::new(0, 0, 12, 5);
    let picture = bmux_tui::picture::PictureRecording::new(bounds)
        .record(|cx| {
            cx.fill(
                LocalRect::new(0, 0, 12, 5),
                " ",
                Style::new().bg(Color::Blue),
            );
        })
        .unwrap();
    let still = solid([255, 0, 0, 255], 64, 64);
    let frame = |renderer: &mut NativeRenderer, step: u16| {
        let changing = solid([0, step as u8, 255, 255], 32, 32);
        let frame = prepare(area, crate::PICTURE_CAPABILITIES, |cx| {
            show(cx, "still", &still, Rect::new(step, 0, 8, 4));
            show(cx, "changing", &changing, Rect::new(20, step, 8, 4));
            let shifted = bmux_tui::projection::Projection::scale(1.5)
                .unwrap()
                .offset_by(i64::from(step), 10);
            cx.draw_picture_projected(&picture, &shifted).unwrap();
        });
        assert_eq!(frame.native_pictures().len(), 1);
        draw(renderer, &frame);
        renderer.gpu.picture_objects
    };
    let made = frame(&mut renderer, 0);
    assert!(made > 0);
    for step in 1..6 {
        assert_eq!(frame(&mut renderer, step), made, "{step}");
    }
}

/// An image shown far smaller than it is shows the mean of its pixels, not some of them: at
/// once, when it was larger before, and when its pixels change.
#[test]
fn shrunk_images_show_the_mean_of_their_pixels() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let area = area(&renderer);
    let [cw, ch] = renderer.cell_size();
    // Every other column white, on the even ones or the odd ones.
    let stripes = |phase: u32| ImagePayload::Pixels {
        bytes: (0..256 * 256_u32)
            .flat_map(|index| {
                [if (index + phase).is_multiple_of(2) {
                    255
                } else {
                    0
                }; 3]
            })
            .collect(),
        width: 256,
        height: 256,
        format: ImagePixelFormat::Rgb8,
    };
    let [even, odd] = [stripes(0), stripes(1)];
    let (tiny, large) = (Rect::new(2, 2, 5, 3), Rect::new(0, 0, 50, 20));
    for (step, (payload, place)) in [
        (&even, tiny),
        (&odd, tiny),
        (&even, large),
        (&even, tiny),
        (&odd, large),
        (&odd, tiny),
    ]
    .into_iter()
    .enumerate()
    {
        let frame = prepare(area, PictureCapabilities::default(), |cx| {
            show(cx, "stripes", payload, place);
        });
        draw(&mut renderer, &frame);
        assert_eq!(renderer.gpu.image_texture_count(), 1);
        if place == large {
            continue;
        }
        let pixels = renderer.readback().unwrap();
        let edge = |cells: u16, side: f32| (f32::from(cells) * side) as u32;
        for y in edge(place.y, ch) + 2..edge(place.y + place.height, ch) - 2 {
            for x in edge(place.x, cw) + 2..edge(place.x + place.width, cw) - 2 {
                // Half the light of white.
                let [r, g, b, _] = pixel(&pixels, x, y);
                assert!(
                    [r, g, b].iter().all(|value| value.abs_diff(188) <= 3),
                    "step {step}, pixel {x},{y}: {r},{g},{b}"
                );
            }
        }
    }
}

/// With a cache folder the pipelines of images are compiled beside the first frame, an image in
/// that frame or right after it still shows, and the next start finds them compiled.
#[test]
fn a_second_start_finds_its_pipelines_compiled() {
    let directory =
        std::env::temp_dir().join(format!("bterm-pipeline-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    let place = Rect::new(0, 0, 8, 4);
    let color = [255, 0, 0, 255];
    let mut kept = Vec::new();
    for first_frame in [true, false, false] {
        let options = RendererOptions {
            size: PhysicalSize {
                width: 480,
                height: 360,
            },
            pipeline_cache: Some(directory.clone()),
            ..RendererOptions::default()
        };
        let mut renderer = match switchy_async::owned::block_on(NativeRenderer::offscreen(options))
        {
            Ok(renderer) => renderer,
            Err(error) => {
                native_render_tests::no_adapter::<()>(&error);
                return;
            }
        };
        if !renderer.context().granted().pipeline_cache {
            return;
        }
        kept.push(renderer.cached_pipeline_bytes());
        if !first_frame {
            draw_background(&mut renderer);
            assert!(renderer.gpu.pipelines_built().is_some());
        }
        let payload = solid(color, 32, 32);
        let frame = prepare(area(&renderer), PictureCapabilities::default(), |cx| {
            show(cx, "image", &payload, place);
        });
        draw(&mut renderer, &frame);
        assert_eq!(middle(&renderer, place), color);
        // Dropped at once: that waits for the thread, which leaves the file whole.
    }
    std::fs::remove_dir_all(&directory).unwrap();
    assert_eq!(kept[0], 0);
    assert!(kept[1] > 0 && kept[2] > 0, "{kept:?}");
}

/// One key may stand for two contents in a frame: in the window, and in a zoomed pane.
#[test]
fn one_key_shows_two_contents() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let area = area(&renderer);
    let (pane, beside) = (Rect::new(0, 0, 8, 4), Rect::new(12, 0, 8, 4));
    let buffer = bmux_tui::buffer::Buffer::empty(pane);
    for step in 0..3_u8 {
        let contents = [[255, step, 0, 255], [0, step, 255, 255]];
        let payloads = contents.map(|color| solid(color, 32, 32));
        let grid = PreparedGridFragment::new(
            "pane".to_owned(),
            Arc::new(buffer.clone()),
            GridTransform::new(Point::new(0, 0), 1000).unwrap(),
            vec![pane],
        )
        .unwrap()
        .with_images(vec![Arc::new(placement(
            "image".to_owned(),
            &payloads[0],
            pane,
        ))])
        .unwrap();
        let mut frame = prepare(area, PictureCapabilities::default(), |cx| {
            show(cx, "image", &payloads[1], beside);
        });
        let limits = PresentationLimits {
            max_cells: 100_000,
            max_entries: 100_000,
            max_bytes: 1 << 26,
        };
        Arc::make_mut(&mut frame)
            .set_grid_fragments(vec![grid], limits)
            .unwrap();
        draw(&mut renderer, &frame);
        assert_eq!(
            [pane, beside].map(|cells| middle(&renderer, cells)),
            contents
        );
    }
    assert_eq!(renderer.gpu.image_texture_count(), 2);
}

/// More images than textures are kept for: the rest show too.
#[test]
fn hundreds_of_images_all_show() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    draw_background(&mut renderer);
    let area = area(&renderer);
    let columns = usize::from(area.width);
    assert!(columns * usize::from(area.height) >= 300);
    let images: Vec<_> = (0..300_usize)
        .map(|index| {
            let color = [(index % 256) as u8, (index / 256 * 200) as u8, 90, 255];
            let cell = Rect::new((index % columns) as u16, (index / columns) as u16, 1, 1);
            (format!("{index}"), color, solid(color, 4, 4), cell)
        })
        .collect();
    let frame = prepare(area, PictureCapabilities::default(), |cx| {
        for (key, _, payload, cell) in &images {
            show(cx, key, payload, *cell);
        }
    });
    for again in [false, true] {
        renderer.damage.invalidate();
        let sample = draw(&mut renderer, &frame);
        assert_eq!(sample.atlas_upload_count, if again { 0 } else { 300 });
        let pixels = renderer.readback().unwrap();
        for (key, color, _, cell) in &images {
            assert_eq!(middle_of(&renderer, &pixels, *cell), *color, "{key}");
        }
    }
    assert_eq!(renderer.gpu.image_texture_count(), 256);
}

/// RGB pixels are widened on their way to the texture. They show as the same RGBA ones do,
/// whatever their rows are padded to there.
#[test]
fn rgb_images_show_as_rgba_ones() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let area = area(&renderer);
    let place = Rect::new(1, 1, 30, 12);
    // Large to small and back: what they pass through is used again.
    for (width, height) in [(301, 97), (1, 1), (64, 3), (63, 64), (65, 7), (640, 200)] {
        let rgb: Vec<u8> = (0..width * height * 3)
            .map(|index: u32| (index.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let rgba: Vec<u8> = rgb
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|[r, g, b]| [*r, *g, *b, 255])
            .collect();
        let shown = [
            (rgb, ImagePixelFormat::Rgb8),
            (rgba.clone(), ImagePixelFormat::Rgba8),
            (rgba, ImagePixelFormat::Rgba8Opaque),
        ]
        .map(|(bytes, format)| {
            let payload = ImagePayload::Pixels {
                bytes: bytes.into(),
                width,
                height,
                format,
            };
            let frame = prepare(area, PictureCapabilities::default(), |cx| {
                show(cx, "image", &payload, place);
            });
            renderer.damage.invalidate();
            draw(&mut renderer, &frame);
            renderer.readback().unwrap()
        });
        assert!(shown[0] == shown[1], "{width}x{height}");
        assert!(shown[0] == shown[2], "{width}x{height}, said to be opaque");
    }
}

/// An atlas that grew in a burst is given back once nothing is drawn for a while, not before,
/// and what is on screen can be drawn again from it.
#[test]
fn a_grown_atlas_is_given_back_when_idle() {
    use crate::{
        atlas::Slot,
        gpu::{Bitmap, IDLE_TEXTURE_LIFE},
    };
    let Some(mut renderer) = renderer() else {
        return;
    };
    let frame = prepare(area(&renderer), PictureCapabilities::default(), |_| {});
    draw(&mut renderer, &frame);
    let shown = renderer.readback().unwrap();
    let small = renderer.gpu.atlas_sides();
    let now = std::time::Instant::now();
    assert_eq!(
        renderer.release_idle(now + IDLE_TEXTURE_LIFE * 10),
        None,
        "nothing to give back"
    );
    assert_eq!(renderer.gpu.atlas_sides(), small);

    renderer.gpu.begin();
    for _ in 0..3 {
        renderer
            .gpu
            .admit(
                Bitmap::Mask,
                &mut Slot::default(),
                [1000, 1000],
                &vec![0; 1_000_000],
            )
            .unwrap();
    }
    assert!(renderer.gpu.atlas_sides()[0] > small[0]);
    draw(&mut renderer, &frame);
    let grown = renderer.gpu.atlas_sides();
    let due = renderer.release_idle(std::time::Instant::now()).unwrap();
    assert_eq!(renderer.gpu.atlas_sides(), grown, "not idle yet");
    assert_eq!(renderer.release_idle(due), None);
    assert!(renderer.gpu.atlas_sides()[0] < small[0].max(1024));

    renderer.damage.invalidate();
    draw(&mut renderer, &frame);
    assert_eq!(renderer.gpu.atlas_sides(), small);
    assert!(renderer.readback().unwrap() == shown);
}

/// More see-through pictures in one place than there is room for: the lowest are left out, and
/// no frame beside them decodes, reads or uploads any again.
#[test]
fn pictures_without_room_are_left_out_not_decoded_again() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let area = area(&renderer);
    let side = 64_u32;
    let bytes = u64::from(side * side * 4);
    renderer.images.limit_room(3 * (bytes + bytes / 3), 0);
    draw_background(&mut renderer);
    // Each hides none of the others: they lie in one row, and all under one line of text.
    let places = [0, 10, 20, 30, 40].map(|x| Rect::new(x, 2, 8, 4));
    let pictures: Vec<_> = (1..=5)
        .map(|n| solid([n * 50, 0, 0, 255], side, side))
        .collect();
    let frame = |count: usize, text: &str| {
        prepare(area, PictureCapabilities::default(), |cx| {
            cx.write_line(LocalRect::new(0, 0, 20, 1), &Line::from(text.to_owned()));
            for (index, payload) in pictures[..count].iter().enumerate() {
                show(cx, &index.to_string(), payload, places[index]);
            }
        })
    };
    let shown = |renderer: &NativeRenderer| {
        let shows = |index: &usize| middle(renderer, places[*index])[0] == (*index as u8 + 1) * 50;
        (0..5).filter(shows).collect::<Vec<_>>()
    };
    draw(&mut renderer, &frame(3, "text"));
    assert_eq!(shown(&renderer), [0, 1, 2]);
    // The lowest make room for the new ones.
    draw(&mut renderer, &frame(5, "text"));
    assert_eq!(shown(&renderer), [2, 3, 4]);
    // The letters are drawn once first, so that only pictures could be uploaded.
    for (step, text) in ["texts", "text", "texts", "text", "texts", "text"]
        .iter()
        .enumerate()
    {
        let next = frame(5, text);
        if step % 2 == 1 {
            renderer.damage.invalidate();
        }
        let sample = draw(&mut renderer, &next);
        if step > 1 {
            let work = (sample.image_decode_count, sample.atlas_upload_bytes);
            assert_eq!(work, (0, 0), "{step}");
        }
        assert_eq!(shown(&renderer), [2, 3, 4], "{step}");
        renderer.verify_retained_output(&next).unwrap();
    }
    // And come back when it is free again.
    let next = frame(4, "text");
    draw(&mut renderer, &next);
    assert_eq!(shown(&renderer), [1, 2, 3]);
    renderer.verify_retained_output(&next).unwrap();
}
