use std::cell::Cell;

use super::{PictureCache, PictureCacheConfig, PictureCacheStats};
use crate::buffer::Buffer;
use crate::component::{
    Component, ComponentRevision, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use crate::frame::Frame;
use crate::geometry::Rect;
use crate::hit::HitRegion;
use crate::paint::{LocalRect, PaintCx};
use crate::snapshot::{frame_snapshot, track_paint_over, track_writes};
use crate::style::{Color, Style};
use crate::text::Line;

/// What a [`Label`]'s paint reads from its frame.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    Nothing,
    Cursor,
    Area,
}

/// A filled label with a hit region, whose revision the test controls.
struct Label {
    id: &'static str,
    text: String,
    /// `None`: the default (undeclared) revision.
    revision: Option<u64>,
    reads: Read,
    paints: Cell<usize>,
}

impl Label {
    fn new(id: &'static str, text: &str, revision: Option<u64>) -> Self {
        Self {
            id,
            text: text.to_owned(),
            revision,
            reads: Read::Nothing,
            paints: Cell::new(0),
        }
    }
}

impl Component for Label {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new(self.id),
            constraints.constrain(LogicalSize::new(8, 2)),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.paints.set(self.paints.get() + 1);
        let width = u16::try_from(layout.size.width).unwrap_or(0);
        let height = u16::try_from(layout.size.height).unwrap_or(0);
        match self.reads {
            Read::Nothing => {}
            Read::Cursor => {
                let _ = cx.cursor();
            }
            Read::Area => {
                let _ = cx.area();
            }
        }
        cx.fill(
            LocalRect::new(0, 0, width, height),
            " ",
            Style::new().bg(Color::Blue),
        );
        cx.write_line(
            LocalRect::new(0, 0, width, 1),
            &Line::from(self.text.as_str()),
        );
        cx.push_hit(HitRegion::new(self.id, Rect::new(0, 0, width, height)));
    }

    fn revision(&self) -> ComponentRevision {
        self.revision
            .map_or_else(ComponentRevision::default, |paint| {
                ComponentRevision::new(1, paint)
            })
    }
}

const AREA: Rect = Rect::new(0, 0, 12, 4);

fn config() -> PictureCacheConfig {
    PictureCacheConfig {
        verify: false,
        ..PictureCacheConfig::DEFAULT
    }
}

/// Paint one frame of `paint`, with `cache` lent or without a cache, and snapshot it.
fn frame(
    cache: Option<&mut Box<PictureCache>>,
    over: bool,
    paint: &dyn Fn(&mut PaintCx<'_, '_>),
) -> String {
    let mut buffer = Buffer::empty(AREA);
    if over {
        let mut frame = Frame::new(&mut buffer);
        paint(&mut PaintCx::new(&mut frame));
    }
    let mut frame = Frame::new(&mut buffer);
    if over {
        track_paint_over(&mut frame);
    } else {
        track_writes(&mut frame);
    }
    if let Some(cache) = cache {
        frame.lend_picture_cache(std::mem::take(cache));
        paint(&mut PaintCx::new(&mut frame));
        *cache = frame.take_picture_cache().expect("the cache comes back");
    } else {
        paint(&mut PaintCx::new(&mut frame));
    }
    frame_snapshot(&frame)
}

/// Paint `paint` for `frames` frames with `cache`, checking each against a plain paint.
fn run(
    cache: &mut Box<PictureCache>,
    frames: usize,
    paint: &dyn Fn(&mut PaintCx<'_, '_>),
) -> PictureCacheStats {
    for index in 0..frames {
        let plain = frame(None, false, paint);
        let cached = frame(Some(cache), false, paint);
        assert_eq!(plain, cached, "frame {index}");
    }
    cache.stats()
}

/// A dotted frame with `component` at `at`.
fn place(component: &Label, at: Rect) -> impl Fn(&mut PaintCx<'_, '_>) + '_ {
    move |cx| {
        cx.fill(LocalRect::terminal(AREA), ".", Style::new().fg(Color::Red));
        cx.paint_component(component, at);
    }
}

#[test]
fn a_stable_component_warms_up_confirms_then_draws() {
    let label = Label::new("label", "hello", Some(7));
    let mut cache = Box::new(PictureCache::with_config(config()));
    let stats = run(&mut cache, 6, &place(&label, Rect::new(2, 1, 8, 2)));
    // Frame 1 paints, 2 records, 3 confirms, 4 to 6 draw.
    assert_eq!(stats.recorded, 1, "{stats:?}");
    assert_eq!(stats.confirmed, 1, "{stats:?}");
    assert_eq!(stats.hits, 3, "{stats:?}");
    assert_eq!(stats.revision_mismatches, 0);
    assert_eq!(stats.entries, 1);
    assert!(stats.bytes > 0);
    // Six plain paints, and three of the cached frames painted.
    assert_eq!(label.paints.get(), 6 + 3);
}

