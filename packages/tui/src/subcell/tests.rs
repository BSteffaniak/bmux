use super::*;
use crate::buffer::Buffer;
use crate::frame::Frame;
use crate::geometry::{Point, Rect};
use crate::style::Color;

/// The dot containing coordinate `v`.
fn floor(v: f64) -> i64 {
    // Test coordinates are small.
    #[allow(clippy::cast_possible_truncation)]
    let dot = v.floor() as i64;
    dot
}

/// The center coordinate of dot `p`.
fn center(p: i64) -> f64 {
    // Test dots are small.
    #[allow(clippy::cast_precision_loss)]
    let center = p as f64 + 0.5;
    center
}

/// No dots.
const NONE: [(i64, i64); 0] = [];

fn ink() -> SubcellInk {
    SubcellInk::new(Style::new())
}

/// Every set dot, row by row.
fn dots(raster: &SubcellRaster) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    for py in 0..raster.dot_height() {
        for px in 0..raster.dot_width() {
            if raster.dot_at(px, py) {
                out.push((px, py));
            }
        }
    }
    out
}

fn rows(raster: &SubcellRaster) -> Vec<String> {
    (0..raster.height())
        .map(|y| {
            (0..raster.width())
                .map(|x| raster.glyph(x, y).map_or(' ', |(glyph, _)| glyph))
                .collect()
        })
        .collect()
}

#[test]
fn allocation_follows_the_viewport_not_the_drawing() {
    let mut raster = SubcellRaster::new(40, 12, SubcellMode::Braille);
    assert_eq!(raster.cell_count(), 40 * 12);
    assert_eq!((raster.dot_width(), raster.dot_height()), (80, 48));
    raster.line((-1e12, -3e11), (1e12, 4e11), ink());
    raster.cubic([(-1e9, 5.0), (-5e8, 1e9), (5e8, -1e9), (1e9, 20.0)], ink());
    raster.circle((1e9, 1e9), 1e9 - 10.0, false, ink());
    raster.dot_line((i64::MIN / 4, 3), (i64::MAX / 4, 3), ink());
    assert_eq!(raster.cell_count(), 40 * 12);

    assert_eq!(
        SubcellRaster::new(3, 2, SubcellMode::Quadrant).dot_width(),
        6
    );
    assert_eq!(
        SubcellRaster::new(3, 2, SubcellMode::Quadrant).dot_height(),
        4
    );
    assert_eq!(
        SubcellRaster::new(3, 2, SubcellMode::HalfBlock).dot_width(),
        3
    );
    assert_eq!(
        SubcellRaster::new(3, 2, SubcellMode::HalfBlock).dot_height(),
        4
    );
    assert_eq!(
        SubcellRaster::new(0, 0, SubcellMode::Braille).cell_count(),
        0
    );
}

#[test]
fn far_off_endpoints_clip_to_the_same_visible_stroke() {
    // A horizontal line through the raster: its visible dots are the whole dot row, however far
    // away its endpoints are.
    for far in [20.0, 1e3, 1e9, 1e15, 1e19, 1e300, f64::MAX] {
        let mut raster = SubcellRaster::new(10, 3, SubcellMode::Braille);
        raster.line((-far, 5.5), (far, 5.5), ink());
        let expected: Vec<_> = (0..20).map(|px| (px, 5)).collect();
        assert_eq!(dots(&raster), expected, "endpoints at ±{far}");
    }
    // A diagonal clipped on both ends keeps the exact slope of the unclipped one.
    let mut near = SubcellRaster::new(10, 3, SubcellMode::Braille);
    near.line((-4.0, -2.0), (24.0, 12.0), ink());
    let mut far = SubcellRaster::new(10, 3, SubcellMode::Braille);
    far.line((-4.0e6, -2.0e6), (4.0e6, 2.0e6), ink());
    let on_line = |raster: &SubcellRaster| {
        dots(raster)
            .into_iter()
            .all(|(px, py)| (py - px / 2).abs() <= 1)
    };
    assert!(on_line(&near) && on_line(&far));
    assert!(dots(&far).len() >= 18, "{:?}", dots(&far));
    // Entirely off the raster: nothing, and cheaply.
    let mut raster = SubcellRaster::new(10, 3, SubcellMode::Braille);
    raster.line((-1e15, -50.0), (1e15, -50.0), ink());
    raster.line((30.0, -1e15), (30.0, 1e15), ink());
    raster.line((f64::NAN, 1.0), (3.0, 1.0), ink());
    raster.line((f64::INFINITY, 1.0), (3.0, 1.0), ink());
    assert_eq!(dots(&raster), NONE);
}

