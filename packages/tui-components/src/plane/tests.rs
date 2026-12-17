use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use bmux_tui::geometry::Rect;

use super::*;

fn view() -> PlaneState {
    let mut state = PlaneState::default();
    state.set_viewport(Rect::new(0, 0, 100, 40));
    state
}

/// A deterministic xorshift generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// Uniform in `[0, 1)`.
    #[allow(clippy::cast_precision_loss)] // 53-bit mantissa by construction
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1_u64 << 53) as f64
    }

    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        (hi - lo).mul_add(self.unit(), lo)
    }
}

// Ported from bdag's `graph_view` tests.

#[test]
fn screen_world_round_trip() {
    let mut v = view();
    v.set_camera(PlaneCamera::new(10.0, 5.0, 0.5));
    let (sx, sy) = v.to_screen(30.0, 9.0);
    let (wx, wy) = v.to_world(sx, sy);
    assert!((wx - 30.0).abs() < 1e-9 && (wy - 9.0).abs() < 1e-9);
    assert!((sx - 60.0).abs() < 1e-9 && (sy - 22.0).abs() < 1e-9);
}

#[test]
fn anchored_zoom_keeps_the_point_under_the_pointer() {
    let mut v = view();
    let at = (80.0, 10.0);
    let before = v.to_world(at.0, at.1);
    v.zoom_by(2.0, Some(at));
    let mut now = Instant::now();
    while v.step(now) {
        now += Duration::from_millis(16);
        // Mid-animation, the anchor holds.
        let mid = v.to_world(at.0, at.1);
        assert!((mid.0 - before.0).abs() < 1e-6 && (mid.1 - before.1).abs() < 1e-6);
    }
    assert!((v.camera().zoom - 2.0).abs() < 1e-9);
    let after = v.to_world(at.0, at.1);
    assert!((after.0 - before.0).abs() < 1e-6);
}

#[test]
fn zoom_is_continuous_and_clamped() {
    let mut v = view();
    for _ in 0..200 {
        v.zoom_by(1.07, None);
    }
    assert!((v.target().zoom - ZoomLimits::DEFAULT.max).abs() < 1e-9);
    for _ in 0..400 {
        v.zoom_by(1.0 / 1.07, None);
    }
    assert!((v.target().zoom - ZoomLimits::DEFAULT.min).abs() < 1e-9);
    let target = v.target();
    v.set_target(PlaneCamera {
        zoom: 0.5,
        ..target
    });
    v.zoom_by(1.01, None);
    assert!((v.target().zoom - 0.505).abs() < 1e-9);
}

#[test]
fn animation_converges() {
    let mut v = view();
    v.pan_by(50.0, -20.0);
    let mut now = Instant::now();
    let mut frames = 0;
    while v.step(now) {
        now += Duration::from_millis(16);
        frames += 1;
        assert!(frames < 200);
    }
    assert_eq!(v.camera(), v.target());
    assert!(frames > 5, "it should glide, not jump");
}

// Beyond bdag's tests.

#[test]
fn advance_reports_the_next_frame_until_the_camera_arrives() {
    let mut v = view();
    let start = Instant::now();
    let frame = Duration::from_millis(16);
    assert_eq!(v.next_frame(start, frame), None, "at rest, no frame is due");
    assert_eq!(v.advance(start, frame), None);
    v.pan_by(30.0, 0.0);
    assert_eq!(v.next_frame(start, frame), Some(start + frame));
    let mut now = start;
    let mut frames = 0;
    while let Some(next) = v.advance(now, frame) {
        assert_eq!(next, now + frame);
        now = next;
        frames += 1;
        assert!(frames < 200);
    }
    assert!(!v.is_animating());
    // A clock-driven advance reads the frame's instant.
    v.pan_by(-30.0, 0.0);
    let clock = bmux_tui::clock::PresentationClock::new(now);
    assert_eq!(v.advance_to(clock, frame), Some(now + frame));
}

#[test]
fn a_long_dive_zooms_no_faster_than_the_speed_cap() {
    let config = PlaneConfig {
        zoom: ZoomLimits {
            min: 1e-9,
            max: 100.0,
        },
        motion: PlaneMotion {
            max_log_zoom_speed: Some(9.0),
            ..PlaneMotion::DEFAULT
        },
        ..PlaneConfig::DEFAULT
    };
    let mut capped = PlaneState::new(config);
    capped.set_viewport(Rect::new(0, 0, 100, 40));
    let mut free = PlaneState::new(PlaneConfig {
        motion: PlaneMotion::DEFAULT,
        ..config
    });
    free.set_viewport(Rect::new(0, 0, 100, 40));
    // A flight through about eighteen log-zoom units (fourteen nested quarter-scale levels).
    let target = WorldRect::new(10.0, 10.0, 1e-6, 4e-7);
    capped.focus(&target, Some(1e-8));
    free.focus(&target, Some(1e-8));
    let frame = Duration::from_millis(16);
    let mut now = Instant::now();
    let mut frames = 0;
    let mut previous = libm::log(capped.camera().zoom);
    free.step(now);
    let first_free = (libm::log(free.camera().zoom) - previous).abs();
    while capped.step(now) {
        let zoom = libm::log(capped.camera().zoom);
        assert!(
            (zoom - previous).abs() <= 0.9 + 1e-9,
            "a step never exceeds the cap over the longest step"
        );
        previous = zoom;
        now += frame;
        frames += 1;
        assert!(frames < 1_000);
    }
    assert_eq!(capped.camera(), capped.target());
    // Uncapped, the first frame covers a large share of the flight; capped it takes over a
    // second.
    assert!(first_free > 1.0, "{first_free}");
    assert!(frames > 60, "{frames}");
}