#[test]
fn a_revision_change_misses_and_repaints() {
    let first = Label::new("label", "hello", Some(1));
    let second = Label::new("label", "world", Some(2));
    let mut cache = Box::new(PictureCache::with_config(config()));
    let hits = run(&mut cache, 4, &place(&first, Rect::new(0, 0, 8, 2))).hits;
    assert_eq!(hits, 1);
    let stats = run(&mut cache, 2, &place(&second, Rect::new(0, 0, 8, 2)));
    assert_eq!(
        stats.hits, hits,
        "a new revision is never drawn from the old picture"
    );
}

#[test]
fn every_key_part_misses_and_moving_does_not() {
    let label = Label::new("label", "hello", Some(1));
    let mut cache = Box::new(PictureCache::with_config(config()));
    run(&mut cache, 4, &place(&label, Rect::new(0, 0, 8, 2)));
    assert_eq!(cache.stats().hits, 1);
    // A new size.
    run(&mut cache, 1, &place(&label, Rect::new(0, 0, 7, 2)));
    // A new inherited style.
    run(&mut cache, 1, &|cx: &mut PaintCx<'_, '_>| {
        cx.with_style(Style::new().fg(Color::Green), |cx| {
            cx.paint_component(&label, Rect::new(0, 0, 7, 2));
        });
    });
    assert_eq!(cache.stats().hits, 1);
    // A new position is not a new key: the picture draws anywhere.
    let mut cache = Box::new(PictureCache::with_config(config()));
    run(&mut cache, 3, &place(&label, Rect::new(0, 0, 8, 2)));
    let stats = run(&mut cache, 1, &place(&label, Rect::new(3, 2, 8, 2)));
    assert_eq!(stats.hits, 1, "{stats:?}");
}

#[test]
fn undeclared_revisions_are_never_cached() {
    let label = Label::new("label", "hello", None);
    let mut cache = Box::new(PictureCache::with_config(config()));
    let stats = run(&mut cache, 5, &place(&label, Rect::new(0, 0, 8, 2)));
    assert_eq!(stats, PictureCacheStats::default());
    assert!(!ComponentRevision::default().is_declared());
    assert!(ComponentRevision::new(0, 0).is_declared());
    assert!(
        !ComponentRevision::new(1, 2)
            .combine(ComponentRevision::default())
            .is_declared(),
        "a container of an undeclared child is undeclared"
    );
}

#[test]
fn a_dishonest_revision_is_caught_before_anything_is_drawn() {
    // The text changes every frame; the revision never does.
    let mut cache = Box::new(PictureCache::with_config(config()));
    for index in 0..6 {
        let label = Label::new("label", &format!("frame {index}"), Some(1));
        run(&mut cache, 1, &place(&label, Rect::new(0, 0, 8, 2)));
    }
    let stats = cache.stats();
    assert_eq!(stats.hits, 0, "{stats:?}");
    assert_eq!(stats.revision_mismatches, 1, "{stats:?}");
}

#[test]
fn verifying_never_draws_and_confirms_every_reuse() {
    let label = Label::new("label", "hello", Some(1));
    let mut cache = Box::new(PictureCache::with_config(PictureCacheConfig {
        verify: true,
        ..config()
    }));
    let stats = run(&mut cache, 6, &place(&label, Rect::new(0, 0, 8, 2)));
    assert_eq!((stats.hits, stats.recorded, stats.confirmed), (0, 1, 4));
}

#[test]
fn paints_reading_staged_metadata_keep_no_picture() {
    let mut label = Label::new("label", "hello", Some(1));
    label.reads = Read::Cursor;
    let mut cache = Box::new(PictureCache::with_config(config()));
    let stats = run(&mut cache, 5, &place(&label, Rect::new(0, 0, 8, 2)));
    assert_eq!((stats.hits, stats.recorded, stats.declined), (0, 0, 1));
}

#[test]
fn a_paint_reading_its_clip_is_drawn_only_whole() {
    let mut label = Label::new("label", "hello", Some(1));
    label.reads = Read::Area;
    let mut cache = Box::new(PictureCache::with_config(config()));
    run(&mut cache, 3, &place(&label, Rect::new(0, 0, 8, 2)));
    // Cut by the frame's right edge: painted, not drawn.
    let stats = run(&mut cache, 1, &place(&label, Rect::new(6, 0, 8, 2)));
    assert_eq!(stats.hits, 0, "{stats:?}");
    let stats = run(&mut cache, 1, &place(&label, Rect::new(1, 1, 8, 2)));
    assert_eq!(stats.hits, 1, "{stats:?}");

    // One that does not read its clip is drawn cut too.
    let label = Label::new("plain", "hello", Some(1));
    let mut cache = Box::new(PictureCache::with_config(config()));
    run(&mut cache, 3, &place(&label, Rect::new(0, 0, 8, 2)));
    let stats = run(&mut cache, 1, &place(&label, Rect::new(6, 0, 8, 2)));
    assert_eq!(stats.hits, 1, "{stats:?}");
}