#[test]
fn parametric_clipping_differs_only_for_clipped_segments() {
    let parametric =
        || SubcellRaster::new(10, 3, SubcellMode::Braille).line_clip(SubcellLineClip::Parametric);
    // On the raster: both policies draw the same dots.
    for (a, b) in [
        ((0.2, 0.7), (19.9, 11.1)),
        ((17.5, 0.1), (0.5, 11.9)),
        ((3.3, 3.3), (3.6, 3.9)),
        ((-0.5, 5.5), (20.5, 5.5)),
    ] {
        let mut snapped = SubcellRaster::new(10, 3, SubcellMode::Braille);
        snapped.line(a, b, ink());
        let mut other = parametric();
        other.line(a, b, ink());
        assert_eq!(dots(&snapped), dots(&other), "{a:?} → {b:?}");
    }
    // Clipped: the samples still follow the original segment, sampled over its visible part.
    let mut raster = parametric();
    raster.line((-40.0, -20.0), (60.0, 30.0), ink());
    let drawn = dots(&raster);
    assert!(drawn.len() >= 18, "{drawn:?}");
    assert!(
        drawn.iter().all(|&(px, py)| (py - px / 2).abs() <= 1),
        "{drawn:?}"
    );
    // Entirely off, or not finite: nothing.
    let mut raster = parametric();
    raster.line((-1e15, -50.0), (1e15, -50.0), ink());
    raster.line((f64::NAN, 1.0), (3.0, 1.0), ink());
    raster.line((-f64::MAX, 1.0), (f64::MAX, 1.0), ink());
    assert_eq!(dots(&raster), NONE);
}

/// A segment inside the raster grown by one dot (edges included) is sampled whole under both
/// clippings: the dots under `a + (b - a) * s / steps` for every step.
#[test]
fn unclipped_segments_set_the_dots_under_their_samples() {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = |range: f64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        // Small test values convert exactly.
        #[allow(clippy::cast_precision_loss)]
        let unit = (state % 1024) as f64 / 1024.0;
        unit.mul_add(range, -1.0)
    };
    let (w, h) = (20.0, 12.0);
    let mut segments: Vec<_> = (0..200)
        .map(|_| {
            (
                (next(w + 2.0), next(h + 2.0)),
                (next(w + 2.0), next(h + 2.0)),
            )
        })
        .collect();
    // On the grown raster's edges and corners.
    segments.extend([
        ((-1.0, -1.0), (w + 1.0, h + 1.0)),
        ((-1.0, 5.5), (w + 1.0, 5.5)),
        ((3.5, -1.0), (3.5, h + 1.0)),
        ((w + 1.0, -1.0), (-1.0, h + 1.0)),
    ]);
    for (a, b) in segments {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        // Test steps are small.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let steps = (dx.abs().max(dy.abs()) * 1.2).ceil().max(1.0) as u64;
        let mut expected = SubcellRaster::new(10, 3, SubcellMode::Braille);
        for s in 0..=steps {
            // Test steps are small.
            #[allow(clippy::cast_precision_loss)]
            let t = s as f64 / steps as f64;
            expected.dot(floor(dx.mul_add(t, a.0)), floor(dy.mul_add(t, a.1)), ink());
        }
        for clip in [SubcellLineClip::Snapped, SubcellLineClip::Parametric] {
            let mut raster = SubcellRaster::new(10, 3, SubcellMode::Braille).line_clip(clip);
            raster.line(a, b, ink());
            assert_eq!(
                dots(&raster),
                dots(&expected),
                "{a:?} → {b:?} under {clip:?}"
            );
        }
    }
}

/// A stroke draws exactly what the raster's own methods draw in its ink, priorities included.
#[test]
fn a_stroke_draws_what_the_raster_methods_draw() {
    let low = SubcellInk::new(Style::new().fg(Color::Red)).priority(1);
    let high = SubcellInk::new(Style::new().fg(Color::Blue)).priority(5);
    let curve = [(0.5, 0.5), (8.0, 0.5), (4.0, 11.5), (19.5, 11.5)];
    let points = [(0.5, 11.5), (10.0, 2.0), (19.5, 6.0)];
    let mut direct = SubcellRaster::new(10, 3, SubcellMode::Braille);
    direct.line((0.0, 6.0), (20.0, 6.0), high);
    direct.cubic(curve, low);
    direct.polyline(&points, low);
    direct.line((-5.0, -5.0), (25.0, 17.0), low);
    let mut stroked = SubcellRaster::new(10, 3, SubcellMode::Braille);
    stroked.stroke(high).line((0.0, 6.0), (20.0, 6.0));
    let mut pen = stroked.stroke(low);
    pen.cubic(curve);
    pen.polyline(&points);
    pen.line((-5.0, -5.0), (25.0, 17.0));
    assert_eq!(stroked, direct);
    assert!(dots(&direct).len() > 40);
}

