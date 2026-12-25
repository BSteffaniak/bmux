use std::sync::Arc;

use super::{GpuContextToken, GpuLayer, PreparedLayer};
use crate::buffer::Buffer;
use crate::damage::{Damage, DamagePolicy};
use crate::frame::Frame;
use crate::geometry::Rect;
use crate::image::{ImageBounds, ImageContribution, ImageKey, ImagePayload, ImagePixelFormat};
use crate::native_picture::{NativeProjections, PictureCapabilities};
use crate::paint::{LocalRect, PaintCx};
use crate::picture::PictureRecording;
use crate::presentation::{PreparedPresentation, PresentationState};
use crate::snapshot::frame_snapshot;

const AREA: Rect = Rect::new(0, 0, 20, 10);

fn presenter(context: u64) -> PictureCapabilities {
    PictureCapabilities::native(NativeProjections::Projective)
        .with_shared_gpu(Some(GpuContextToken::new(context)))
}

fn layer(key: &str, at: Rect) -> GpuLayer {
    GpuLayer {
        context: GpuContextToken::new(7),
        key: ImageKey::new(key),
        source: Arc::new(42_u32),
        destination: at,
        clip: at,
        z: 0,
        generation: 1,
        fallback: None,
    }
}

fn with_fallback(mut layer: GpuLayer) -> GpuLayer {
    layer.fallback = Some(ImagePayload::Pixels {
        bytes: vec![9; 4].into(),
        width: 1,
        height: 1,
        format: ImagePixelFormat::Rgba8,
    });
    layer
}

fn prepare(
    capabilities: PictureCapabilities,
    paint: impl FnOnce(&mut PaintCx<'_, '_>),
) -> PreparedPresentation {
    let mut state = PresentationState::new(AREA);
    state.set_picture_capabilities(capabilities);
    state.prepare(Damage::Full, paint).expect("a full frame")
}

fn keys(layers: &[PreparedLayer]) -> Vec<&str> {
    layers.iter().map(|layer| layer.key().as_str()).collect()
}

/// Only the presenter on the layer's own context gets it; everyone gets the fallback.
#[test]
fn a_layer_reaches_only_the_presenter_of_its_context() {
    let foreign =
        PictureCapabilities::CELLS_ONLY.with_shared_gpu(Some(GpuContextToken::of_another_copy(7)));
    for (capabilities, layers) in [
        (PictureCapabilities::CELLS_ONLY, 0),
        (
            PictureCapabilities::native(NativeProjections::Projective),
            0,
        ),
        (presenter(8), 0),
        (foreign, 0),
        (presenter(7), 1),
    ] {
        let prepared = prepare(capabilities, |cx| {
            cx.push_gpu_layer(with_fallback(layer("view", Rect::new(1, 1, 4, 3))));
        });
        assert_eq!(prepared.gpu_layers().len(), layers, "{capabilities:?}");
        let [ImageContribution::Present(image)] = prepared.images() else {
            panic!("one fallback for {capabilities:?}: {:?}", prepared.images());
        };
        assert_eq!(image.key.as_str(), "view");
        assert_eq!(image.destination, Rect::new(1, 1, 4, 3));
    }
    let prepared = prepare(presenter(7), |cx| cx.push_gpu_layer(layer("view", AREA)));
    assert_eq!(
        prepared.gpu_layers()[0].source().downcast_ref(),
        Some(&42_u32)
    );
    assert!(prepared.images().is_empty(), "the cells are the fallback");
}

#[test]
fn a_context_is_shared_only_by_those_who_name_the_same() {
    let intersect = |other| presenter(7).intersect(other).shared_gpu;
    assert_eq!(intersect(presenter(7)), Some(GpuContextToken::new(7)));
    assert_eq!(intersect(presenter(8)), None);
    assert_eq!(intersect(PictureCapabilities::CELLS_ONLY), None);
}

/// The whole layer keeps its place when part of it is scrolled or clipped away, and what is
/// painted over it later is taken out.
#[test]
fn placement_is_translated_and_what_shows_is_clipped() {
    let prepared = prepare(presenter(7), |cx| {
        cx.occlude(LocalRect::new(0, 0, 20, 10));
        cx.with_child(2, 1, LocalRect::new(0, 0, 10, 6), |cx| {
            cx.with_child(0, -2, LocalRect::new(0, 0, 10, 8), |cx| {
                let mut layer = with_fallback(layer("view", Rect::new(1, 0, 8, 6)));
                layer.clip = Rect::new(1, 0, 6, 6);
                cx.push_gpu_layer(layer);
            });
        });
        cx.occlude(LocalRect::new(5, 2, 2, 1));
    });
    let [layer] = prepared.gpu_layers() else {
        panic!("one layer");
    };
    let bounds = ImageBounds {
        x: 3,
        y: -1,
        width: 8,
        height: 6,
    };
    assert_eq!(layer.bounds(), bounds);
    assert_eq!(
        layer.visible(),
        [
            Rect::new(3, 1, 6, 1),
            Rect::new(3, 2, 2, 1),
            Rect::new(7, 2, 2, 1),
            Rect::new(3, 3, 6, 2),
        ]
    );
    let ImageContribution::Present(fallback) = &prepared.images()[0] else {
        panic!("a fallback");
    };
    assert_eq!(fallback.allocation, Some(bounds), "stretched alike");

    let covered = prepare(presenter(7), |cx| {
        cx.push_gpu_layer(layer.layer.clone());
        cx.occlude(LocalRect::terminal(AREA));
    });
    assert_eq!(covered.gpu_layers(), []);
}