#[test]
fn a_frame_painted_over_its_committed_cells_paints() {
    let label = Label::new("label", "hello", Some(1));
    let mut cache = Box::new(PictureCache::with_config(config()));
    run(&mut cache, 3, &place(&label, Rect::new(0, 0, 8, 2)));
    let paint = place(&label, Rect::new(0, 0, 8, 2));
    assert_eq!(
        frame(None, true, &paint),
        frame(Some(&mut cache), true, &paint)
    );
    let stats = cache.stats();
    assert_eq!((stats.hits, stats.replay_declines), (0, 1), "{stats:?}");
}

/// Text written over whatever is under it.
struct Text;

impl Component for Text {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("text"),
            constraints.constrain(LogicalSize::new(5, 1)),
        )
    }

    fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        cx.write_line(LocalRect::new(0, 0, 5, 1), &Line::from("hello"));
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(0, 0)
    }
}

#[test]
fn text_drawn_over_painted_cells_is_drawn_only_over_the_same_cells() {
    let dots = |color: Color| {
        move |cx: &mut PaintCx<'_, '_>| {
            cx.fill(LocalRect::terminal(AREA), ".", Style::new().fg(color));
            cx.paint_component(&Text, Rect::new(0, 0, 5, 1));
        }
    };
    let mut cache = Box::new(PictureCache::with_config(config()));
    // Over the red dots the text takes their style: the picture holds what it painted over
    // them, and is drawn while they stay (frame 1 paints, 2 records, 3 confirms, 4 to 6 draw).
    let stats = run(&mut cache, 6, &dots(Color::Red));
    assert_eq!((stats.hits, stats.declined), (3, 0), "{stats:?}");
    // Over blue dots it would draw red text: it declines, paints, and is dropped; then it warms
    // up over the blue dots (backing off, as a changed key does) and is drawn again.
    let stats = run(&mut cache, 8, &dots(Color::Blue));
    assert_eq!(stats.replay_declines, 1, "{stats:?}");
    assert!(stats.hits > 3, "{stats:?}");
    assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
    // Over blank cells it is kept as a patch, and then draws over the dots exactly as it paints
    // there.
    let mut cache = Box::new(PictureCache::with_config(config()));
    run(&mut cache, 3, &|cx: &mut PaintCx<'_, '_>| {
        cx.paint_component(&Text, Rect::new(0, 0, 5, 1));
    });
    let stats = run(&mut cache, 2, &|cx: &mut PaintCx<'_, '_>| {
        cx.fill(LocalRect::terminal(AREA), ".", Style::new().fg(Color::Red));
        cx.paint_component(&Text, Rect::new(0, 1, 5, 1));
    });
    assert_eq!(stats.hits, 2, "{stats:?}");
}

/// The underlay a picture drawn over painted cells keeps counts toward its byte budget: a
/// budget that holds the picture as a patch over blank cells declines it over painted ones.
#[test]
fn an_underlay_counts_toward_the_picture_budget() {
    let over_blank = |cx: &mut PaintCx<'_, '_>| {
        cx.paint_component(&Text, Rect::new(0, 0, 5, 1));
    };
    let over_dots = |cx: &mut PaintCx<'_, '_>| {
        cx.fill(LocalRect::terminal(AREA), ".", Style::new().fg(Color::Red));
        cx.paint_component(&Text, Rect::new(0, 0, 5, 1));
    };
    let patch = run(
        &mut Box::new(PictureCache::with_config(config())),
        4,
        &over_blank,
    )
    .bytes;
    let kept = run(
        &mut Box::new(PictureCache::with_config(config())),
        4,
        &over_dots,
    )
    .bytes;
    assert!(patch > 0 && kept > patch, "{patch} then {kept}");
    let tight = PictureCacheConfig {
        budget: crate::picture::PictureBudget {
            max_bytes: patch,
            ..config().budget
        },
        ..config()
    };
    let stats = run(
        &mut Box::new(PictureCache::with_config(tight)),
        6,
        &over_blank,
    );
    assert!(stats.hits > 0, "{stats:?}");
    let stats = run(
        &mut Box::new(PictureCache::with_config(tight)),
        6,
        &over_dots,
    );
    assert_eq!((stats.hits, stats.bytes), (0, 0), "{stats:?}");
}

#[test]
fn a_confirmation_over_other_cells_starts_the_warm_up_again() {
    let mut cache = Box::new(PictureCache::with_config(config()));
    let colors = [
        Color::Red,
        Color::Red,
        Color::Blue,
        Color::Blue,
        Color::Blue,
        Color::Blue,
    ];
    for color in colors {
        run(&mut cache, 1, &move |cx: &mut PaintCx<'_, '_>| {
            cx.fill(LocalRect::terminal(AREA), ".", Style::new().fg(color));
            cx.paint_component(&Text, Rect::new(0, 0, 5, 1));
        });
    }
    // Recorded over red, its confirmation over blue is no evidence about its revision.
    let stats = cache.stats();
    assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
    assert!(stats.recorded >= 2, "{stats:?}");
}

