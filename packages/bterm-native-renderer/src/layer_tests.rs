//! GPU layers on a real adapter: they show what an image of the same pixels shows, are left to
//! their fallback wherever they cannot be sampled, and are held until the GPU is done with them.
use super::*;
use bmux_gpu::{GpuContext, SharedTexture, wgpu};
use bmux_tui::{
    damage::Damage,
    geometry::Rect,
    gpu_layer::{GpuContextToken, GpuLayer},
    image::{
        ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat,
        ImagePlacement,
    },
    paint::{LocalRect, PaintCx},
    presentation::PresentationState,
};
use native_render_tests::{area, pixel, prepare, renderer};
use std::sync::Arc;

const SIDE: u32 = 4;
const PLACE: Rect = Rect::new(4, 2, 10, 5);
const RED: [u8; 4] = [200, 30, 10, 255];
const GREEN: [u8; 4] = [20, 180, 60, 255];

/// Opaque pixels, every one of its own shade of `color`.
fn shades([r, g, b, a]: [u8; 4]) -> Vec<u8> {
    (0..(SIDE * SIDE) as u8)
        .flat_map(|step| [r, g + step, b + step * 3, a])
        .collect()
}

fn texture(context: &GpuContext, bytes: &[u8], generation: u64) -> Arc<SharedTexture> {
    let size = wgpu::Extent3d {
        width: SIDE,
        height: SIDE,
        depth_or_array_layers: 1,
    };
    let texture = context.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("shared by a test"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    context.queue().write_texture(
        texture.as_image_copy(),
        bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(SIDE * 4),
            rows_per_image: None,
        },
        size,
    );
    Arc::new(SharedTexture {
        view: texture.create_view(&Default::default()),
        texture,
        generation,
        context: context.id(),
    })
}

fn payload(bytes: &[u8]) -> ImagePayload {
    ImagePayload::Pixels {
        bytes: bytes.into(),
        width: SIDE,
        height: SIDE,
        format: ImagePixelFormat::Rgba8,
    }
}

fn layer(shared: &Arc<SharedTexture>) -> GpuLayer {
    GpuLayer {
        context: GpuContextToken::new(shared.context.get()),
        key: ImageKey::new("view"),
        source: Arc::clone(shared) as _,
        destination: PLACE,
        clip: PLACE,
        z: 0,
        generation: shared.generation,
        fallback: None,
    }
}

fn image(key: &str, bytes: &[u8], destination: Rect) -> ImageContribution {
    ImageContribution::Present(ImagePlacement {
        key: ImageKey::new(key),
        payload: payload(bytes),
        destination,
        allocation: None,
        clip: destination,
        fit: ImageFit::Stretch,
        lifecycle: ImageLifecycle::Frame,
        z: 0,
    })
}

/// What `renderer` shows of a frame of `paint`.
fn shown(renderer: &mut NativeRenderer, paint: impl FnOnce(&mut PaintCx<'_, '_>)) -> Vec<u8> {
    let frame = prepare(area(renderer), renderer.picture_capabilities(), paint);
    renderer.present_shared(frame).unwrap();
    renderer.readback().unwrap()
}

#[test]
fn a_layer_shows_what_an_image_of_its_pixels_does() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let bytes = shades(RED);
    let shared = texture(renderer.context(), &bytes, 1);
    // Images alone are drawn in the order of their keys, and pieces of one that is cut have its
    // key after "bmux-clip:7:" (its length): these names keep the order either way.
    let paint = |cx: &mut PaintCx<'_, '_>, view: &dyn Fn(&mut PaintCx<'_, '_>)| {
        cx.push_image(image(
            "a below",
            &shades([9, 9, 9, 255]),
            Rect::new(2, 1, 8, 4),
        ));
        view(cx);
        cx.push_image(image(
            "c above",
            &shades([90, 9, 99, 255]),
            Rect::new(10, 4, 8, 6),
        ));
        cx.occlude_images(LocalRect::new(6, 3, 2, 1));
    };
    let as_image = shown(&mut renderer, |cx| {
        paint(cx, &|cx| cx.push_image(image("b views", &bytes, PLACE)));
    });
    let as_layer = shown(&mut renderer, |cx| {
        paint(cx, &|cx| {
            // The fallback stands behind the layer: were it drawn, it would show.
            let mut layer = layer(&shared);
            layer.fallback = Some(payload(&shades(GREEN)));
            cx.push_gpu_layer(layer);
        });
    });
    assert!(as_image == as_layer, "the same pixels");
    let [cw, ch] = renderer.cell_size();
    let at = |x: f32, y: f32| pixel(&as_layer, (x * cw) as u32, (y * ch) as u32);
    assert_eq!(at(5.0, 5.5)[0], RED[0]);
    assert_eq!(at(12.0, 5.5)[0], 90, "a later image lies above");
    assert_ne!(at(7.0, 3.5)[0], RED[0], "occluded");
}