#[test]
fn late_frames_move_no_further_than_the_longest_step() {
    let mut a = view();
    let mut b = view();
    a.pan_by(80.0, 0.0);
    b.pan_by(80.0, 0.0);
    let start = Instant::now();
    a.step(start);
    b.step(start);
    a.step(start + Duration::from_millis(100));
    b.step(start + Duration::from_secs(5));
    assert_eq!(a.camera(), b.camera());
}

#[test]
fn state_round_trips_through_serde_without_transient_fields() {
    let mut v = view();
    v.zoom_by(1.6, Some((10.0, 10.0)));
    let json = serde_json::to_string(&v).expect("serialize");
    let mut back: PlaneState = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(
        back.viewport(),
        Rect::default(),
        "the viewport is layout write-back"
    );
    back.set_viewport(v.viewport());
    // JSON numbers may round the last bit; the state is otherwise complete.
    let close = |a: PlaneCamera, b: PlaneCamera| {
        (a.x - b.x).abs() < 1e-12 && (a.y - b.y).abs() < 1e-12 && (a.zoom - b.zoom).abs() < 1e-12
    };
    let now = Instant::now();
    let mut resumed = v.clone();
    resumed.step(now);
    back.step(now);
    assert!(
        close(back.camera(), resumed.camera()),
        "the anchor survives"
    );
    assert!(close(back.target(), resumed.target()));
}

#[test]
fn frame_fits_bounds_and_caps_small_content() {
    let mut v = view();
    v.frame(WorldBounds::new(0.0, 0.0, 960.0, 38.0));
    assert!((v.target().zoom - 0.1).abs() < 1e-12);
    assert_eq!((v.target().x, v.target().y), (480.0, 19.0));
    v.frame(WorldBounds::new(0.0, 0.0, 2.0, 2.0));
    assert!(
        (v.target().zoom - 1.25).abs() < 1e-12,
        "small content is not blown up"
    );
}

#[test]
fn reveal_pans_just_enough() {
    let mut v = view();
    v.reveal(&WorldRect::new(10.0, 0.0, 30.0, 4.0));
    assert_eq!(v.target(), PlaneCamera::default(), "already in view");
    v.reveal(&WorldRect::new(60.0, 0.0, 30.0, 4.0));
    // Right edge 90 plus a margin of 6 must reach the viewport's right edge at 50.
    assert!((v.target().x - 46.0).abs() < 1e-12);
    v.reveal(&WorldRect::new(-100.0, -40.0, 30.0, 4.0));
    assert!((v.target().x - (-100.0 - 6.0 + 50.0)).abs() < 1e-12);
    assert!((v.target().y - (-40.0 - 2.0 + 20.0)).abs() < 1e-12);
}

fn grid_index(columns: u64, rows: u64) -> PlaneIndex {
    let mut items = Vec::new();
    for row in 0..rows {
        for column in 0..columns {
            #[allow(clippy::cast_precision_loss)] // small test grids
            let rect = WorldRect::new(column as f64 * 44.0, row as f64 * 6.0, 30.0, 4.0);
            items.push((ItemId(row * columns + column), rect));
        }
    }
    PlaneIndex::from_items(items)
}

#[test]
fn neighbor_prefers_the_heading_and_linked_items() {
    let index = grid_index(3, 3);
    let v = view();
    let none = BTreeSet::new();
    assert_eq!(
        v.neighbor(&index, ItemId(4), Heading::Right, &none),
        Some(ItemId(5))
    );
    assert_eq!(
        v.neighbor(&index, ItemId(4), Heading::Left, &none),
        Some(ItemId(3))
    );
    assert_eq!(
        v.neighbor(&index, ItemId(4), Heading::Up, &none),
        Some(ItemId(1))
    );
    assert_eq!(
        v.neighbor(&index, ItemId(4), Heading::Down, &none),
        Some(ItemId(7))
    );
    assert_eq!(v.neighbor(&index, ItemId(5), Heading::Right, &none), None);
    let linked = BTreeSet::from([ItemId(8)]);
    assert_eq!(
        v.neighbor(&index, ItemId(4), Heading::Right, &linked),
        Some(ItemId(8))
    );
    assert_eq!(v.neighbor(&index, ItemId(99), Heading::Right, &none), None);
}

#[test]
fn hit_test_gives_small_items_a_cell() {
    let index = PlaneIndex::from_items([
        (ItemId(1), WorldRect::new(0.0, 0.0, 30.0, 4.0)),
        (ItemId(2), WorldRect::new(20.0, 0.0, 30.0, 4.0)),
    ]);
    let mut v = view();
    v.set_camera(PlaneCamera::new(25.0, 2.0, 1.0));
    // Overlap: the later item is on top.
    assert_eq!(v.item_at(&index, 50, 20), Some(ItemId(2)));
    assert_eq!(v.item_at(&index, 30, 20), Some(ItemId(1)));
    assert_eq!(v.item_at(&index, 50, 30), None);
    // Far out, an item a tenth of a row tall still takes the cell it is drawn in.
    v.set_camera(PlaneCamera::new(25.0, 2.0, 0.02));
    assert_eq!(v.item_at(&index, 50, 20), Some(ItemId(2)));
}