#[test]
fn memory_is_bounded_and_eviction_is_least_recent_first() {
    let labels = [
        Label::new("a", "first", Some(1)),
        Label::new("b", "second", Some(1)),
        Label::new("c", "third", Some(1)),
    ];
    let paint = |cx: &mut PaintCx<'_, '_>| {
        for (row, label) in (0..).zip(&labels) {
            cx.paint_component(label, Rect::new(0, row, 8, 1));
        }
    };
    let mut cache = Box::new(PictureCache::with_config(config()));
    run(&mut cache, 2, &paint);
    let one = cache.stats().bytes / 3;
    assert!(one > 0);
    // Room for two: the least recently painted goes, ties in identity order ("a").
    cache.set_config(PictureCacheConfig {
        max_bytes: one * 2 + one / 2,
        ..config()
    });
    run(&mut cache, 1, &paint);
    let stats = cache.stats();
    assert!(stats.bytes <= one * 2 + one / 2, "{stats:?}");
    assert_eq!(stats.evicted, 1);
    assert!(cache.entries[&LayoutId::new("a")].picture.is_none());
    assert!(cache.entries[&LayoutId::new("b")].picture.is_some());
    // Painting only "c" makes "b" the least recent.
    cache.set_config(PictureCacheConfig {
        max_bytes: one + one / 2,
        ..config()
    });
    run(&mut cache, 1, &|cx: &mut PaintCx<'_, '_>| {
        cx.paint_component(&labels[2], Rect::new(0, 2, 8, 1));
    });
    assert!(cache.entries[&LayoutId::new("b")].picture.is_none());
    assert!(cache.entries[&LayoutId::new("c")].picture.is_some());
}

#[test]
fn idle_entries_are_dropped_and_invalidation_drops_one() {
    let label = Label::new("label", "hello", Some(1));
    let mut cache = Box::new(PictureCache::with_config(PictureCacheConfig {
        max_idle_frames: 2,
        ..config()
    }));
    run(&mut cache, 2, &place(&label, Rect::new(0, 0, 8, 2)));
    assert_eq!(cache.stats().entries, 1);
    run(&mut cache, 3, &|_: &mut PaintCx<'_, '_>| {});
    let stats = cache.stats();
    assert_eq!((stats.entries, stats.bytes, stats.evicted), (0, 0, 1));
    run(&mut cache, 2, &place(&label, Rect::new(0, 0, 8, 2)));
    cache.invalidate(&LayoutId::new("label"));
    assert_eq!((cache.stats().entries, cache.stats().bytes), (0, 0));
    cache.clear();
    assert_eq!(cache.stats(), PictureCacheStats::default());
}

#[test]
fn composition_children_are_drawn_from_the_cache() {
    use crate::composition::{Column, TextBlock};
    let column = Column::new()
        .id("column")
        .child(TextBlock::new("first line").id("first"))
        .child(TextBlock::new("second line").id("second"));
    let mut cache = Box::new(PictureCache::with_config(config()));
    let stats = run(&mut cache, 5, &|cx: &mut PaintCx<'_, '_>| {
        cx.paint_component(&column, Rect::new(0, 0, 12, 2));
    });
    // The column itself is drawn from its picture once confirmed.
    assert!(stats.hits >= 2, "{stats:?}");
    assert_eq!(stats.revision_mismatches, 0);
}

/// A borrowed component, so a test can count the paints of a child it rebuilds a parent
/// around.
struct Borrowed<'a, C = Label>(&'a C);

impl<C: Component> Component for Borrowed<'_, C> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.0.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.0.paint(layout, cx);
    }

    fn revision(&self) -> ComponentRevision {
        self.0.revision()
    }
}

#[test]
fn an_overlay_foreground_is_drawn_from_the_cache_while_its_background_changes() {
    use crate::composition::{Overlay, TextBlock};
    let foreground = Label::new("dialog", "dialog", Some(1));
    let mut cache = Box::new(PictureCache::with_config(config()));
    for index in 0..8 {
        let overlay = Overlay::new(
            TextBlock::new(format!("live {index}\nbackground")).id("live"),
            Borrowed(&foreground),
        )
        .id("overlay");
        let paint = |cx: &mut PaintCx<'_, '_>| cx.paint_component(&overlay, AREA);
        let plain = frame(None, false, &paint);
        let cached = frame(Some(&mut cache), false, &paint);
        assert_eq!(plain, cached, "frame {index}");
    }
    // The foreground paints over blank cells, so it keeps a picture of its own: every plain
    // frame paints it, the cached ones only until its picture is confirmed.
    assert!(
        foreground.paints.get() < 8 + 4,
        "{}",
        foreground.paints.get()
    );
    assert!(cache.stats().hits >= 4, "{:?}", cache.stats());
    assert_eq!(cache.stats().revision_mismatches, 0);
}