#[test]
fn layers_are_ordered_by_what_lies_below_them_then_by_z() {
    let prepared = prepare(presenter(7), |cx| {
        let at = |key: &str, z| GpuLayer {
            z,
            ..layer(key, Rect::new(0, 0, 4, 4))
        };
        cx.push_gpu_layer(at("high", 5));
        cx.push_gpu_layer(at("low", -5));
        cx.push_gpu_layer(with_fallback(at("low too", -5)));
        cx.push_gpu_layer(at("above the image", -9));
    });
    assert_eq!(
        keys(prepared.gpu_layers()),
        ["low", "low too", "high", "above the image"]
    );
    let below: Vec<_> = prepared
        .gpu_layers()
        .iter()
        .map(PreparedLayer::image_boundary)
        .collect();
    assert_eq!(below, [0, 0, 0, 1]);
}

/// Drawing a recorded picture is the same as painting it, layers included, whatever presenter
/// it was recorded for.
#[test]
fn a_recorded_picture_replays_its_layers() {
    let paint = |cx: &mut PaintCx<'_, '_>| {
        cx.fill(LocalRect::new(0, 0, 8, 4), "x", crate::style::Style::new());
        cx.push_gpu_layer(with_fallback(layer("view", Rect::new(1, 1, 6, 2))));
        cx.occlude(LocalRect::new(2, 1, 1, 1));
    };
    let picture = PictureRecording::new(Rect::new(0, 0, 8, 4))
        .record(paint)
        .expect("records");
    let snapshot = |draw: &dyn Fn(&mut PaintCx<'_, '_>)| {
        let mut buffer = Buffer::empty(AREA);
        let mut frame = Frame::new(&mut buffer);
        frame.set_picture_capabilities(presenter(7));
        draw(&mut PaintCx::new(&mut frame));
        assert_eq!(frame.gpu_layers().len(), 1);
        frame_snapshot(&frame)
    };
    let replayed = snapshot(&|cx| {
        cx.draw_picture(&picture, 3, 2);
    });
    assert!(replayed.contains("[gpu-layers]"), "{replayed}");
    assert_eq!(
        replayed,
        snapshot(&|cx| cx.with_child(3, 2, LocalRect::new(0, 0, 8, 4), paint))
    );
}

#[test]
fn a_layer_is_drawn_again_when_its_contents_or_place_change() {
    let source: Arc<dyn std::any::Any + Send + Sync> = Arc::new(1_u8);
    let shown = |change: &dyn Fn(&mut GpuLayer)| {
        let mut layer = layer("view", Rect::new(0, 0, 4, 4));
        layer.source = Arc::clone(&source);
        change(&mut layer);
        prepare(presenter(7), |cx| cx.push_gpu_layer(layer)).gpu_layers()[0].clone()
    };
    let first = shown(&|_| {});
    assert!(first.same_draw(&shown(&|_| {})));
    assert!(!first.same_draw(&shown(&|layer| layer.generation = 2)));
    assert!(!first.same_draw(&shown(&|layer| layer.destination.width = 5)));
    assert!(!first.same_draw(&shown(&|layer| layer.clip.width = 2)));
    assert!(!first.same_draw(&shown(&|layer| layer.source = Arc::new(1_u8))));
}

/// A frame after one with layers is full, so that no layer outlives the paint that pushed it.
#[test]
fn layers_do_not_outlive_their_frame() {
    let mut state = PresentationState::new(AREA);
    state.set_picture_capabilities(presenter(7));
    let first = state.prepare(Damage::Full, |cx| cx.push_gpu_layer(layer("view", AREA)));
    state
        .present_prepared(first, |_, _| Ok::<_, ()>(()))
        .expect("delivered");
    let next = state
        .prepare(
            Damage::regions([Rect::new(0, 0, 1, 1)], AREA, DamagePolicy::default()),
            |_| {},
        )
        .expect("a frame");
    assert_eq!(next.gpu_layers(), []);
    assert!(!next.damage().is_regional());
}