#[test]
fn detail_levels_follow_on_screen_size() {
    let d = DetailThresholds::DEFAULT;
    assert_eq!(d.level(30.0, 4.0, 1.0), DetailLevel::Live);
    assert_eq!(d.level(10.0, 3.0, 1.0), DetailLevel::Live);
    // Too small to reflow is never live, even at zoom 1 (bdag draws a pill or a dot).
    assert_eq!(d.level(12.0, 2.0, 1.0), DetailLevel::Label);
    assert_eq!(d.level(9.9, 3.0, 1.0), DetailLevel::Label);
    assert_eq!(d.level(10.0, 2.9, 1.0), DetailLevel::Label);
    assert_eq!(d.level(40.0, 0.79, 1.0), DetailLevel::Point);
    assert_eq!(d.level(30.0, 4.0, 0.75), DetailLevel::Reflowed);
    assert_eq!(d.level(30.0, 4.0, 2.0), DetailLevel::Reflowed);
    assert_eq!(d.level(30.0, 4.0, 0.5), DetailLevel::Label);
    assert_eq!(d.level(30.0, 4.0, 0.2), DetailLevel::Label);
    assert_eq!(d.level(30.0, 4.0, 0.19), DetailLevel::Point);
    let thumbs = DetailThresholds {
        thumbnail: Some(ScreenSize::new(6.0, 2.0)),
        live: None,
        ..d
    };
    assert_eq!(thumbs.level(30.0, 4.0, 1.0), DetailLevel::Reflowed);
    assert_eq!(thumbs.level(30.0, 4.0, 0.5), DetailLevel::Thumbnail);
    assert_eq!(thumbs.level(30.0, 4.0, 0.3), DetailLevel::Label);
    let wide = DetailThresholds {
        live: Some(0.25),
        ..d
    };
    assert_eq!(wide.level(30.0, 4.0, 0.8), DetailLevel::Live);
    assert_eq!(wide.level(30.0, 4.0, 1.25), DetailLevel::Live);
    assert_eq!(wide.level(30.0, 4.0, 1.3), DetailLevel::Reflowed);
    assert_eq!(wide.level(12.0, 2.0, 1.0), DetailLevel::Label);
}

/// Every item touching `area`, by brute force, in index order.
fn brute(index: &PlaneIndex, area: WorldBounds) -> Vec<ItemId> {
    index
        .iter()
        .filter(|(_, rect)| rect.intersects(&area))
        .map(|(id, _)| id)
        .collect()
}

#[test]
fn index_queries_match_brute_force() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut index = PlaneIndex::new(16.0);
    for id in 0..600 {
        let rect = WorldRect::new(
            rng.range(-500.0, 500.0),
            rng.range(-300.0, 300.0),
            rng.range(0.0, 60.0),
            rng.range(0.0, 12.0),
        );
        assert!(index.insert(ItemId(id), rect));
    }
    // A zone wider than the grid allows, and edits.
    assert!(index.insert(
        ItemId(1000),
        WorldRect::new(-2000.0, -2000.0, 4000.0, 4000.0)
    ));
    for id in (0..600).step_by(7) {
        let rect = WorldRect::new(rng.range(-500.0, 500.0), rng.range(-300.0, 300.0), 5.0, 5.0);
        index.insert(ItemId(id), rect);
    }
    for id in (0..600).step_by(11) {
        assert!(index.remove(ItemId(id)).is_some());
    }
    assert!(!index.insert(ItemId(5000), WorldRect::new(f64::NAN, 0.0, 1.0, 1.0)));
    for _ in 0..400 {
        let (x, y) = (rng.range(-700.0, 700.0), rng.range(-400.0, 400.0));
        let area = WorldBounds::new(x, y, x + rng.range(0.0, 300.0), y + rng.range(0.0, 100.0));
        let found: Vec<ItemId> = index.query(area).into_iter().map(|(id, _)| id).collect();
        assert_eq!(found, brute(&index, area));
    }
    // Touching edges count, and an inverted area matches brute force too.
    let rect = index.rect(ItemId(1)).expect("indexed");
    let touching = WorldBounds::new(
        rect.right(),
        rect.bottom(),
        rect.right() + 1.0,
        rect.bottom() + 1.0,
    );
    assert!(index.query(touching).iter().any(|(id, _)| *id == ItemId(1)));
    let inverted = WorldBounds::new(1.0, 1.0, 0.0, 0.0);
    let found: Vec<ItemId> = index
        .query(inverted)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(found, brute(&index, inverted));
}

