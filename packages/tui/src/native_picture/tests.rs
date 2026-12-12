use std::path::PathBuf;

use super::{
    NativeProjections, PictureCapabilities, PicturePath, PictureRasterizer, PixelMetrics,
    Provenance, ReferencePresenter, ReferenceRasterizer,
};
use crate::buffer::Buffer;
use crate::component::{
    Component, ComponentRevision, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use crate::damage::{Damage, DamagePolicy};
use crate::frame::Frame;
use crate::geometry::{Point, Rect};
use crate::hit::HitRegion;
use crate::paint::{LocalRect, PaintCx};
use crate::picture::cache::{PictureCache, PictureCacheConfig};
use crate::picture::{Picture, PictureCellCoverage, PictureRecording, PictureReplay};
use crate::presentation::{PreparedPresentation, PresentationState};
use crate::projection::{Projection, ProjectionClass, Quad};
use crate::snapshot::{check_snapshot, frame_snapshot, native_presentation_snapshot, track_writes};
use crate::style::{Color, Style};
use crate::text::Line;

const AREA: Rect = Rect::new(0, 0, 32, 12);
const CARD: Rect = Rect::new(0, 0, 10, 4);
const METRICS: PixelMetrics = PixelMetrics::new(4, 8);

const AFFINE: PictureCapabilities = PictureCapabilities::native(NativeProjections::Affine);
const PROJECTIVE: PictureCapabilities = PictureCapabilities::native(NativeProjections::Projective);
const PIXELS: PictureCapabilities =
    PictureCapabilities::native(NativeProjections::Affine).with_pixel_fallback(true);

/// Every capability set the tests present with.
const CAPABILITIES: [PictureCapabilities; 4] =
    [PictureCapabilities::CELLS_ONLY, AFFINE, PIXELS, PROJECTIVE];

/// A filled card with a title, a transparent corner and a hit region.
fn card(cx: &mut PaintCx<'_, '_>) {
    cx.fill(
        LocalRect::new(0, 0, 10, 3),
        " ",
        Style::new().bg(Color::Blue),
    );
    cx.write_line(LocalRect::new(1, 1, 8, 1), &Line::from("native"));
    cx.fill(
        LocalRect::new(0, 3, 6, 1),
        "=",
        Style::new().fg(Color::Yellow).bg(Color::Green),
    );
    cx.push_hit(HitRegion::new("card", Rect::new(0, 0, 10, 4)));
}

fn card_picture() -> Picture {
    PictureRecording::new(CARD)
        .record(card)
        .expect("the card records")
}

fn background(cx: &mut PaintCx<'_, '_>) {
    cx.fill(LocalRect::terminal(AREA), ".", Style::new().fg(Color::Red));
}

fn scaled() -> Projection {
    Projection::scale(1.5).expect("a scale").offset_by(4, 2)
}

fn rotated() -> Projection {
    Projection::rotate(0.2).expect("a rotation").offset_by(8, 1)
}

fn perspective() -> Projection {
    Projection::quad_to_quad(
        Quad::from_cell_rect(CARD),
        Quad {
            corners: [[4.0, 1.0], [26.0, 2.0], [28.0, 10.0], [2.0, 9.0]],
        },
    )
    .expect("a perspective")
}

fn projections() -> [(&'static str, Projection); 3] {
    [
        ("scaled", scaled()),
        ("rotated", rotated()),
        ("perspective", perspective()),
    ]
}

/// The background with the card drawn through `projection`.
fn scene(projection: Projection) -> impl Fn(&mut PaintCx<'_, '_>) {
    move |cx| {
        background(cx);
        cx.draw_picture_projected(&card_picture(), &projection)
            .expect("a projected draw");
    }
}

/// Paint `paint` into a frame for `capabilities`, with written spans tracked.
fn framed(
    capabilities: PictureCapabilities,
    paint: &dyn Fn(&mut PaintCx<'_, '_>),
) -> (String, Vec<super::NativePicture>) {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    frame.set_picture_capabilities(capabilities);
    track_writes(&mut frame);
    paint(&mut PaintCx::new(&mut frame));
    (frame_snapshot(&frame), frame.native_pictures())
}

/// `snapshot` without its native draws.
fn without_native(snapshot: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in snapshot.lines() {
        if line.starts_with('[') {
            skipping = line == "[native-pictures]";
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Prepare one full frame of `paint` for `capabilities`.
fn prepared(
    capabilities: PictureCapabilities,
    paint: impl FnOnce(&mut PaintCx<'_, '_>),
) -> PreparedPresentation {
    let mut state = PresentationState::new(AREA);
    state.set_picture_capabilities(capabilities);
    state
        .prepare(Damage::Full, paint)
        .expect("a first frame is prepared")
}

fn snapshot_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/native_snapshots")
        .join(format!("{name}.snap"))
}

fn check(name: &str, capabilities: PictureCapabilities, prepared: &PreparedPresentation) {
    check_snapshot(
        &snapshot_path(name),
        &native_presentation_snapshot(prepared, capabilities, METRICS),
    );
}

#[test]
fn capabilities_choose_each_draws_path() {
    use PicturePath::{Cells, Native, Pixels};
    use ProjectionClass::{Affine, IntegerTranslate, Projective, UniformScale};
    assert_eq!(
        PictureCapabilities::default(),
        PictureCapabilities::CELLS_ONLY
    );
    let table = [
        (
            PictureCapabilities::CELLS_ONLY,
            [Cells, Cells, Cells, Cells],
        ),
        (AFFINE, [Cells, Native, Native, Cells]),
        (PIXELS, [Cells, Native, Native, Pixels]),
        (PROJECTIVE, [Cells, Native, Native, Native]),
        (
            PictureCapabilities::CELLS_ONLY.with_pixel_fallback(true),
            [Cells, Pixels, Pixels, Pixels],
        ),
    ];
    for (capabilities, paths) in table {
        for (class, path) in [IntegerTranslate, UniformScale, Affine, Projective]
            .into_iter()
            .zip(paths)
        {
            assert_eq!(capabilities.path(class), path, "{capabilities:?} {class:?}");
        }
    }
    assert!(!PictureCapabilities::CELLS_ONLY.draws_pictures());
    assert_eq!(PROJECTIVE.intersect(PIXELS), AFFINE);
    assert_eq!(
        PROJECTIVE.intersect(PictureCapabilities::CELLS_ONLY),
        PictureCapabilities::CELLS_ONLY
    );
}

/// The cells and every metadata channel are the cell presenter's, whatever the capabilities:
/// native draws are only added beside them.
#[test]
fn cells_and_metadata_do_not_depend_on_the_capabilities() {
    for (name, projection) in projections() {
        let (cells_only, none) = framed(PictureCapabilities::CELLS_ONLY, &scene(projection));
        assert_eq!(none.len(), 0, "{name}: a cell frame stages no draw");
        assert!(!cells_only.contains("[native-pictures]"));
        for capabilities in CAPABILITIES {
            let (snapshot, draws) = framed(capabilities, &scene(projection));
            assert_eq!(
                without_native(&snapshot),
                cells_only,
                "{name} {capabilities:?}"
            );
            let expected = capabilities.path(projection.class());
            assert_eq!(
                draws
                    .iter()
                    .map(super::NativePicture::path)
                    .collect::<Vec<_>>(),
                if expected == PicturePath::Cells {
                    Vec::new()
                } else {
                    vec![expected]
                },
                "{name} {capabilities:?}"
            );
        }
    }
}

/// An integer translation is exact in cells and never staged.
#[test]
fn integer_translations_are_never_native() {
    let (_, draws) = framed(PROJECTIVE.with_pixel_fallback(true), &|cx| {
        cx.draw_picture_projected(&card_picture(), &Projection::offset(3, 2))
            .expect("an exact draw");
    });
    assert_eq!(draws, []);
}

/// Cells painted over a draw later, and later occlusions, hide it there and nowhere else.
#[test]
fn later_paints_and_occlusions_hide_the_draw() {
    let (_, draws) = framed(AFFINE, &|cx| {
        scene(scaled())(cx);
        cx.write_line(LocalRect::new(5, 3, 4, 1), &Line::from("over"));
        cx.occlude(LocalRect::new(12, 6, 2, 1));
    });
    let [draw] = draws.as_slice() else {
        panic!("one draw: {draws:?}");
    };
    for x in 5..9 {
        assert!(!draw.shows(Point::new(x, 3)), "the label hides {x},3");
    }
    assert!(!draw.shows(Point::new(12, 6)) && !draw.shows(Point::new(13, 6)));
    assert!(draw.shows(Point::new(4, 2)) && draw.shows(Point::new(11, 6)));
    // The card's transparent corner (columns 6 to 9 of its last row, 13 to 19 scaled) shows the
    // cells under it, so the draw does not show there either, except on row 6, whose cells the
    // card's opaque row above covers in part: the draw is drawn over the cells left there.
    assert_eq!(
        draw.hidden(),
        &[
            Rect::new(5, 3, 4, 1),
            Rect::new(12, 6, 2, 1),
            Rect::new(13, 7, 6, 1)
        ],
        "nothing else is hidden"
    );
    assert!((14..19).all(|x| draw.shows(Point::new(x, 6))));
    // A later picture drawn over it hides it where its fallback replaced the first one's.
    let (_, draws) = framed(AFFINE, &|cx| {
        scene(scaled())(cx);
        cx.draw_picture_projected(&card_picture(), &scaled().offset_by(3, 1))
            .expect("a second draw");
    });
    assert_eq!(draws.len(), 2);
    assert!(!draws[0].shows(Point::new(9, 4)) && draws[1].shows(Point::new(9, 4)));
}

/// A paint the tests draw several ways.
type Paint<'a> = &'a dyn Fn(&mut PaintCx<'_, '_>);

/// A recorded paint that draws the card through a scale, then writes over it.
fn scaled_card_with_label(cx: &mut PaintCx<'_, '_>) {
    cx.draw_picture_projected(
        &card_picture(),
        &Projection::scale(1.5).unwrap().offset_by(1, 1),
    )
    .expect("a projected draw");
    cx.write_line(LocalRect::new(2, 2, 3, 1), &Line::from("top"));
}

/// A recorded paint that fills its own backdrop, then draws the card rotated over it: the
/// draw's edges show the backdrop, which the replaying frame holds only once the picture's
/// cells before the draw are in.
fn rotated_card_on_backdrop(cx: &mut PaintCx<'_, '_>) {
    cx.fill(
        LocalRect::new(0, 0, 24, 10),
        "#",
        Style::new().fg(Color::Yellow).bg(Color::Magenta),
    );
    cx.draw_picture_projected(
        &card_picture(),
        &Projection::rotate(0.2).unwrap().offset_by(6, 1),
    )
    .expect("a projected draw");
}

/// A recorded paint that draws a projected picture stages the same draw when it is replayed,
/// through either path, as painting it there does, with the same cells under its edges.
#[test]
fn replayed_pictures_stage_the_same_draws() {
    let bounds = Rect::new(0, 0, 24, 10);
    let inners: [(&str, Paint<'_>); 2] = [
        ("scaled", &scaled_card_with_label),
        ("backdrop", &rotated_card_on_backdrop),
    ];
    for (name, inner) in inners {
        for capabilities in CAPABILITIES {
            for (x, y) in [(3, 1), (-4, 2), (20, 5)] {
                replayed_draw_matches(name, capabilities, bounds, (x, y), inner);
            }
        }
    }
}

/// Paint `inner` at `x`,`y` directly and replayed through each path: the same cells and draws.
fn replayed_draw_matches(
    name: &str,
    capabilities: PictureCapabilities,
    bounds: Rect,
    (x, y): (i32, i64),
    inner: Paint<'_>,
) {
    let (direct, direct_draws) = framed(capabilities, &|cx| {
        background(cx);
        cx.with_child(x, y, LocalRect::terminal(bounds), inner);
    });
    for replay in [PictureReplay::Auto, PictureReplay::Operations] {
        let (replayed, replayed_draws) = framed(capabilities, &|cx| {
            background(cx);
            let picture = cx.record_picture(bounds, inner).expect("records");
            cx.draw_picture_with(&picture, x, y, replay);
        });
        assert_eq!(
            replayed, direct,
            "{name} {capabilities:?} at {x},{y} {replay:?}"
        );
        assert_eq!(replayed_draws.len(), direct_draws.len());
        for (a, b) in replayed_draws.iter().zip(&direct_draws) {
            assert!(
                a.same_draw(b),
                "{name} {capabilities:?} at {x},{y} {replay:?}"
            );
        }
    }
}

/// A component drawing the card through a scale, painted retained.
struct Thumbnail;

impl Component for Thumbnail {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("thumbnail"),
            constraints.constrain(LogicalSize::new(24, 10)),
        )
    }

    fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let projection = Projection::scale(1.5).unwrap().offset_by(1, 1);
        cx.paint_projected(&projection, CARD, card)
            .expect("a projected paint");
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(1, 1)
    }
}

/// A component filling its backdrop, then drawing the card rotated over it, painted retained.
struct Tilted;

impl Component for Tilted {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("tilted"),
            constraints.constrain(LogicalSize::new(24, 10)),
        )
    }

    fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        rotated_card_on_backdrop(cx);
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(1, 1)
    }
}