#[test]
fn a_surface_child_is_drawn_from_the_cache_while_its_border_changes() {
    use crate::chrome::Border;
    use crate::composition::Surface;
    let child = Label::new("content", "content", Some(1));
    let mut cache = Box::new(PictureCache::with_config(config()));
    for index in 0..8 {
        let color = if index % 2 == 0 {
            Color::Red
        } else {
            Color::Green
        };
        let surface = Surface::new(Borrowed(&child))
            .id("panel")
            .border(Border::rounded().style(Style::new().fg(color)));
        let paint = |cx: &mut PaintCx<'_, '_>| cx.paint_component(&surface, AREA);
        let plain = frame(None, false, &paint);
        let cached = frame(Some(&mut cache), false, &paint);
        assert_eq!(plain, cached, "frame {index}");
    }
    assert!(child.paints.get() < 8 + 4, "{}", child.paints.get());
    assert!(cache.stats().hits >= 4, "{:?}", cache.stats());
    assert_eq!(cache.stats().revision_mismatches, 0);
}

#[test]
fn text_a_surface_child_writes_over_its_fill_is_drawn_while_the_border_changes() {
    use crate::chrome::Border;
    use crate::composition::Surface;
    let child = Counted::default();
    let mut cache = Box::new(PictureCache::with_config(config()));
    for index in 0..8 {
        let color = if index % 2 == 0 {
            Color::Red
        } else {
            Color::Green
        };
        let surface = Surface::new(Borrowed(&child))
            .id("panel")
            .background(Style::new().bg(Color::Blue))
            .border(Border::rounded().style(Style::new().fg(color)));
        let paint = |cx: &mut PaintCx<'_, '_>| cx.paint_component(&surface, AREA);
        let plain = frame(None, false, &paint);
        let cached = frame(Some(&mut cache), false, &paint);
        assert_eq!(plain, cached, "frame {index}");
    }
    // The text takes the fill's background: its picture holds that, and is drawn over the same
    // fill while the border around it changes (painted, then recorded and confirmed, then drawn).
    assert!(child.paints.get() < 8 + 4, "{}", child.paints.get());
    assert!(cache.stats().hits >= 4, "{:?}", cache.stats());
    assert_eq!(cache.stats().revision_mismatches, 0);
}

/// Text written over whatever is under it, counting its paints.
#[derive(Default)]
struct Counted {
    paints: std::cell::Cell<usize>,
}

impl Component for Counted {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("counted"),
            LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or(0),
            ),
        )
    }

    fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.paints.set(self.paints.get() + 1);
        cx.write_line(LocalRect::new(0, 0, 8, 1), &Line::from("content"));
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(0, 0)
    }
}

/// A label that also registers a link and occludes a cell, for the metadata a flattened child
/// brings into its parent's recording.
struct Linked(Label);

impl Component for Linked {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.0.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.0.paint(layout, cx);
        let mut style = Style::new().fg(Color::Yellow);
        style.link = cx.link("https://example.com/a", None);
        cx.set_cell(1, 1, "L", style);
        cx.occlude(LocalRect::new(3, 1, 1, 1));
    }

    fn revision(&self) -> ComponentRevision {
        self.0.revision()
    }
}

#[test]
fn a_parent_records_its_cached_children_flattened() {
    use crate::composition::Column;
    let mut cache = Box::new(PictureCache::with_config(config()));
    for frame_number in 0..10_u64 {
        // The ticker changes on the first five frames, then the whole column is stable.
        let ticker = frame_number.min(4);
        let column = Column::new()
            .id("column")
            .child(Linked(Label::new("still", "still", Some(1))))
            .child(Label::new(
                "ticker",
                &format!("tick {ticker}"),
                Some(ticker),
            ));
        run(&mut cache, 1, &|cx: &mut PaintCx<'_, '_>| {
            cx.push_hit(HitRegion::new("under", AREA));
            cx.paint_component(&column, Rect::new(1, 0, 8, 4));
        });
    }
    let stats = cache.stats();
    // "still" is drawn on frames 3 and 4 and inside the column's recording and confirmation
    // (5 and 6); the column is drawn from frame 7.
    assert!(stats.hits >= 7, "{stats:?}");
    assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
    assert_eq!(stats.declined, 0, "{stats:?}");
}

/// A leaf that lays itself out at a fixed size whatever its constraints, and fills what it is
/// shown of itself.
struct Sized(LogicalSize, &'static str);

impl Component for Sized {
    fn layout(&self, _constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(LayoutId::new("sized"), self.0)
    }

    fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let area = cx.area();
        cx.fill(area, self.1, Style::new());
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(0, 0)
    }
}