#[test]
fn index_edits_compaction_and_cached_bounds_match_brute_force() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut index = PlaneIndex::new(16.0);
    for id in 0..400 {
        let rect = WorldRect::new(rng.range(-300.0, 300.0), rng.range(-200.0, 200.0), 8.0, 3.0);
        assert!(index.insert(ItemId(id), rect));
    }
    // Remove most items (compacting the orders), move some survivors, add new ones on top.
    for id in (0..400).filter(|id| id % 5 != 0) {
        assert!(index.remove(ItemId(id)).is_some());
    }
    for id in (0..400).step_by(15) {
        index.insert(
            ItemId(id),
            WorldRect::new(rng.range(-600.0, 600.0), 0.0, 2.0, 2.0),
        );
    }
    for id in 1000..1040 {
        index.insert(
            ItemId(id),
            WorldRect::new(rng.range(-50.0, 50.0), 1.0, 4.0, 4.0),
        );
    }
    let expected: Vec<ItemId> = (0..400)
        .filter(|id| id % 5 == 0)
        .chain(1000..1040)
        .map(ItemId)
        .collect();
    assert_eq!(index.iter().map(|(id, _)| id).collect::<Vec<_>>(), expected);
    assert_eq!(index.len(), expected.len());
    assert_eq!(
        index.bounds(),
        WorldBounds::union_of(index.iter().map(|(_, rect)| rect))
    );
    let mut found = Vec::new();
    for _ in 0..300 {
        let (x, y) = (rng.range(-700.0, 700.0), rng.range(-300.0, 300.0));
        let area = WorldBounds::new(x, y, x + rng.range(0.0, 900.0), y + rng.range(0.0, 400.0));
        index.query_into(area, &mut found);
        let ids: Vec<ItemId> = found.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, brute(&index, area));
        assert_eq!(found, index.query(area));
    }
    // An area holding every item examines every item and visits every bucket, as gathering
    // the buckets would.
    let all = WorldBounds::new(-1e6, -1e6, 1e6, 1e6);
    index.query_into(all, &mut found);
    let stats = index.last_query();
    assert_eq!(found.len(), index.len());
    assert_eq!(
        (stats.buckets, stats.examined, stats.matched),
        (index.bucket_count(), index.len(), index.len())
    );
    // A nested query (from inside `accept`) sees its own results.
    let nested = index.query_where(all, |rect| {
        index.query(all).len() == index.len() && rect.x > 0.0
    });
    let positive: Vec<ItemId> = index
        .iter()
        .filter(|(_, rect)| rect.x > 0.0)
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        nested.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        positive
    );
}

#[test]
// Bounds are exact unions of the items' coordinates: compared exactly on purpose.
#[allow(clippy::float_cmp)]
fn index_queries_at_the_bounds_and_cached_bounds_after_moves_are_exact() {
    let mut rng = Rng(0x0DDB_1A5E_5BAD_5EED);
    let mut index = PlaneIndex::new(16.0);
    for id in 0..120 {
        let rect = WorldRect::new(rng.range(-200.0, 200.0), rng.range(-90.0, 90.0), 7.5, 3.25);
        assert!(index.insert(ItemId(id), rect));
    }
    let all: Vec<ItemId> = index.iter().map(|(id, _)| id).collect();
    let check = |index: &PlaneIndex, area: WorldBounds| {
        let found: Vec<ItemId> = index.query(area).iter().map(|(id, _)| *id).collect();
        assert_eq!(found, brute(index, area), "{area:?}");
        found
    };
    // Exactly the bounds: the whole-plane walk, finding everything.
    let b = index.bounds();
    assert_eq!(b, WorldBounds::union_of(index.iter().map(|(_, rect)| rect)));
    assert_eq!(check(&index, b), all);
    assert_eq!(index.last_query().examined, index.len());
    // One ULP in from any side: the bucket path, still touching every item (edges inclusive).
    let sides = [
        WorldBounds::new(b.min_x.next_up(), b.min_y, b.max_x, b.max_y),
        WorldBounds::new(b.min_x, b.min_y.next_up(), b.max_x, b.max_y),
        WorldBounds::new(b.min_x, b.min_y, b.max_x.next_down(), b.max_y),
        WorldBounds::new(b.min_x, b.min_y, b.max_x, b.max_y.next_down()),
    ];
    for area in sides {
        assert!(!area.contains(&index.bounds()));
        assert_eq!(check(&index, area), all);
    }
    // A strip ending on the bounds' left edge touches the leftmost item; one ULP short, none.
    let edge = WorldBounds::new(b.min_x - 10.0, b.min_y, b.min_x, b.max_y);
    assert_ne!(check(&index, edge), Vec::<ItemId>::new());
    let short = WorldBounds::new(b.min_x - 10.0, b.min_y, b.min_x.next_down(), b.max_y);
    assert_eq!(check(&index, short), Vec::<ItemId>::new());
    // One ULP out on every side: still the whole plane.
    let grown = WorldBounds::new(
        b.min_x.next_down(),
        b.min_y.next_down(),
        b.max_x.next_up(),
        b.max_y.next_up(),
    );
    assert_eq!(check(&index, grown), all);
    // Moving the item at each extreme inward shrinks the cached bounds; moving it back grows
    // them again, and moving it in place keeps them.
    for side in 0..4 {
        let b = index.bounds();
        let (id, rect) = index
            .iter()
            .find(|(_, r)| match side {
                0 => r.x == b.min_x,
                1 => r.y == b.min_y,
                2 => r.right() == b.max_x,
                _ => r.bottom() == b.max_y,
            })
            .expect("an item on every edge");
        assert!(index.insert(id, WorldRect::new(0.0, 0.0, rect.width, rect.height)));
        let moved = index.bounds();
        assert_eq!(
            moved,
            WorldBounds::union_of(index.iter().map(|(_, rect)| rect))
        );
        assert_ne!(moved, b, "side {side}");
        assert_eq!(check(&index, moved).len(), index.len());
        assert!(index.insert(id, rect));
        assert_eq!(index.bounds(), b, "side {side}");
        assert_eq!(check(&index, b), all);
        assert!(index.insert(id, rect));
        assert_eq!(index.bounds(), b);
    }
}