fn thumbnail_scene(cx: &mut PaintCx<'_, '_>) {
    background(cx);
    cx.paint_component(&Thumbnail, Rect::new(2, 1, 24, 10));
}

/// A picture cache that draws what it holds (no verification).
const DRAWING_CACHE: PictureCacheConfig = PictureCacheConfig {
    verify: false,
    ..PictureCacheConfig::DEFAULT
};

fn tilted_scene(cx: &mut PaintCx<'_, '_>) {
    background(cx);
    cx.paint_component(&Tilted, Rect::new(2, 1, 24, 10));
}

/// A component drawing a projected picture, painted from the picture cache, stages the draw it
/// stages when painted, with the same cells under its edges (its own backdrop among them).
#[test]
fn cached_components_stage_their_draws() {
    // The tilted component's draw captures its own backdrop: its cells path would capture the
    // cells before the backdrop, so the cache declines to replay it and it is painted again.
    let scenes: [(&str, Paint<'_>, bool); 2] = [
        ("thumbnail", &thumbnail_scene, true),
        ("tilted", &tilted_scene, false),
    ];
    for (name, scene, replays) in scenes {
        let expected = prepared(AFFINE, scene);
        assert_eq!(expected.native_pictures().len(), 1, "{name}");
        let mut state = PresentationState::new(AREA);
        state.set_picture_cache(Some(DRAWING_CACHE));
        state.set_picture_capabilities(AFFINE);
        for frame in 0..6 {
            let prepared = state.prepare(Damage::Full, scene).expect("a full frame");
            assert_eq!(prepared.buffer(), expected.buffer(), "{name} frame {frame}");
            assert_eq!(prepared.native_pictures().len(), 1, "{name} frame {frame}");
            assert!(
                prepared.native_pictures()[0].same_draw(&expected.native_pictures()[0]),
                "{name} frame {frame}"
            );
            state
                .present_prepared(Some(prepared), |_, _| Ok::<_, ()>(()))
                .expect("delivered");
        }
        let counters = state.picture_cache_stats().expect("a cache");
        if replays {
            assert!(counters.hits > 0, "{name} {counters:?}");
        } else {
            assert!(counters.replay_declines > 0, "{name} {counters:?}");
        }
        assert_eq!(counters.revision_mismatches, 0, "{name} {counters:?}");
    }
}

/// Pictures cached under one declaration are never drawn under another: a component cached
/// while cells only stages its native draw on the first frame after the presenter declares
/// affine pictures, and one cached while affine stages none once cells only again.
#[test]
fn changing_capabilities_never_replays_other_draws() {
    let mut state = PresentationState::new(AREA);
    state.set_picture_cache(Some(DRAWING_CACHE));
    for (capabilities, draws) in [
        (PictureCapabilities::CELLS_ONLY, 0),
        (AFFINE, 1),
        (PictureCapabilities::CELLS_ONLY, 0),
    ] {
        state.set_picture_capabilities(capabilities);
        for frame in 0..4 {
            let prepared = state
                .prepare(Damage::Full, thumbnail_scene)
                .expect("a full frame");
            assert_eq!(
                prepared.native_pictures().len(),
                draws,
                "{capabilities:?} frame {frame}"
            );
            state
                .present_prepared(Some(prepared), |_, _| Ok::<_, ()>(()))
                .expect("delivered");
        }
    }
    assert!(state.picture_cache_stats().expect("a cache").hits > 0);
}

/// The capabilities are part of a cached picture's key, so a frame driver lending one cache to
/// frames with different capabilities gets each frame's own draws.
#[test]
fn one_cache_lent_across_capabilities_keeps_their_draws_apart() {
    let mut cache = Box::new(PictureCache::with_config(DRAWING_CACHE));
    let mut paint = |capabilities: PictureCapabilities| {
        let mut buffer = Buffer::empty(AREA);
        let mut frame = Frame::new(&mut buffer);
        frame.set_picture_capabilities(capabilities);
        frame.lend_picture_cache(std::mem::take(&mut cache));
        thumbnail_scene(&mut PaintCx::new(&mut frame));
        let draws = frame.native_pictures().len();
        cache = frame.take_picture_cache().expect("the lent cache");
        draws
    };
    for frame in 0..4 {
        assert_eq!(paint(PictureCapabilities::CELLS_ONLY), 0, "frame {frame}");
    }
    for frame in 0..4 {
        assert_eq!(paint(AFFINE), 1, "frame {frame}");
    }
    for frame in 0..4 {
        assert_eq!(paint(PictureCapabilities::CELLS_ONLY), 0, "frame {frame}");
    }
    for frame in 0..4 {
        assert_eq!(paint(AFFINE), 1, "frame {frame}");
    }
}

/// Changing the capabilities drops the committed cells, so the next frame is full.
#[test]
fn changing_capabilities_repaints_in_full() {
    let mut state = PresentationState::new(AREA);
    let first = state.prepare(Damage::Full, scene(scaled()));
    state
        .present_prepared(first, |_, _| Ok::<_, ()>(()))
        .expect("delivered");
    assert!(state.retained_buffer().is_some());
    state.set_picture_capabilities(PictureCapabilities::CELLS_ONLY);
    assert!(
        state.retained_buffer().is_some(),
        "unchanged capabilities keep the cells"
    );
    state.set_picture_capabilities(AFFINE);
    assert!(state.retained_buffer().is_none());
    assert_eq!(state.picture_capabilities(), AFFINE);
}

/// The reference rasterizer leaves transparent and restyled cells transparent, and a presenter
/// that declared nothing shows the cells only.
#[test]
fn rasterizing_and_presenting_follow_the_coverage_and_the_declaration() {
    let picture = PictureRecording::new(Rect::new(0, 0, 3, 1))
        .record(|cx| {
            cx.set_cell(0, 0, "a", Style::new().bg(Color::Red));
            cx.restyle(LocalRect::new(2, 0, 1, 1), Style::new().fg(Color::Green));
        })
        .expect("records");
    assert_eq!(
        picture.coverage_at(Point::new(0, 0)),
        PictureCellCoverage::DrawnOver
    );
    assert_eq!(
        picture.coverage_at(Point::new(1, 0)),
        PictureCellCoverage::Transparent
    );
    assert_eq!(
        picture.coverage_at(Point::new(2, 0)),
        PictureCellCoverage::Restyled
    );
    assert_eq!(
        picture.coverage_at(Point::new(9, 9)),
        PictureCellCoverage::Transparent
    );
    let image = ReferenceRasterizer::default().rasterize(&picture, METRICS);
    assert_eq!((image.width(), image.height()), (12, 8));
    assert_eq!(image.pixel(0, 0), [0xcd, 0, 0, 0xff], "a red background");
    assert_eq!(image.pixel(5, 4)[3], 0, "a transparent cell");
    assert_eq!(image.pixel(9, 4)[3], 0, "a restyled cell");

    let frame = prepared(PROJECTIVE, scene(perspective()));
    assert_eq!(frame.native_pictures().len(), 1);
    let cells = ReferencePresenter::new(METRICS, PictureCapabilities::CELLS_ONLY).present(&frame);
    let native = ReferencePresenter::new(METRICS, PROJECTIVE).present(&frame);
    let area = cells.area();
    let mut shown = 0;
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            assert_eq!(cells.provenance(Point::new(x, y)), Some(Provenance::Cell));
            if native.provenance(Point::new(x, y)) == Some(Provenance::Native) {
                shown += 1;
            }
        }
    }
    assert!(
        shown > 20,
        "the perspective draw shows natively: {shown} cells"
    );
}