/// Of another context, another copy of the library, another type or a lost device: the fallback
/// shows, and the source is not touched.
#[test]
fn what_cannot_be_sampled_leaves_its_fallback() {
    let (Some(mut first), Some(second)) = (renderer(), renderer()) else {
        return;
    };
    let fallback = shades(GREEN);
    let expected = shown(&mut first, |cx| {
        cx.push_image(image("view", &fallback, PLACE))
    });
    let ours = texture(first.context(), &shades(RED), 1);
    let theirs = texture(second.context(), &shades(RED), 1);
    let token = layer(&ours).context;
    let mut mislabelled = SharedTexture::clone(&theirs);
    mislabelled.generation = 2;
    for (name, layer) in [
        ("another context", layer(&theirs)),
        (
            "another context under our token",
            GpuLayer {
                context: token,
                ..layer(&Arc::new(mislabelled))
            },
        ),
        (
            "another type",
            GpuLayer {
                source: Arc::new("a texture"),
                ..layer(&ours)
            },
        ),
    ] {
        let pixels = shown(&mut first, |cx| {
            cx.push_gpu_layer(GpuLayer {
                fallback: Some(payload(&fallback)),
                ..layer
            });
        });
        assert!(pixels == expected, "{name}");
    }
    // The device is lost: its token is gone at once, and the next renderer has another.
    let declared = first.picture_capabilities().shared_gpu;
    assert_eq!(declared, Some(token));
    first.context().abandon("it hangs");
    assert_eq!(first.picture_capabilities().shared_gpu, None);
    let mut next = second;
    assert_ne!(next.picture_capabilities().shared_gpu, declared);
    let pixels = shown(&mut next, |cx| {
        let mut layer = layer(&ours);
        layer.fallback = Some(payload(&fallback));
        cx.push_gpu_layer(layer);
    });
    assert!(pixels == expected, "a layer of the lost device");
}

/// A frame repaints where a layer changed, moved or went, and nothing when nothing did.
#[test]
fn incremental_output_is_the_full_output() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let area = area(&renderer);
    let mut state = PresentationState::new(area);
    state.set_picture_capabilities(renderer.picture_capabilities());
    let red = texture(renderer.context(), &shades(RED), 1);
    let green = texture(renderer.context(), &shades(GREEN), 2);
    renderer.set_telemetry_enabled(true);
    let [cw, ch] = renderer.cell_size();
    let covered = (f32::from(PLACE.width) * cw * f32::from(PLACE.height) * ch) as u64;
    let moved = Rect::new(6, 4, 10, 5);
    let steps = [
        (Some((&red, PLACE)), u64::MAX),
        (Some((&red, PLACE)), 0),
        (Some((&green, PLACE)), covered),
        (Some((&red, PLACE)), covered),
        (Some((&red, moved)), covered * 2),
        (None, covered),
        (Some((&green, PLACE)), covered),
    ];
    for (step, (shown, most)) in steps.into_iter().enumerate() {
        let frame = state.prepare(Damage::Full, |cx| {
            if let Some((shared, destination)) = shown {
                cx.push_gpu_layer(GpuLayer {
                    destination,
                    clip: destination,
                    ..layer(shared)
                });
            }
        });
        let frame = Arc::new(frame.unwrap());
        let report = renderer.present_shared(Arc::clone(&frame)).unwrap();
        let repainted = report.telemetry.map_or(0, |sample| sample.repaint_pixels);
        // Regions are widened to whole pixels.
        assert!(
            repainted <= most.saturating_add(most / 10),
            "step {step}: {repainted} of {most}"
        );
        assert!(most == 0 || repainted > 0, "step {step}");
        renderer.verify_retained_output(&frame).unwrap();
    }
}

/// The renderer lets go of a layer once its frames are finished, and draws two textures in turn
/// without making anything for them again.
#[test]
fn sources_are_held_until_their_frames_are_finished() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let shared = [
        texture(renderer.context(), &shades(RED), 1),
        texture(renderer.context(), &shades(GREEN), 2),
    ];
    let present = |renderer: &mut NativeRenderer, shared: Option<&Arc<SharedTexture>>| {
        let frame = prepare(area(renderer), renderer.picture_capabilities(), |cx| {
            if let Some(shared) = shared {
                cx.push_gpu_layer(layer(shared));
            } else {
                cx.fill(LocalRect::new(0, 0, 1, 1), "x", Style::new());
            }
        });
        renderer.present_shared(frame).unwrap();
    };
    present(&mut renderer, Some(&shared[0]));
    present(&mut renderer, Some(&shared[1]));
    let counts = || shared.each_ref().map(Arc::strong_count);
    assert!(counts()[0] > 1, "the frame before last may still be drawn");
    let made = renderer.gpu.picture_objects;
    for turn in 0..6 {
        present(&mut renderer, Some(&shared[turn % 2]));
    }
    assert_eq!(renderer.gpu.picture_objects, made);
    // One frame to take the layer away, and one for each that may be in flight.
    present(&mut renderer, None);
    let mut cleared = area(&renderer);
    for _ in 0..crate::gpu::FRAMES_IN_FLIGHT {
        cleared.width -= 1;
        let frame = prepare(cleared, renderer.picture_capabilities(), |_| {});
        renderer.present_shared(frame).unwrap();
    }
    assert_eq!(counts(), [1, 1]);
}