#[test]
fn dot_lines_clip_far_off_endpoints() {
    let mut raster = SubcellRaster::new(10, 3, SubcellMode::Braille);
    raster.dot_line((-1_000_000_000_000, 4), (1_000_000_000_000, 4), ink());
    let expected: Vec<_> = (0..20).map(|px| (px, 4)).collect();
    assert_eq!(dots(&raster), expected);

    let mut raster = SubcellRaster::new(10, 3, SubcellMode::Braille);
    raster.dot_line((i64::MIN, i64::MIN), (i64::MAX, i64::MIN), ink());
    assert_eq!(dots(&raster), NONE);
    raster.dot_line((i64::MIN, 4), (i64::MAX, 4), ink());
    assert_eq!(dots(&raster), expected);
    raster.clear();
    raster.dot_line((i64::MIN, i64::MIN), (i64::MAX, i64::MIN), ink());
    assert_eq!(dots(&raster), NONE);

    // Endpoints on the raster: exact Bresenham, both ends set.
    let mut raster = SubcellRaster::new(2, 1, SubcellMode::Braille);
    raster.dot_line((0, 3), (3, 0), ink());
    assert_eq!(dots(&raster), [(3, 0), (2, 1), (1, 2), (0, 3)]);
}

#[test]
fn line_ends_in_its_endpoints_dots() {
    for (a, b) in [
        ((0.2, 0.7), (7.9, 3.1)),
        ((7.5, 0.1), (0.5, 15.9)),
        ((3.3, 3.3), (3.6, 3.9)),
    ] {
        let mut raster = SubcellRaster::new(4, 4, SubcellMode::Braille);
        raster.line(a, b, ink());
        assert!(raster.dot_at(floor(a.0), floor(a.1)));
        assert!(raster.dot_at(floor(b.0), floor(b.1)));
    }
}

#[test]
fn polyline_joins_its_points() {
    let mut joined = SubcellRaster::new(6, 3, SubcellMode::Braille);
    joined.polyline(&[(0.5, 0.5), (10.5, 0.5), (10.5, 10.5)], ink());
    let mut separate = SubcellRaster::new(6, 3, SubcellMode::Braille);
    separate.line((0.5, 0.5), (10.5, 0.5), ink());
    separate.line((10.5, 0.5), (10.5, 10.5), ink());
    assert_eq!(joined, separate);
    let mut single = SubcellRaster::new(6, 3, SubcellMode::Braille);
    single.polyline(&[(1.0, 1.0)], ink());
    assert_eq!(dots(&single), NONE);
}

#[test]
fn bezier_follows_its_curve_within_the_flatness_tolerance() {
    let p = [(1.0, 1.0), (30.0, 1.0), (1.0, 30.0), (30.0, 30.0)];
    let mut raster = SubcellRaster::new(16, 8, SubcellMode::Braille);
    raster.cubic(p, ink());
    let point_at = |t: f64| {
        let lerp =
            |a: (f64, f64), b: (f64, f64)| (t.mul_add(b.0 - a.0, a.0), t.mul_add(b.1 - a.1, a.1));
        let (ab, bc, cd) = (lerp(p[0], p[1]), lerp(p[1], p[2]), lerp(p[2], p[3]));
        lerp(lerp(ab, bc), lerp(bc, cd))
    };
    let samples: Vec<_> = (0..=2000)
        .map(|i| point_at(f64::from(i) / 2000.0))
        .collect();
    // Every dot set lies near the true curve (flatness plus the dot's own extent)...
    for (px, py) in dots(&raster) {
        let (cx, cy) = (center(px), center(py));
        let nearest = samples
            .iter()
            .map(|(x, y)| (x - cx).hypot(y - cy))
            .fold(f64::MAX, f64::min);
        assert!(
            nearest < 1.2,
            "dot ({px}, {py}) is {nearest} from the curve"
        );
    }
    // ...and every point of the curve has a dot within reach.
    for (x, y) in &samples {
        let near =
            (-1..=1).any(|dx| (-1..=1).any(|dy| raster.dot_at(floor(*x) + dx, floor(*y) + dy)));
        assert!(near, "curve point ({x}, {y}) has no dot near it");
    }
    // A coarser tolerance draws fewer pieces, never more dots of curve detail.
    let mut coarse = SubcellRaster::new(16, 8, SubcellMode::Braille);
    coarse.cubic_with(
        p,
        SubcellCurve {
            flatness: 50.0,
            max_depth: 14,
        },
        ink(),
    );
    let mut chord = SubcellRaster::new(16, 8, SubcellMode::Braille);
    chord.line(p[0], p[3], ink());
    assert_eq!(coarse, chord, "a lenient tolerance draws the chord");
    // Depth zero is the chord too.
    let mut shallow = SubcellRaster::new(16, 8, SubcellMode::Braille);
    shallow.cubic_with(
        p,
        SubcellCurve {
            flatness: 0.0,
            max_depth: 0,
        },
        ink(),
    );
    assert_eq!(shallow, chord);
}