/// Snapshots of each capability set presenting each kind of projection.
#[test]
fn reference_presentations() {
    for (name, projection) in projections() {
        for (label, capabilities) in [
            ("cells", PictureCapabilities::CELLS_ONLY),
            ("affine", AFFINE),
            ("pixels", PIXELS),
            ("projective", PROJECTIVE),
        ] {
            check(
                &format!("{name}_{label}"),
                capabilities,
                &prepared(capabilities, scene(projection)),
            );
        }
    }
}

/// Along a draw's edges, every pixel shows the picture where an opaque picture cell lies under
/// its centre and what lies under the draw elsewhere: no cell-aligned fringe of fallback cells
/// beside the picture, and no cell the picture covers in part left without it.
#[test]
// Pixel and cell coordinates of a small test frame: far inside every integer type.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn edges_show_the_picture_and_what_lies_under_it_at_pixel_precision() {
    let background_only = ReferencePresenter::new(METRICS, PictureCapabilities::CELLS_ONLY)
        .present(&prepared(PictureCapabilities::CELLS_ONLY, background));
    let texture = ReferenceRasterizer::default().rasterize(&card_picture(), METRICS);
    let picture = card_picture();
    let (cw, ch) = (
        u32::from(METRICS.cell_width),
        u32::from(METRICS.cell_height),
    );
    for (name, projection) in projections() {
        for capabilities in [AFFINE, PIXELS, PROJECTIVE] {
            let frame = prepared(capabilities, scene(projection));
            let draws = frame.native_pictures();
            if draws.is_empty() {
                // A projection the capabilities leave to the cells.
                assert_eq!(
                    capabilities.path(projection.class()),
                    PicturePath::Cells,
                    "{name}"
                );
                continue;
            }
            let [draw] = draws else {
                panic!("{name}: one draw");
            };
            assert!(!draw.underlays().is_empty(), "{name}: edges have underlays");
            let presented = ReferencePresenter::new(METRICS, capabilities).present(&frame);
            let visible = draw.visible();
            let mut checked = 0;
            for py in u32::from(visible.y) * ch..u32::from(visible.bottom()) * ch {
                for px in u32::from(visible.x) * cw..u32::from(visible.right()) * cw {
                    let centre = [
                        (f64::from(px) + 0.5) / f64::from(cw),
                        (f64::from(py) + 0.5) / f64::from(ch),
                    ];
                    let local = draw.mapping().local_point(centre).expect("in front");
                    let cell = Point::new(local[0].floor() as u16, local[1].floor() as u16);
                    let inside = local[0] >= 0.0
                        && local[1] >= 0.0
                        && CARD.contains(cell)
                        && picture.coverage_at(cell) == PictureCellCoverage::Opaque;
                    let expected = if inside {
                        texture.pixel(
                            (local[0] * f64::from(cw)).floor() as u32,
                            (local[1] * f64::from(ch)).floor() as u32,
                        )
                    } else {
                        background_only.image().pixel(px, py)
                    };
                    assert_eq!(
                        presented.image().pixel(px, py),
                        expected,
                        "{name} {capabilities:?}: pixel {px},{py} (local {local:?})"
                    );
                    checked += 1;
                }
            }
            assert!(checked > 0);
        }
    }
}