#[test]
fn camera_queries_match_brute_force() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let index = grid_index(40, 60);
    for _ in 0..200 {
        let mut v = view();
        v.set_camera(PlaneCamera::new(
            rng.range(-100.0, 1900.0),
            rng.range(-50.0, 400.0),
            rng.range(0.004, 3.0),
        ));
        let area = v.visible_world();
        assert_eq!(v.visible(&index), brute(&index, area));
        let (sx, sy) = (rng.next() % 100, rng.next() % 40);
        let (sx, sy) = (
            u16::try_from(sx).expect("small"),
            u16::try_from(sy).expect("small"),
        );
        let zoom = v.camera().zoom;
        let (wx, wy) = v.to_world(f64::from(sx) + 0.5, f64::from(sy) + 0.5);
        let pad = 0.5 / zoom;
        let expected = index
            .iter()
            .filter(|(_, n)| {
                let pad_y = if zoom * n.height < 1.0 { pad } else { 0.0 };
                wx >= n.x - pad
                    && wx <= n.x + n.width + pad
                    && wy >= n.y - pad_y
                    && wy <= n.y + n.height + pad_y
            })
            .map(|(id, _)| id)
            .last();
        assert_eq!(v.item_at(&index, sx, sy), expected);
    }
}

#[test]
fn queries_examine_what_is_on_screen_not_the_whole_plane() {
    // 100 000 items; a viewport at reading zoom shows a few dozen.
    let index = grid_index(250, 400);
    assert_eq!(index.len(), 100_000);
    let mut v = view();
    v.set_camera(PlaneCamera::new(5000.0, 1200.0, 1.0));
    let visible = v.visible(&index);
    let stats = index.last_query();
    assert_eq!(stats.matched, visible.len());
    assert!(
        !visible.is_empty() && visible.len() < 60,
        "{}",
        visible.len()
    );
    assert!(stats.examined <= 4 * visible.len().max(16), "{stats:?}");
    assert!(stats.buckets < 64, "{stats:?}");
    // Hit testing examines a handful.
    let _ = v.item_at(&index, 50, 20);
    assert!(index.last_query().examined < 16, "{:?}", index.last_query());
}

#[test]
fn overview_layout_maps_cells_to_world_points() {
    let bounds = WorldBounds::new(0.0, 0.0, 1000.0, 100.0);
    let viewport = Rect::new(0, 0, 120, 40);
    let visible = WorldBounds::new(0.0, 0.0, 120.0, 40.0);
    let layout = OverviewLayout::compute(bounds, visible, viewport, &OverviewConfig::DEFAULT)
        .expect("shown");
    assert_eq!(layout.rect().right(), 119);
    assert_eq!(layout.rect().y, 1);
    let inner = layout.inner();
    assert_eq!(
        layout.jump(inner.x, inner.y).0,
        1000.0 * 0.5 / f64::from(inner.width)
    );
    assert_eq!(layout.jump(0, 0), (0.0, 0.0), "clamped to the bounds");
    assert_eq!(layout.jump(u16::MAX, u16::MAX), (1000.0, 100.0));
    assert!(layout.contains(inner.x, inner.y));
    assert!(!layout.contains(0, 0));
    // Everything in view, or a small viewport: no overview.
    assert!(
        OverviewLayout::compute(
            bounds,
            WorldBounds::new(-1.0, -1.0, 1001.0, 101.0),
            viewport,
            &OverviewConfig::DEFAULT
        )
        .is_none()
    );
    assert!(
        OverviewLayout::compute(
            bounds,
            visible,
            Rect::new(0, 0, 49, 40),
            &OverviewConfig::DEFAULT
        )
        .is_none()
    );
}