#[test]
fn bezier_drops_pieces_whose_hull_is_off_the_raster() {
    // Wholly off the raster: nothing.
    let mut raster = SubcellRaster::new(10, 4, SubcellMode::Braille);
    raster.cubic(
        [(-50.0, -50.0), (-10.0, -90.0), (90.0, -10.0), (60.0, -40.0)],
        ink(),
    );
    assert_eq!(dots(&raster), NONE);
    // A curve that is never flat enough (zero tolerance) and may halve 60 times: without culling
    // this would be 2^60 pieces; its hull lies off the raster, so it costs one check.
    raster.cubic_with(
        [(-50.0, -50.0), (-10.0, -90.0), (90.0, -10.0), (60.0, -40.0)],
        SubcellCurve {
            flatness: 0.0,
            max_depth: 60,
        },
        ink(),
    );
    assert_eq!(dots(&raster), NONE);
    // A huge S-curve that crosses the raster only along a short stretch draws that stretch:
    // its off-raster pieces are culled while the visible ones are refined.
    let mut raster = SubcellRaster::new(10, 4, SubcellMode::Braille);
    let p = [(-1e7, 8.5), (-1e5, 8.5), (1e5, 8.5), (1e7, 8.5)];
    raster.cubic_with(
        p,
        SubcellCurve {
            flatness: 0.35,
            max_depth: 60,
        },
        ink(),
    );
    let expected: Vec<_> = (0..20).map(|px| (px, 8)).collect();
    assert_eq!(dots(&raster), expected);
    let mut raster = SubcellRaster::new(10, 4, SubcellMode::Braille);
    raster.cubic_with(
        [(-1e7, -1e7), (3e7, 1e7), (-3e7, 1e7), (1e7, -1e7)],
        SubcellCurve {
            flatness: 0.35,
            max_depth: 60,
        },
        ink(),
    );
    // Whatever it draws lies on the raster; the call returns because off-raster pieces stop.
    assert!(dots(&raster).iter().all(|&(px, py)| px < 20 && py < 16));
    // Non-finite control points draw nothing.
    let mut raster = SubcellRaster::new(10, 4, SubcellMode::Braille);
    raster.cubic([(0.0, 0.0), (f64::NAN, 1.0), (2.0, 2.0), (3.0, 3.0)], ink());
    assert_eq!(dots(&raster), NONE);
}

/// The dots a straight stroke into an arrowhead at `tip` sets, and the arrowhead's.
fn stroke_and_arrow(
    tip: (f64, f64),
    direction: SubcellDirection,
) -> (SubcellRaster, SubcellRaster) {
    let from = match direction {
        SubcellDirection::Right => (tip.0 - 9.0, tip.1),
        SubcellDirection::Left => (tip.0 + 9.0, tip.1),
        SubcellDirection::Down => (tip.0, tip.1 - 9.0),
        SubcellDirection::Up => (tip.0, tip.1 + 9.0),
    };
    let mut stroke = SubcellRaster::new(12, 8, SubcellMode::Braille);
    stroke.line(from, tip, ink());
    let mut arrow = SubcellRaster::new(12, 8, SubcellMode::Braille);
    arrow.arrowhead(tip, direction, ink());
    (stroke, arrow)
}