/// A label painted over a native draw, and an overlay occluding it, show over it.
#[test]
fn reference_presentations_of_covered_draws() {
    check(
        "covered_by_label",
        AFFINE,
        &prepared(AFFINE, |cx| {
            scene(scaled())(cx);
            cx.write_line(LocalRect::new(5, 3, 7, 1), &Line::from("covered"));
        }),
    );
    check(
        "occluded_by_overlay",
        PROJECTIVE,
        &prepared(PROJECTIVE, |cx| {
            scene(perspective())(cx);
            cx.occlude(LocalRect::new(10, 4, 8, 3));
            cx.fill(
                LocalRect::new(10, 4, 8, 3),
                " ",
                Style::new().bg(Color::White),
            );
        }),
    );
}

/// A regional frame after a frame with native draws is prepared in full, and lists the draws
/// again.
#[test]
fn regional_frames_after_native_draws_are_full() {
    let mut state = PresentationState::new(AREA);
    state.set_picture_capabilities(AFFINE);
    let first = state.prepare(Damage::Full, scene(scaled()));
    state
        .present_prepared(first, |_, _| Ok::<_, ()>(()))
        .expect("delivered");
    let region = Damage::regions([Rect::new(28, 10, 2, 1)], AREA, DamagePolicy::default());
    assert!(region.is_regional());
    let second = state
        .prepare(region, |cx| {
            scene(scaled())(cx);
            cx.write_line(LocalRect::new(28, 10, 2, 1), &Line::from("ok"));
        })
        .expect("a frame");
    assert_eq!(second.damage(), &Damage::Full);
    assert_eq!(second.native_pictures().len(), 1);
    check("regional_after_native", AFFINE, &second);
    state
        .present_prepared(Some(second), |_, _| Ok::<_, ()>(()))
        .expect("delivered");
    // Once no frame lists native draws, regional frames are regional again.
    let third = state.prepare(Damage::Full, background).expect("a frame");
    assert_eq!(third.native_pictures(), []);
    state
        .present_prepared(Some(third), |_, _| Ok::<_, ()>(()))
        .expect("delivered");
    let fourth = state
        .prepare(
            Damage::regions([Rect::new(28, 10, 2, 1)], AREA, DamagePolicy::default()),
            background,
        )
        .expect("a frame");
    assert!(fourth.damage().is_regional());
}