#[test]
fn paint_component_clips_a_layout_that_ignored_its_constraints_to_its_area() {
    let area = Rect::new(1, 1, 3, 1);
    for component in [
        Sized(LogicalSize::new(0, 0), "x"),
        Sized(LogicalSize::new(12, 4), "y"),
    ] {
        // What painting it clipped to `area` produces, with and without a cache.
        let expected = frame(None, false, &|cx: &mut PaintCx<'_, '_>| {
            cx.with_child(1, 1, LocalRect::new(0, 0, 3, 1), |cx| {
                let layout =
                    component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
                component.paint(&layout, cx);
            });
        });
        assert!(expected.contains(&format!(" {s}{s}{s} ", s = component.1)));
        let paint = |cx: &mut PaintCx<'_, '_>| cx.paint_component(&component, area);
        assert_eq!(frame(None, false, &paint), expected);
        let mut cache = Box::new(PictureCache::with_config(config()));
        for _ in 0..5 {
            assert_eq!(frame(Some(&mut cache), false, &paint), expected);
        }
    }
}

/// Text that says whether its frame has a presentation clock.
struct ClockReader;

impl Component for ClockReader {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("clock"),
            constraints.constrain(LogicalSize::new(9, 1)),
        )
    }

    fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let text = if cx.clock().is_some() {
            "ANIMATING"
        } else {
            "static"
        };
        cx.write_line(LocalRect::new(0, 0, 9, 1), &Line::from(text));
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(0, 0)
    }
}

#[test]
fn a_paint_reading_an_absent_clock_is_not_drawn_once_a_clock_appears() {
    let mut cache = Box::new(PictureCache::with_config(config()));
    let paint_with = |cache: &mut Box<PictureCache>, clock: bool| {
        let mut buffer = Buffer::empty(AREA);
        let mut frame = Frame::new(&mut buffer);
        if clock {
            frame.set_clock(Some(crate::clock::PresentationClock::new(
                std::time::Instant::now(),
            )));
        }
        frame.lend_picture_cache(std::mem::take(cache));
        PaintCx::new(&mut frame).paint_component(&ClockReader, Rect::new(0, 0, 9, 1));
        *cache = frame.take_picture_cache().expect("the cache comes back");
        drop(frame);
        buffer
    };
    for _ in 0..6 {
        let buffer = paint_with(&mut cache, false);
        assert_eq!(
            buffer
                .get(crate::geometry::Point::new(0, 0))
                .map(|cell| cell.symbol.to_string())
                .as_deref(),
            Some("s")
        );
    }
    let buffer = paint_with(&mut cache, true);
    assert_eq!(
        buffer
            .get(crate::geometry::Point::new(0, 0))
            .map(|cell| cell.symbol.to_string())
            .as_deref(),
        Some("A")
    );
    let stats = cache.stats();
    assert_eq!((stats.hits, stats.recorded), (0, 0), "{stats:?}");
}

#[test]
fn content_changing_every_few_frames_stops_recording() {
    for period in 2_u64..=9 {
        let mut cache = Box::new(PictureCache::with_config(config()));
        for frame_number in 0..120_u64 {
            let phase = frame_number / period;
            let label = Label::new("label", &format!("phase {}", phase % 2), Some(phase));
            run(&mut cache, 1, &place(&label, Rect::new(0, 0, 8, 2)));
        }
        let stats = cache.stats();
        // Each period whose picture was drawn less often than it was recorded doubles the
        // streak the next recording needs: recordings never outrun draws by more than a
        // handful, and the shortest periods (no draw at all) stop recording.
        let recordings = stats.recorded + stats.confirmed;
        assert!(recordings <= stats.hits + 6, "period {period}: {stats:?}");
        if period <= 4 {
            assert!(recordings <= 6, "period {period}: {stats:?}");
        }
        assert_eq!(stats.revision_mismatches, 0, "period {period}: {stats:?}");

        // Content that then settles is still cached, and drawing resets the back-off.
        let label = Label::new("label", "settled", Some(u64::MAX));
        let frames = (1 << PictureCache::MAX_BACKOFF) + 4;
        let stats = run(&mut cache, frames, &place(&label, Rect::new(0, 0, 8, 2)));
        assert!(stats.hits > 0, "period {period}: {stats:?}");
        assert_eq!(cache.entries[&LayoutId::new("label")].wasted, 0);
    }
}

#[test]
fn verifying_backs_off_as_drawing_would() {
    for verify in [false, true] {
        let mut cache = Box::new(PictureCache::with_config(PictureCacheConfig {
            verify,
            ..config()
        }));
        for frame_number in 0..60_u64 {
            let phase = frame_number / 2;
            let label = Label::new("label", &format!("phase {}", phase % 2), Some(phase));
            run(&mut cache, 1, &place(&label, Rect::new(0, 0, 8, 2)));
        }
        let wasted = cache.entries[&LayoutId::new("label")].wasted;
        assert!(wasted > 0, "verify {verify}");
        let label = Label::new("label", "settled", Some(u64::MAX));
        run(&mut cache, 40, &place(&label, Rect::new(0, 0, 8, 2)));
        assert_eq!(
            cache.entries[&LayoutId::new("label")].wasted,
            0,
            "verify {verify}"
        );
    }
}