#[test]
fn arrowheads_meet_strokes_at_any_sub_cell_offset() {
    use SubcellDirection::{Down, Left, Right, Up};
    let mut checked = 0;
    for direction in [Right, Left, Down, Up] {
        for ix in 0..16 {
            for iy in 0..16 {
                let tip = (
                    f64::from(ix).mul_add(0.125, 11.0),
                    f64::from(iy).mul_add(0.125, 13.0),
                );
                let (tx, ty) = (floor(tip.0), floor(tip.1));
                let (stroke, arrow) = stroke_and_arrow(tip, direction);
                let context = format!("{direction:?} tip at {tip:?}");
                // The stroke ends on the arrow's tip and runs along its axis.
                assert!(stroke.dot_at(tx, ty), "{context}");
                assert!(arrow.dot_at(tx, ty), "{context}");
                for (px, py) in dots(&stroke) {
                    match direction {
                        Right | Left => assert_eq!(py, ty, "{context}"),
                        Up | Down => assert_eq!(px, tx, "{context}"),
                    }
                }
                // The arrow is centered on that axis: its base spans one dot each side.
                let base = match direction {
                    Right => [(tx - 1, ty - 1), (tx - 1, ty), (tx - 1, ty + 1)],
                    Left => [(tx + 1, ty - 1), (tx + 1, ty), (tx + 1, ty + 1)],
                    Down => [(tx - 1, ty - 1), (tx, ty - 1), (tx + 1, ty - 1)],
                    Up => [(tx - 1, ty + 1), (tx, ty + 1), (tx + 1, ty + 1)],
                };
                let mut expected: Vec<_> = base.to_vec();
                expected.push((tx, ty));
                expected.sort_by_key(|&(x, y)| (y, x));
                assert_eq!(dots(&arrow), expected, "{context}");
                // The stroke continues behind the arrow on the axis, without gaps.
                let behind = match direction {
                    Right => (tx - 2, ty),
                    Left => (tx + 2, ty),
                    Down => (tx, ty - 2),
                    Up => (tx, ty + 2),
                };
                assert!(stroke.dot_at(behind.0, behind.1), "{context}");
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 4 * 256);
}

#[test]
fn a_rightward_arrowhead_on_the_second_dot_row_is_the_classic_glyph() {
    let mut raster = SubcellRaster::new(1, 1, SubcellMode::Braille);
    raster.arrowhead((1.6, 1.2), SubcellDirection::Right, ink());
    assert_eq!(rows(&raster), ["⠗"]);
}

#[test]
fn far_off_arrowheads_draw_nothing_and_never_overflow() {
    use SubcellDirection::{Down, Left, Right, Up};
    for direction in [Right, Left, Down, Up] {
        for far in [1e3, 1e19, 1e300, f64::MAX] {
            for tip in [
                (far, 1.0),
                (-far, 1.0),
                (1.0, far),
                (1.0, -far),
                (far, far),
                (-far, -far),
            ] {
                let mut raster = SubcellRaster::new(4, 2, SubcellMode::Braille);
                raster.arrowhead_with_length(tip, direction, u8::MAX, ink());
                raster.arrowhead(tip, direction, ink());
                assert_eq!(dots(&raster), NONE, "{direction:?} at {tip:?}");
            }
        }
    }
}

#[test]
fn arrowheads_just_off_the_raster_still_draw_their_visible_dots() {
    // Tip one dot right of the raster, pointing right: the base column at x = 7 is visible.
    let mut raster = SubcellRaster::new(4, 2, SubcellMode::Braille);
    raster.arrowhead((8.5, 3.5), SubcellDirection::Right, ink());
    assert_eq!(dots(&raster), [(7, 2), (7, 3), (7, 4)]);
    // Tip two dots above, pointing up: only the far rows reach the raster.
    let mut up = SubcellRaster::new(4, 2, SubcellMode::Braille);
    up.arrowhead_with_length((3.5, -2.0), SubcellDirection::Up, 4, ink());
    assert_eq!(
        dots(&up),
        [
            (1, 0),
            (2, 0),
            (3, 0),
            (4, 0),
            (5, 0),
            (0, 1),
            (1, 1),
            (2, 1),
            (3, 1),
            (4, 1),
            (5, 1),
            (6, 1)
        ]
    );
    // Tip exactly `length` dots off draws nothing.
    let mut gone = SubcellRaster::new(4, 2, SubcellMode::Braille);
    gone.arrowhead((-1.5, 3.5), SubcellDirection::Left, ink());
    assert_eq!(dots(&gone), NONE);
}

#[test]
fn arrowhead_length_grows_the_triangle() {
    let mut raster = SubcellRaster::new(4, 2, SubcellMode::Braille);
    raster.arrowhead_with_length((4.0, 3.0), SubcellDirection::Down, 3, ink());
    assert_eq!(
        dots(&raster),
        [
            (2, 1),
            (3, 1),
            (4, 1),
            (5, 1),
            (6, 1),
            (3, 2),
            (4, 2),
            (5, 2),
            (4, 3)
        ]
    );
    let mut tip = SubcellRaster::new(4, 2, SubcellMode::Braille);
    tip.arrowhead_with_length((4.0, 3.0), SubcellDirection::Up, 0, ink());
    assert_eq!(dots(&tip), [(4, 3)]);
}

#[test]
fn highest_priority_ink_wins_shared_cells_in_any_order() {
    let dim = SubcellInk::new(Style::new().fg(Color::BrightBlack)).priority(1);
    let bright = SubcellInk::new(Style::new().fg(Color::Yellow)).priority(5);
    for bright_first in [false, true] {
        let mut raster = SubcellRaster::new(1, 1, SubcellMode::Braille);
        let draws = if bright_first {
            [bright, dim]
        } else {
            [dim, bright]
        };
        raster.dot(0, 0, draws[0]);
        raster.dot(1, 3, draws[1]);
        assert_eq!(raster.mask(0, 0), 0x01 | 0x80);
        assert_eq!(raster.ink(0, 0), Some(bright));
        assert_eq!(
            raster.glyph(0, 0).map(|(_, style)| style),
            Some(bright.style)
        );
    }
    // Equal priority: the last write wins.
    let red = SubcellInk::new(Style::new().fg(Color::Red));
    let blue = SubcellInk::new(Style::new().fg(Color::Blue));
    let mut raster = SubcellRaster::new(1, 1, SubcellMode::Braille);
    raster.dot(0, 0, red);
    raster.dot(1, 0, blue);
    assert_eq!(raster.ink(0, 0), Some(blue));
    // Cells without dots have no ink.
    assert_eq!(
        SubcellRaster::new(1, 1, SubcellMode::Braille).ink(0, 0),
        None
    );
}

#[test]
fn modes_compose_their_own_glyphs() {
    let mut quadrant = SubcellRaster::new(2, 1, SubcellMode::Quadrant);
    quadrant.dot(0, 0, ink());
    quadrant.dot(1, 1, ink());
    quadrant.fill_rect(2, 0, 4, 2, ink());
    assert_eq!(rows(&quadrant), ["▚█"]);

    let mut half = SubcellRaster::new(3, 1, SubcellMode::HalfBlock);
    half.dot(0, 0, ink());
    half.dot(1, 1, ink());
    half.fill_rect(2, 0, 3, 2, ink());
    assert_eq!(rows(&half), ["▀▄█"]);

    let mut braille = SubcellRaster::new(1, 1, SubcellMode::Braille);
    braille.fill_rect(0, 0, 2, 3, ink());
    assert_eq!(rows(&braille), ["⠿"]);
    let substituted = braille
        .clone()
        .substitution(BlockSubstitution::HalfBlockFirst);
    assert_eq!(rows(&substituted), ["▀"]);
}

#[test]
fn braille_substitution_matches_exact_block_coverage() {
    // Exhaustively: a substituted glyph covers exactly the cell's dots.
    let half_cover = |glyph: char| match glyph {
        '▀' => Some(0x3f),
        '▄' => Some(0xc0),
        '█' => Some(0xff),
        _ => None,
    };
    for mask in 0..=u8::MAX {
        if let Some(glyph) = braille_as_half_block(mask) {
            assert_eq!(half_cover(glyph), Some(mask));
        }
        if let Some(glyph) = braille_as_quadrant(mask) {
            let quadrants = (0..16u8)
                .find(|&q| quadrant_glyph(q) == glyph)
                .expect("a quadrant glyph");
            let mut covered = 0;
            if quadrants & 1 != 0 {
                covered |= 0x07;
            }
            if quadrants & 2 != 0 {
                covered |= 0x38;
            }
            if quadrants & 4 != 0 {
                covered |= 0x40;
            }
            if quadrants & 8 != 0 {
                covered |= 0x80;
            }
            assert_eq!(covered, mask, "mask {mask:#04x} as {glyph}");
        }
        assert_eq!(
            compose_braille(mask, BlockSubstitution::None),
            braille_glyph(mask)
        );
    }
    assert_eq!(
        compose_braille(0xc0, BlockSubstitution::HalfBlockFirst),
        '▄'
    );
    assert_eq!(compose_braille(0xc0, BlockSubstitution::QuadrantFirst), '▄');
    assert_eq!(compose_braille(0x47, BlockSubstitution::QuadrantFirst), '▌');
    assert_eq!(compose_braille(0x3f, BlockSubstitution::QuadrantFirst), '▀');
    assert_eq!(
        compose_braille(0x5c, BlockSubstitution::HalfBlockFirst),
        '⡜'
    );
}

#[test]
fn circles_fill_and_ring_around_their_center() {
    let mut filled = SubcellRaster::new(8, 4, SubcellMode::Braille);
    filled.circle((8.0, 8.0), 4.0, true, ink());
    let mut ring = SubcellRaster::new(8, 4, SubcellMode::Braille);
    ring.circle((8.0, 8.0), 4.0, false, ink());
    for (px, py) in dots(&filled) {
        let distance = (center(px) - 8.0).hypot(center(py) - 8.0);
        assert!(distance <= 4.0);
    }
    assert!(filled.dot_at(7, 7) && !ring.dot_at(7, 7));
    for (px, py) in dots(&ring) {
        let distance = (center(px) - 8.0).hypot(center(py) - 8.0);
        assert!((distance - 4.0).abs() <= 0.75);
    }
    // The ring is connected: every ring dot has a ring neighbour on each side of it.
    for (px, py) in dots(&ring) {
        let neighbours = (-1..=1)
            .flat_map(|dx| (-1..=1).map(move |dy| (dx, dy)))
            .filter(|&(dx, dy)| (dx, dy) != (0, 0) && ring.dot_at(px + dx, py + dy))
            .count();
        assert!(neighbours >= 2, "ring dot ({px}, {py}) is isolated");
    }
    let mut none = SubcellRaster::new(8, 4, SubcellMode::Braille);
    none.circle((8.0, 8.0), 0.0, true, ink());
    none.circle((8.0, 8.0), f64::NAN, true, ink());
    assert_eq!(dots(&none), NONE);
}

#[test]
fn fills_clip_to_the_raster() {
    let mut raster = SubcellRaster::new(2, 1, SubcellMode::Braille);
    raster.fill_rect(i64::MIN, i64::MIN, i64::MAX, i64::MAX, ink());
    assert_eq!(rows(&raster), ["⣿⣿"]);
    raster.clear_cell(0, 0);
    raster.clear_cell(5, 0);
    raster.clear_cell(0, 5);
    assert_eq!(rows(&raster), [" ⣿"]);
    assert_eq!(raster.ink(0, 0), None);
    assert_eq!(raster.ink(1, 0), Some(ink()));
    raster.clear();
    assert_eq!(dots(&raster), NONE);
    raster.fill_where(ink(), |px, py| px == py);
    assert_eq!(dots(&raster), [(0, 0), (1, 1), (2, 2), (3, 3)]);
    raster.point(-0.5, 0.0, ink());
    raster.point(3.9, 3.9, ink());
    raster.point(f64::NAN, 0.0, ink());
    assert_eq!(dots(&raster), [(0, 0), (1, 1), (2, 2), (3, 3)]);
}

#[test]
fn paints_composed_cells_through_the_paint_context() {
    let style = Style::new().fg(Color::Green);
    let mut raster = SubcellRaster::new(2, 1, SubcellMode::Braille);
    raster.fill_rect(0, 0, 2, 4, SubcellInk::new(style));
    let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));
    buffer.fill(Rect::new(2, 1, 2, 1), "z", Style::new());
    let mut frame = Frame::new(&mut buffer);
    PaintCx::new(&mut frame).with_child(1, 1, LocalRect::new(0, 0, 2, 1), |cx| {
        raster.paint(cx, 0, 0);
    });
    let symbol = |x, y| {
        frame
            .buffer()
            .get(Point::new(x, y))
            .map(|cell| (cell.symbol.as_str().to_owned(), cell.style))
    };
    assert_eq!(symbol(1, 1), Some(("⣿".to_owned(), style)));
    // Cells without dots are left as they were.
    assert_eq!(symbol(2, 1).map(|(s, _)| s), Some("z".to_owned()));
    assert_eq!(symbol(0, 0).map(|(s, _)| s), Some(" ".to_owned()));
}