#[test]
fn a_shaded_overview_shades_density_and_keeps_a_small_outline() {
    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::Point;
    use bmux_tui::paint::PaintCx;
    use bmux_tui::style::{Color, Style};

    use crate::theme::ComponentTheme;

    let bounds = WorldBounds::new(0.0, 0.0, 200.0, 40.0);
    let viewport = Rect::new(0, 0, 120, 40);
    // A deep zoom: the visible region is far smaller than a cell of the map.
    let visible = WorldBounds::new(100.0, 20.0, 100.5, 20.25);
    let layout = OverviewLayout::compute(bounds, visible, viewport, &OverviewConfig::DEFAULT)
        .expect("shown");
    let tone = Color::Rgb(250, 100, 100);
    // A solid block on the left and one tiny item on the right.
    let items = [
        OverviewItem::new(
            WorldRect::new(0.0, 0.0, 60.0, 40.0),
            OverviewEmphasis::Normal,
        )
        .tone(Some(tone)),
        OverviewItem::new(
            WorldRect::new(180.0, 0.0, 1.0, 1.0),
            OverviewEmphasis::Normal,
        ),
    ];
    let mut styles = PlaneStyles::from(ComponentTheme::opaque_dark()).overview;
    styles.background = Style::new().bg(Color::Rgb(20, 20, 20));
    styles.item = Style::new().fg(Color::Rgb(200, 200, 200));
    styles.viewport = Style::new().fg(Color::Rgb(0, 200, 250));
    let mut buffer = Buffer::empty(viewport);
    let mut frame = Frame::new(&mut buffer);
    layout.paint_shaded(
        &mut PaintCx::new(&mut frame),
        items,
        [],
        visible,
        &styles,
        &OverviewShading::DEFAULT,
    );
    let inner = layout.inner();
    let cell = |x: u16, y: u16| frame.buffer().get(Point::new(x, y)).expect("on screen");
    let rgb = |color: Option<Color>| color.and_then(Color::approximate_rgb).expect("rgb");
    // Covered cells are a full shade toward the tone; empty ones the background.
    let covered = cell(inner.x, inner.y);
    assert_eq!(covered.symbol.as_str(), " ");
    let shade = rgb(covered.style.bg);
    assert!(shade.r > 200 && shade.g < 120, "{shade:?}");
    let empty = cell(inner.x + inner.width / 2 - 4, inner.bottom() - 1);
    assert_eq!(rgb(empty.style.bg), bmux_color::Rgb::new(20, 20, 20));
    // The tiny item still shows, fainter, in the item colour.
    // A small positive cell offset.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let x = inner.x + (layout.scale() * 180.0) as u16;
    let faint = cell(x, inner.y).style;
    let faint = rgb(faint.fg.or(faint.bg));
    assert!(faint.r > 20 && faint.r < 200, "{faint:?}");
    // The outline is drawn at least two cells wide however small the visible region.
    let outline: Vec<_> = (inner.y..inner.bottom())
        .flat_map(|y| (inner.x..inner.right()).map(move |x| (x, y)))
        .filter(|&(x, y)| cell(x, y).style.fg == Some(Color::Rgb(0, 200, 250)))
        .collect();
    assert!(outline.len() >= 2, "{outline:?}");
    // Without an RGB background the overview is drawn dotted.
    styles.background = Style::new().bg(Color::Default);
    let mut buffer = Buffer::empty(viewport);
    let mut frame = Frame::new(&mut buffer);
    layout.paint_shaded(
        &mut PaintCx::new(&mut frame),
        items,
        [],
        visible,
        &styles,
        &OverviewShading::DEFAULT,
    );
    let dotted = frame
        .buffer()
        .get(Point::new(inner.x, inner.y))
        .expect("on screen");
    assert_eq!(dotted.symbol.as_str(), "⣿");
}

#[test]
fn zoom_control_hits_buttons_and_track() {
    let control = ZoomControl::DEFAULT;
    let viewport = Rect::new(0, 0, 80, 20);
    let layout = control.layout(viewport, 1.0).expect("fits");
    assert_eq!(layout.rect().width, 2 + 14 + 2 + 5);
    assert_eq!(layout.rect().right(), 79);
    assert_eq!(layout.rect().y, 19);
    let minus = layout.zoom_out();
    let plus = layout.zoom_in();
    assert_eq!(layout.hit(minus.x, minus.y), Some(ZoomControlHit::ZoomOut));
    assert_eq!(layout.hit(plus.x + 1, plus.y), Some(ZoomControlHit::ZoomIn));
    let track = layout.track();
    let Some(ZoomControlHit::Track(low)) = layout.hit(track.x, track.y) else {
        panic!("track");
    };
    let Some(ZoomControlHit::Track(high)) = layout.hit(track.right() - 1, track.y) else {
        panic!("track");
    };
    assert!((low - 0.004).abs() < 1e-12 && (high - 3.0).abs() < 1e-12);
    assert_eq!(layout.hit(layout.label().x, layout.label().y), None);
    assert!(control.layout(Rect::new(0, 0, 25, 3), 1.0).is_none());
}

/// A hovered card drawn wider than its world rectangle reports the widened cells, and the
/// interaction controller hits the item there.
#[test]
fn widened_hover_is_reported_and_hit() {
    use std::collections::BTreeMap;

    use bmux_tui::buffer::Buffer;
    use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::Point;
    use bmux_tui::paint::PaintCx;

    use super::{
        ItemEmphasis, ItemRole, Plane, PlaneCamera, PlaneController, PlaneInputContext, PlaneItem,
        PlaneOutcome, PlaneStyles,
    };
    use crate::theme::ComponentTheme;

    let id = ItemId(1);
    let rect = WorldRect::new(0.0, 0.0, 12.0, 4.0);
    let mut item = PlaneItem::new(id, rect, "short");
    item.expanded_label = Some("a much longer name than the card".into());
    item.emphasis = ItemEmphasis {
        role: ItemRole::Hovered,
        hovered: true,
        ..ItemEmphasis::default()
    };
    let items = BTreeMap::from([(id, item)]);
    let mut index = PlaneIndex::default();
    index.insert(id, rect);
    let viewport = Rect::new(0, 0, 80, 20);
    let mut state = PlaneState::default();
    state.set_viewport(viewport);
    state.set_camera(PlaneCamera::new(6.0, 2.0, 1.0));
    let mut buffer = Buffer::empty(viewport);
    let paint = {
        let mut frame = Frame::new(&mut buffer);
        Plane::new(
            &items,
            &index,
            PlaneStyles::from(ComponentTheme::opaque_dark()),
        )
        .paint(&mut PaintCx::new(&mut frame), &mut state, viewport)
    };
    let [expanded] = paint.expanded[..] else {
        panic!("the hovered card is widened: {:?}", paint.expanded);
    };
    assert_eq!(expanded.id, id);
    assert!(expanded.rect.width > 12, "{expanded:?}");
    // A click on the widened part, right of the world rectangle, hits the item.
    let x = expanded.rect.right() - 2;
    let y = expanded.rect.y + 1;
    let context = PlaneInputContext::new(&index).expanded(&paint.expanded);
    let mut controller = PlaneController::default();
    let now = std::time::Instant::now();
    let mut clicked = None;
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let response = controller.handle_mouse(
            &MouseEvent::new(kind, Point::new(x, y)),
            &mut state,
            &context,
            now,
        );
        if let PlaneOutcome::Click { item, .. } = response.outcome {
            clicked = Some(item);
        }
    }
    assert_eq!(clicked, Some(id));
}