/// A component drawing a picture through a scale: the resampler's calls, like any paint's, are
/// recorded relative to the component, so its picture is the same wherever it is placed.
struct Scaled(crate::picture::Picture);

impl Component for Scaled {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("scaled"),
            constraints.constrain(LogicalSize::new(8, 2)),
        )
    }

    fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        cx.draw_picture_resampled(
            &self.0,
            &crate::projection::Projection::scale(0.5).unwrap(),
            crate::resample::ResampleOptions::DEFAULT,
        )
        .unwrap();
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(0, 0)
    }
}

#[test]
fn a_component_drawing_resampled_content_is_cached_while_it_moves() {
    let picture = crate::picture::PictureRecording::new(Rect::new(0, 0, 16, 4))
        .record(|cx| {
            cx.fill(
                LocalRect::new(0, 0, 16, 4),
                " ",
                Style::new().bg(Color::Blue),
            );
            cx.write_line(LocalRect::new(0, 0, 16, 1), &Line::from("silver/sales"));
            cx.write_line(LocalRect::new(0, 2, 16, 1), &Line::from("orders 1,024"));
            cx.push_hit(HitRegion::new("orders", Rect::new(0, 0, 16, 4)));
            cx.push_hit(HitRegion::new("button", Rect::new(4, 2, 6, 2)).layer(1));
        })
        .unwrap();
    let scaled = Scaled(picture);
    let mut cache = Box::new(PictureCache::with_config(config()));
    // A panning plane: a new position every frame.
    for (x, y) in [
        (0, 0),
        (3, 1),
        (1, 2),
        (4, 0),
        (2, 1),
        (0, 2),
        (4, 2),
        (1, 0),
    ] {
        run(&mut cache, 1, &|cx: &mut PaintCx<'_, '_>| {
            cx.paint_component(&scaled, Rect::new(x, y, 8, 2));
        });
    }
    let stats = cache.stats();
    assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
    assert_eq!(stats.confirmed, 1, "{stats:?}");
    assert!(stats.hits >= 4, "{stats:?}");
}

/// Record `component` at `size` through the frame's cache (when lent) and draw the picture
/// scaled to twice its width, checking it against a plain recording.
fn draw_source(
    component: &dyn Component,
    size: crate::geometry::Size,
) -> impl Fn(&mut PaintCx<'_, '_>) + '_ {
    move |cx| {
        let picture = cx
            .record_component_retained(component, size)
            .expect("fits the budget");
        let plain = cx
            .record_component(component, size)
            .expect("fits the budget");
        assert!(
            picture.same_recording(&plain),
            "a source records as a recording"
        );
        let projection = crate::projection::Projection::scale_xy(2.0, 1.0).expect("a scale");
        cx.draw_picture_projected(&picture, &projection)
            .expect("drawn");
    }
}

/// Paint `paint` for `frames` frames with `cache`, checking each against a paint without one,
/// and return how many times `label` painted in the cached frames.
fn run_sources(
    cache: &mut Box<PictureCache>,
    frames: usize,
    label: &Label,
    paint: &dyn Fn(&mut PaintCx<'_, '_>),
) -> usize {
    let mut paints = 0;
    for index in 0..frames {
        let plain = frame(None, false, paint);
        let before = label.paints.get();
        let cached = frame(Some(cache), false, paint);
        // Each frame records once more for the comparison.
        paints += label.paints.get() - before - 1;
        assert_eq!(plain, cached, "frame {index}");
    }
    paints
}

#[test]
fn a_source_is_recorded_confirmed_then_reused() {
    let label = Label::new("label", "hello", Some(7));
    let size = crate::geometry::Size::new(8, 2);
    let mut cache = Box::new(PictureCache::with_config(config()));
    let paints = run_sources(&mut cache, 6, &label, &draw_source(&label, size));
    // Frame 1 records, 2 confirms, 3 to 6 reuse: no warm-up, since drawing through a
    // projection records anyway.
    assert_eq!(paints, 2);
    let stats = cache.stats();
    assert_eq!(
        (stats.recorded, stats.confirmed, stats.hits, stats.misses),
        (1, 1, 4, 1),
        "{stats:?}"
    );
    assert_eq!((stats.entries, stats.revision_mismatches), (1, 0));
    assert!(stats.bytes > 0);
}