fn coloured(n: u8) -> SubcellInk {
    SubcellInk::new(Style::new().fg(Color::Rgb(n, 255 - n, n / 2)))
}

#[test]
fn rasters_compare_by_resolved_inks_not_by_interning_order() {
    let mut first = SubcellRaster::new(8, 4, SubcellMode::Braille);
    let mut second = SubcellRaster::new(8, 4, SubcellMode::Braille);
    // The same dots and inks, with the inks interned in opposite orders.
    first.dot(0, 0, coloured(1));
    first.dot(5, 3, coloured(2));
    second.dot(5, 3, coloured(2));
    second.dot(0, 0, coloured(1));
    assert_eq!(first, second);
    second.dot(0, 0, coloured(3));
    assert_ne!(first, second);
    assert_eq!(first.ink(0, 0), Some(coloured(1)));
    assert_eq!(first.ink(1, 0), None);
}

#[test]
fn many_inks_each_keep_their_style_and_priority() {
    let mut raster = SubcellRaster::new(40, 10, SubcellMode::Braille);
    for n in 0..=255_u8 {
        let (x, y) = (u16::from(n) % 40, u16::from(n) / 40);
        raster.dot(
            i64::from(x) * 2,
            i64::from(y) * 4,
            coloured(n).priority(n % 7),
        );
    }
    for n in 0..=255_u8 {
        let (x, y) = (u16::from(n) % 40, u16::from(n) / 40);
        assert_eq!(
            raster.ink(x, y),
            Some(coloured(n).priority(n % 7)),
            "ink {n}"
        );
    }
    // A lower priority leaves the ink; an equal one replaces it.
    raster.dot(3, 0, coloured(9).priority(0));
    assert_eq!(raster.ink(1, 0), Some(coloured(1).priority(1)));
    raster.dot(3, 1, coloured(9).priority(1));
    assert_eq!(raster.ink(1, 0), Some(coloured(9).priority(1)));
    assert_eq!(raster.mask(1, 0), 0x01 | 0x08 | 0x10);
}