/// A hovered pill widened over the selection: the pill's hit region covers its widened cells,
/// and the selection, painted after it, is reported after it with its own cells, so the
/// pointer hits the selection where it is drawn on top and the pill on the rest of its widening.
#[test]
fn what_is_drawn_over_a_widened_pill_is_hit_on_top() {
    use std::collections::BTreeMap;

    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;
    use bmux_tui::paint::PaintCx;

    use super::{
        ExpandedItem, ItemEmphasis, ItemRole, Plane, PlaneCamera, PlaneController,
        PlaneInputContext, PlaneItem, PlaneOptions, PlaneStyles,
    };
    use crate::theme::ComponentTheme;

    let (hovered, selected, other) = (ItemId(1), ItemId(2), ItemId(3));
    let mut pill = PlaneItem::new(hovered, WorldRect::new(0.0, 0.0, 8.0, 1.0), "short");
    pill.expanded_label = Some("a much longer name than the pill".into());
    pill.emphasis = ItemEmphasis {
        role: ItemRole::Hovered,
        hovered: true,
        ..ItemEmphasis::default()
    };
    let mut selection = PlaneItem::new(selected, WorldRect::new(12.0, 0.0, 8.0, 1.0), "chosen");
    selection.emphasis.role = ItemRole::Selected;
    // Elsewhere: not drawn over the widening, so not reported.
    let far = PlaneItem::new(other, WorldRect::new(0.0, 4.0, 8.0, 1.0), "other");
    let items = BTreeMap::from([(hovered, pill), (selected, selection), (other, far)]);
    let index = PlaneIndex::from_items(items.values().map(|item| (item.id, item.rect)));
    let viewport = Rect::new(0, 0, 80, 20);
    let mut state = PlaneState::default();
    state.set_viewport(viewport);
    state.set_camera(PlaneCamera::new(20.0, 2.0, 1.0));
    let mut buffer = Buffer::empty(viewport);
    let (paint, hits) = {
        let mut frame = Frame::new(&mut buffer);
        let paint = Plane::new(
            &items,
            &index,
            PlaneStyles::from(ComponentTheme::opaque_dark()),
        )
        .options(PlaneOptions {
            overview: None,
            zoom_control: None,
            ..PlaneOptions::DEFAULT
        })
        .paint(&mut PaintCx::new(&mut frame), &mut state, viewport);
        let hits: Vec<(String, Rect)> = frame
            .hits()
            .regions()
            .iter()
            .map(|r| (r.id.as_str().to_owned(), r.area))
            .collect();
        (paint, hits)
    };
    let screen = |item: ItemId| {
        let rect = index.rect(item).expect("indexed");
        let (x, y) = state.to_screen(rect.x, rect.y);
        // Test coordinates are small and on screen.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cell = (x.floor() as u16, y.floor() as u16);
        cell
    };
    let (x0, y) = screen(hovered);
    let (sx, _) = screen(selected);
    // The pill grows to its name plus two columns; the selection keeps its eight.
    let widened = Rect::new(x0, y, 34, 1);
    let chosen = Rect::new(sx, y, 8, 1);
    assert_eq!(
        paint.expanded,
        [
            ExpandedItem::new(hovered, widened),
            ExpandedItem::new(selected, chosen),
        ]
    );
    // Hit regions in paint order: the widened pill's covers its widened cells.
    let item_hits: Vec<_> = hits
        .iter()
        .filter(|(id, _)| id.contains(".item."))
        .cloned()
        .collect();
    assert_eq!(
        item_hits,
        [
            ("plane.item.3".to_owned(), Rect::new(x0, y + 4, 8, 1)),
            ("plane.item.1".to_owned(), widened),
            ("plane.item.2".to_owned(), chosen),
        ]
    );
    let context = PlaneInputContext::new(&index).expanded(&paint.expanded);
    let controller = PlaneController::default();
    let at = |x: u16| controller.item_at(&state, &context, x, y);
    assert_eq!(at(sx + 2), Some(selected));
    assert_eq!(at(sx + 10), Some(hovered));
    assert_eq!(at(x0 + 1), Some(hovered));
}