#[test]
fn every_source_key_part_records_again() {
    let label = Label::new("label", "hello", Some(1));
    let other = Label::new("label", "world", Some(2));
    let size = crate::geometry::Size::new(8, 2);
    let mut cache = Box::new(PictureCache::with_config(config()));
    assert_eq!(
        run_sources(&mut cache, 3, &label, &draw_source(&label, size)),
        2
    );
    // A new revision, size or inherited style records again; the old picture is never used.
    assert_eq!(
        run_sources(&mut cache, 1, &other, &draw_source(&other, size)),
        1
    );
    let narrower = crate::geometry::Size::new(7, 2);
    assert_eq!(
        run_sources(&mut cache, 1, &label, &draw_source(&label, narrower)),
        1
    );
    let inherited = |cx: &mut PaintCx<'_, '_>| {
        cx.with_style(Style::new().fg(Color::Green), |cx| {
            draw_source(&label, narrower)(cx);
        });
    };
    assert_eq!(run_sources(&mut cache, 1, &label, &inherited), 1);
    assert_eq!(cache.stats().revision_mismatches, 0);
}

#[test]
fn undeclared_sources_are_never_cached() {
    let label = Label::new("label", "hello", None);
    let size = crate::geometry::Size::new(8, 2);
    let mut cache = Box::new(PictureCache::with_config(config()));
    assert_eq!(
        run_sources(&mut cache, 4, &label, &draw_source(&label, size)),
        4
    );
    assert_eq!(cache.stats(), PictureCacheStats::default());
}

#[test]
fn verifying_records_every_source_and_a_dishonest_one_is_caught() {
    let label = Label::new("label", "hello", Some(1));
    let size = crate::geometry::Size::new(8, 2);
    let mut cache = Box::new(PictureCache::with_config(PictureCacheConfig {
        verify: true,
        ..config()
    }));
    assert_eq!(
        run_sources(&mut cache, 5, &label, &draw_source(&label, size)),
        5
    );
    let stats = cache.stats();
    assert_eq!(
        (stats.hits, stats.recorded, stats.confirmed),
        (0, 1, 4),
        "{stats:?}"
    );
    // The text changes every frame; the revision never does.
    let mut cache = Box::new(PictureCache::with_config(config()));
    for index in 0..6 {
        let label = Label::new("label", &format!("frame {index}"), Some(1));
        run_sources(&mut cache, 1, &label, &draw_source(&label, size));
    }
    let stats = cache.stats();
    assert_eq!((stats.hits, stats.revision_mismatches), (0, 1), "{stats:?}");
}

#[test]
fn a_source_reading_the_clock_is_never_reused_and_its_drawing_reads_the_clock_too() {
    let mut cache = Box::new(PictureCache::with_config(config()));
    for _ in 0..4 {
        let mut buffer = Buffer::empty(AREA);
        let mut frame = Frame::new(&mut buffer);
        frame.lend_picture_cache(std::mem::take(&mut cache));
        PaintCx::new(&mut frame)
            .record_component_retained(&ClockReader, crate::geometry::Size::new(9, 1))
            .expect("fits the budget");
        assert_ne!(frame.take_reads() & crate::frame::READ_CLOCK, 0);
        cache = frame.take_picture_cache().expect("the cache comes back");
    }
    let stats = cache.stats();
    assert_eq!(
        (stats.hits, stats.recorded, stats.declined),
        (0, 0, 4),
        "{stats:?}"
    );
}

#[test]
fn sources_are_dropped_when_idle_invalidated_or_over_the_memory_bound() {
    let label = Label::new("label", "hello", Some(1));
    let size = crate::geometry::Size::new(8, 2);
    let mut cache = Box::new(PictureCache::with_config(PictureCacheConfig {
        max_idle_frames: 2,
        ..config()
    }));
    run_sources(&mut cache, 2, &label, &draw_source(&label, size));
    assert_eq!(cache.stats().entries, 1);
    run(&mut cache, 3, &|_: &mut PaintCx<'_, '_>| {});
    let stats = cache.stats();
    assert_eq!((stats.entries, stats.bytes, stats.evicted), (0, 0, 1));
    // A painted entry and a source of one identity: invalidation drops both.
    let both = |cx: &mut PaintCx<'_, '_>| {
        cx.paint_component(&label, Rect::new(0, 2, 8, 2));
        draw_source(&label, size)(cx);
    };
    run(&mut cache, 3, &both);
    assert_eq!(cache.stats().entries, 2);
    cache.invalidate(&LayoutId::new("label"));
    assert_eq!((cache.stats().entries, cache.stats().bytes), (0, 0));
    // Over the bound, the least recently used picture goes first, a source as any other.
    let other = Label::new("other", "world", Some(1));
    run_sources(&mut cache, 2, &other, &draw_source(&other, size));
    run_sources(&mut cache, 2, &label, &draw_source(&label, size));
    let bytes = cache.stats().bytes;
    cache.set_config(PictureCacheConfig {
        max_bytes: bytes - 1,
        ..config()
    });
    run(&mut cache, 1, &|_: &mut PaintCx<'_, '_>| {});
    assert!(cache.sources[&LayoutId::new("other")].picture.is_none());
    assert!(cache.sources[&LayoutId::new("label")].picture.is_some());
}