#[test]
fn reset_blanks_and_resizes_keeping_options() {
    let mut raster = SubcellRaster::new(10, 3, SubcellMode::Braille)
        .line_clip(SubcellLineClip::Parametric)
        .substitution(BlockSubstitution::HalfBlockFirst);
    raster.line((0.0, 0.0), (19.0, 11.0), coloured(4));
    raster.reset(6, 2, SubcellMode::Quadrant);
    let blank = SubcellRaster::new(6, 2, SubcellMode::Quadrant)
        .line_clip(SubcellLineClip::Parametric)
        .substitution(BlockSubstitution::HalfBlockFirst);
    assert_eq!(raster, blank);
    assert_eq!((raster.dot_width(), raster.dot_height()), (12, 4));
    raster.dot(11, 3, coloured(5));
    assert_eq!(raster.glyph(5, 1), Some(('▗', coloured(5).style)));
}

/// Strokes plot their dots a cell at a time; the result equals setting each dot.
#[test]
fn strokes_equal_their_dots_set_one_by_one() {
    for mode in [
        SubcellMode::Braille,
        SubcellMode::Quadrant,
        SubcellMode::HalfBlock,
    ] {
        for clip in [SubcellLineClip::Snapped, SubcellLineClip::Parametric] {
            let mut stroked = SubcellRaster::new(12, 5, mode).line_clip(clip);
            let mut dotted = SubcellRaster::new(12, 5, mode).line_clip(clip);
            // A low-priority stroke under a high-priority one, crossing it.
            stroked.dot_line((0, 0), (23, 9), coloured(1).priority(3));
            stroked.line((-4.5, 9.25), (30.0, 0.5), coloured(2).priority(1));
            stroked.line((2.0, 1.0), (20.0, 8.0), coloured(3).priority(3));
            let mut probe = SubcellRaster::new(12, 5, mode).line_clip(clip);
            for (from, to, ink) in [
                (None, None, coloured(1).priority(3)),
                (
                    Some((-4.5, 9.25)),
                    Some((30.0, 0.5)),
                    coloured(2).priority(1),
                ),
                (Some((2.0, 1.0)), Some((20.0, 8.0)), coloured(3).priority(3)),
            ] {
                probe.clear();
                match (from, to) {
                    (Some(a), Some(b)) => probe.line(a, b, ink),
                    _ => probe.dot_line((0, 0), (23, 9), ink),
                }
                for (px, py) in dots(&probe) {
                    dotted.dot(px, py, ink);
                }
            }
            assert_eq!(stroked, dotted, "{mode:?} {clip:?}");
        }
    }
}

#[test]
fn every_tier_draws_the_same_lines() {
    let digest = || {
        let mut out = Vec::new();
        for clip in [SubcellLineClip::Parametric, SubcellLineClip::default()] {
            let mut raster = SubcellRaster::new(40, 20, SubcellMode::Braille).line_clip(clip);
            for i in 0..90_u8 {
                let at = |n: u8, range: f64| (f64::from(i.wrapping_mul(n)) / 180.0 - 0.2) * range;
                let line = ((at(37, 80.0), at(91, 80.0)), (at(53, 80.0), at(29, 80.0)));
                raster.line(line.0, line.1, ink());
                if i % 6 == 0 {
                    let cells = (0..20).flat_map(|y| (0..40).map(move |x| (x, y)));
                    out.push(cells.map(|(x, y)| raster.mask(x, y)).collect::<Vec<_>>());
                    raster.clear();
                }
            }
        }
        out
    };
    let mut first = None;
    bmux_cpu_dispatch::testing::for_each_tier(|tier| {
        let drawn = digest();
        assert!(drawn.iter().flatten().any(|&mask| mask != 0));
        assert_eq!(*first.get_or_insert_with(|| drawn.clone()), drawn, "{tier}");
    });
}