/// The cells where `draw` shows, as local row runs.
fn shown_runs(draw: &super::NativePicture) -> Vec<LocalRect> {
    let visible = draw.visible();
    let mut runs = Vec::new();
    for y in visible.y..visible.bottom() {
        let mut start = None;
        for x in visible.x..=visible.right() {
            let shows = x < visible.right() && draw.shows(Point::new(x, y));
            match (shows, start) {
                (true, None) => start = Some(x),
                (false, Some(from)) => {
                    runs.push(LocalRect::new(i32::from(from), i64::from(y), x - from, 1));
                    start = None;
                }
                _ => {}
            }
        }
    }
    runs
}

/// A draw staged over cells another painter resampled (a producer in another process) is the
/// draw that painter staged: same mapping, path and shown cells.
#[test]
fn a_draw_staged_over_received_cells_is_the_painted_draw() {
    for (name, projection) in projections() {
        let mut painted = Buffer::empty(AREA);
        let draws = {
            let mut frame = Frame::new(&mut painted);
            frame.set_picture_capabilities(PROJECTIVE);
            scene(projection)(&mut PaintCx::new(&mut frame));
            frame.native_pictures()
        };
        assert_eq!(draws.len(), 1, "{name}");
        let shown = shown_runs(&draws[0]);
        for capabilities in [PROJECTIVE, PictureCapabilities::CELLS_ONLY] {
            let mut received = Buffer::empty(AREA);
            let mut frame = Frame::new(&mut received);
            frame.set_picture_capabilities(capabilities);
            let mut cx = PaintCx::new(&mut frame);
            for y in AREA.y..AREA.bottom() {
                cx.copy_cells(&painted, y, AREA.x..AREA.right());
            }
            cx.stage_picture_over_cells(&card_picture(), &projection, &shown);
            let staged = frame.native_pictures();
            if capabilities == PictureCapabilities::CELLS_ONLY {
                assert_eq!(staged.len(), 0, "{name}: a cell frame stages nothing");
                continue;
            }
            assert_eq!(staged.len(), 1, "{name}");
            assert_eq!(staged[0].mapping(), draws[0].mapping(), "{name}");
            assert_eq!(staged[0].path(), draws[0].path(), "{name}");
            assert_eq!(staged[0].hidden(), draws[0].hidden(), "{name}");
        }
    }
}

/// Cells painted over a staged draw afterwards hide it there, as they hide a painted one.
#[test]
fn cells_painted_over_a_staged_draw_hide_it() {
    let mut painted = Buffer::empty(AREA);
    let draws = {
        let mut frame = Frame::new(&mut painted);
        frame.set_picture_capabilities(PROJECTIVE);
        scene(scaled())(&mut PaintCx::new(&mut frame));
        frame.native_pictures()
    };
    let shown = shown_runs(&draws[0]);
    let cell = Point::new(
        u16::try_from(shown[0].x).unwrap(),
        u16::try_from(shown[0].y).unwrap(),
    );
    let mut received = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut received);
    frame.set_picture_capabilities(PROJECTIVE);
    let mut cx = PaintCx::new(&mut frame);
    for y in AREA.y..AREA.bottom() {
        cx.copy_cells(&painted, y, AREA.x..AREA.right());
    }
    cx.stage_picture_over_cells(&card_picture(), &scaled(), &shown);
    assert!(frame.native_pictures()[0].shows(cell));
    PaintCx::new(&mut frame).set_cell(i32::from(cell.x), i64::from(cell.y), "!", Style::new());
    assert!(!frame.native_pictures()[0].shows(cell));
}