#[test]
fn the_camera_projection_is_its_mapping_bit_for_bit() {
    use bmux_tui::projection::{Projection, ProjectionClass};
    let viewports = [
        Rect::new(0, 0, 200, 60),
        Rect::new(3, 1, 77, 23),
        Rect::new(10, 4, 1, 1),
    ];
    let cameras = [
        PlaneCamera::new(0.0, 0.0, 1.0),
        PlaneCamera::new(12.3, -7.75, 1.0),
        PlaneCamera::new(1_234.567, 89.1, 0.01),
        PlaneCamera::new(-0.1, 0.3, 0.37),
        PlaneCamera::new(5_000.0, 4_000.0, 4.5),
    ];
    let points = [
        (0.0, 0.0),
        (0.1, 0.2),
        (-17.3, 41.9),
        (1_234.567, 89.1),
        (99_999.25, -3.5e4),
    ];
    for viewport in viewports {
        for camera in cameras {
            let mut state = PlaneState::default();
            state.set_viewport(viewport);
            state.config.zoom = ZoomLimits {
                min: 0.001,
                max: 100.0,
            };
            state.set_camera(camera);
            let projection = state.projection().unwrap();
            for (x, y) in points {
                let (sx, sy) = state.to_screen(x, y);
                let [px, py] = projection.apply([x, y]);
                assert_eq!((sx.to_bits(), sy.to_bits()), (px.to_bits(), py.to_bits()));
                let drawn = WorldToScreen::to_screen(&projection, x, y);
                assert_eq!(
                    (drawn.0.to_bits(), drawn.1.to_bits()),
                    (sx.to_bits(), sy.to_bits())
                );
                let (wx, wy) = state.to_world(x, y);
                let [ix, iy] = projection.apply_inverse([x, y]);
                assert_eq!((wx.to_bits(), wy.to_bits()), (ix.to_bits(), iy.to_bits()));
            }
        }
    }
    // A camera at zoom 1 on whole cells is a whole-cell translation.
    let mut state = PlaneState::default();
    state.set_viewport(Rect::new(0, 0, 200, 60));
    state.set_camera(PlaneCamera::new(10.0, 5.0, 1.0));
    let projection: Projection = state.projection().unwrap();
    assert_eq!(projection.class(), ProjectionClass::IntegerTranslate);
    assert_eq!(projection.translation(), Some([90, 25]));
}

/// A plane shading by density draws its overview shaded from `OVERVIEW_SHADING_THRESHOLD`
/// items and dotted below; by default, or asking for dots, it is dotted at any size.
#[test]
fn planes_shading_by_density_shade_large_overviews() {
    use std::collections::BTreeMap;

    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::Point;
    use bmux_tui::paint::PaintCx;

    use super::{OVERVIEW_SHADING_THRESHOLD, Plane, PlaneCamera, PlaneItem, PlaneStyles};
    use crate::theme::ComponentTheme;

    // Whether the overview `count` items draw (with no choice, shading by density, or dotted)
    // holds half-block shading, and how many Braille dots it holds.
    #[derive(Clone, Copy)]
    enum Choice {
        Default,
        Dense,
        Dotted,
    }
    let overview = |count: usize, choice: Choice| {
        let columns = 40;
        let items: BTreeMap<ItemId, PlaneItem> = (0..count)
            .map(|index| {
                let id = ItemId(u64::try_from(index).expect("small"));
                let (column, row) = (index % columns, index / columns);
                let rect = WorldRect::new(
                    f64::from(u32::try_from(column).expect("small")) * 10.0,
                    f64::from(u32::try_from(row).expect("small")) * 3.0,
                    8.0,
                    1.0,
                );
                (id, PlaneItem::new(id, rect, "item"))
            })
            .collect();
        let index = PlaneIndex::from_items(items.values().map(|item| (item.id, item.rect)));
        let viewport = Rect::new(0, 0, 120, 40);
        let mut state = PlaneState::default();
        state.set_viewport(viewport);
        state.set_camera(PlaneCamera::new(20.0, 5.0, 1.0));
        let mut buffer = Buffer::empty(viewport);
        let mut frame = Frame::new(&mut buffer);
        let plane = Plane::new(
            &items,
            &index,
            PlaneStyles::from(ComponentTheme::opaque_dark()),
        );
        let plane = match choice {
            Choice::Default => plane,
            Choice::Dense => plane.overview_shaded_when_dense(),
            Choice::Dotted => plane.overview_dotted(),
        };
        let paint = plane.paint(&mut PaintCx::new(&mut frame), &mut state, viewport);
        let inner = paint.overview.expect("an overview").inner();
        let symbols: Vec<String> = (inner.y..inner.bottom())
            .flat_map(|y| (inner.x..inner.right()).map(move |x| Point::new(x, y)))
            .map(|cell| {
                frame
                    .buffer()
                    .get(cell)
                    .expect("on screen")
                    .symbol
                    .as_str()
                    .to_owned()
            })
            .collect();
        let braille = symbols
            .iter()
            .filter(|symbol| {
                symbol
                    .chars()
                    .next()
                    .is_some_and(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
            })
            .count();
        (symbols.iter().any(|symbol| symbol == "▀"), braille)
    };
    let large = OVERVIEW_SHADING_THRESHOLD + 176;
    let (shaded, _) = overview(large, Choice::Dense);
    assert!(shaded, "a large plane shading by density is shaded");
    let (shaded, braille) = overview(OVERVIEW_SHADING_THRESHOLD - 1, Choice::Dense);
    assert!(!shaded && braille > 0, "a smaller plane keeps the dots");
    let (shaded, braille) = overview(large, Choice::Default);
    assert!(!shaded && braille > 0, "the default is dots at any size");
    let (shaded, braille) = overview(large, Choice::Dotted);
    assert!(!shaded && braille > 0, "asked for dots");
}
