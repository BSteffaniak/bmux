//! The resampler: golden frames for every projection class on representative scenes, hit routing
//! round trips, metadata mapping, recording, determinism and bounds.

use std::path::PathBuf;

use proptest::prelude::*;

use super::{ColorSummary, GlyphSummary, PictureMapping, ResampleOptions, SubcellGlyphs};
use crate::buffer::Buffer;
use crate::event::{MouseButton, MouseEvent, MouseEventKind};
use crate::frame::Frame;
use crate::geometry::{Point, Rect, Size};
use crate::hit::HitRegion;
use crate::paint::{LocalRect, PaintCx, SizedCell};
use crate::picture::{Picture, PictureRecording, ReplayPath};
use crate::projection::{Projection, Quad};
use crate::selection::{SelectionScope, SelectionTextRun};
use crate::semantic::SemanticRegion;
use crate::snapshot::{check_picture_replay, check_snapshot, frame_snapshot, track_writes};
use crate::style::{Color, Modifier, Style};
use crate::text::{Line, Span};

/// A scene's paint.
type Paint = fn(&mut PaintCx<'_, '_>);

const SCENE: Size = Size::new(24, 8);
const FRAME: Size = Size::new(48, 20);

/// A card: a background, a box border, a linked title, text with a wide glyph, block bars,
/// Braille and shades; a whole-card hit region and a button, a semantic region, a selection scope
/// with a text run, a focus scope and a cursor.
fn card(cx: &mut PaintCx<'_, '_>) {
    let bg = Style::new().bg(Color::Rgb(20, 24, 48));
    cx.fill(LocalRect::new(0, 0, 24, 8), " ", bg);
    let border = Style::new().fg(Color::BrightBlue);
    cx.write_line(
        LocalRect::new(0, 0, 24, 1),
        &styled("╭──────────────────────╮", border),
    );
    for y in 1..7 {
        cx.set_cell(0, y, "│", border);
        cx.set_cell(23, y, "│", border);
    }
    cx.write_line(
        LocalRect::new(0, 7, 24, 1),
        &styled("╰──────────────────────╯", border),
    );
    let link = cx.link("https://example.com/orders", None);
    let mut title = Style::new().fg(Color::White).add_modifier(Modifier::BOLD);
    title.link = link;
    cx.write_line(
        LocalRect::new(2, 1, 20, 1),
        &styled("silver/sales/orders", title),
    );
    cx.write_line(
        LocalRect::new(2, 2, 20, 1),
        &Line::from_spans(vec![
            Span::styled("界 ", Style::new().fg(Color::Yellow)),
            Span::styled("rows 1,024", Style::new().fg(Color::White)),
        ]),
    );
    cx.write_line(
        LocalRect::new(2, 3, 20, 1),
        &styled("▁▂▃▄▅▆▇█▇▆▅▄▃▂▁", Style::new().fg(Color::Green)),
    );
    cx.write_line(
        LocalRect::new(2, 4, 20, 1),
        &styled("⣀⣠⣤⣴⣶⣾⣿ ░▒▓", Style::new().fg(Color::Cyan)),
    );
    cx.replace_cells(
        2,
        5,
        (0..8).map(|_| SizedCell {
            symbol: " ",
            width: 1,
            style: Style::new().bg(Color::Green),
        }),
    );
    cx.write_line(
        LocalRect::new(5, 5, 4, 1),
        &styled("OK", Style::new().fg(Color::Black)),
    );
    cx.push_hit(HitRegion::new("card", Rect::new(0, 0, 24, 8)).hoverable(true));
    cx.push_hit(
        HitRegion::new("ok", Rect::new(2, 5, 8, 2))
            .layer(1)
            .focusable(true),
    );
    cx.push_semantic(SemanticRegion::new(
        "title",
        Rect::new(2, 1, 19, 1),
        "heading",
    ));
    cx.push_selection_scope(SelectionScope::new("body", Rect::new(1, 1, 22, 2)));
    cx.push_selection_text_run(SelectionTextRun::painted_text(
        "body",
        "title",
        Rect::new(2, 1, 19, 1),
        0,
        "silver/sales/orders",
        0,
    ));
    cx.set_focus_scope(Some("card".into()));
    cx.set_cursor_local(3, 2, true);
}

/// A chart: axes, coloured bars in eighths and a Braille line, a hit region per bar.
fn chart(cx: &mut PaintCx<'_, '_>) {
    let axis = Style::new().fg(Color::BrightBlack);
    for y in 0..7 {
        cx.set_cell(1, y, "│", axis);
    }
    cx.write_line(
        LocalRect::new(1, 7, 23, 1),
        &styled("└──────────────────────", axis),
    );
    let heights = [3_u16, 9, 14, 20, 26, 31, 37, 42, 47, 40, 33, 25];
    let colors = [Color::Red, Color::Yellow, Color::Green, Color::Cyan];
    for (index, height) in heights.iter().enumerate() {
        let x = 3 + i32::try_from(index).unwrap() * 2;
        let style = Style::new().fg(colors[index % colors.len()]);
        let mut remaining = *height;
        for y in (0..7).rev() {
            let eighths = remaining.min(8);
            remaining -= eighths;
            if eighths == 0 {
                break;
            }
            let glyph = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"][usize::from(eighths - 1)];
            cx.set_cell(x, y, glyph, style);
        }
        cx.push_hit(HitRegion::new(
            format!("bar-{index}"),
            Rect::new(u16::try_from(x).unwrap(), 0, 1, 7),
        ));
    }
    cx.write_line(
        LocalRect::new(3, 0, 20, 1),
        &styled("⠉⠒⠤⣀⣀⠤⠒⠉⠉⠒⠤⣀", Style::new().fg(Color::Magenta)),
    );
}

/// A code view: line numbers, highlighted tokens, a selected line.
fn code(cx: &mut PaintCx<'_, '_>) {
    const KEYWORD: Color = Color::Magenta;
    const PLAIN: Color = Color::White;
    let lines: [&[(&str, Color)]; 8] = [
        &[("fn ", KEYWORD), ("main", Color::Blue), ("() {", PLAIN)],
        &[
            ("    ", PLAIN),
            ("let ", KEYWORD),
            ("rows = ", PLAIN),
            ("1024", Color::Yellow),
            (";", PLAIN),
        ],
        &[("    ", PLAIN), ("// totals", Color::BrightBlack)],
        &[
            ("    ", PLAIN),
            ("for ", KEYWORD),
            ("r ", PLAIN),
            ("in ", KEYWORD),
            ("0..rows {", PLAIN),
        ],
        &[("        sum += r;", PLAIN)],
        &[("    }", PLAIN)],
        &[
            ("    ", PLAIN),
            ("print", Color::Blue),
            ("(", PLAIN),
            ("\"done\"", Color::Green),
            (");", PLAIN),
        ],
        &[("}", PLAIN)],
    ];
    for (y, spans) in (0_i64..).zip(lines) {
        let bg = if y == 3 {
            Color::Rgb(40, 44, 80)
        } else {
            Color::Rgb(16, 16, 16)
        };
        cx.fill(LocalRect::new(0, y, 24, 1), " ", Style::new().bg(bg));
        cx.write_line(
            LocalRect::new(0, y, 3, 1),
            &styled(format!("{:>2}", y + 1), Style::new().fg(Color::BrightBlack)),
        );
        cx.write_line(
            LocalRect::new(3, y, 21, 1),
            &Line::from_spans(
                spans
                    .iter()
                    .map(|(text, color)| Span::styled(*text, Style::new().fg(*color)))
                    .collect::<Vec<_>>(),
            ),
        );
    }
}

/// A line of one span in `style`.
fn styled(text: impl Into<String>, style: Style) -> Line {
    Line::from_spans(vec![Span::styled(text, style)])
}

fn record(paint: Paint) -> Picture {
    PictureRecording::new(Rect::new(0, 0, SCENE.width, SCENE.height))
        .record(paint)
        .unwrap()
}

/// The projections of the golden frames, by name.
fn projections() -> Vec<(&'static str, Projection)> {
    let centre = [f64::from(SCENE.width) / 2.0, f64::from(SCENE.height) / 2.0];
    let place = |projection: Projection, at: [f64; 2]| {
        Projection::translate(-centre[0], -centre[1])
            .unwrap()
            .then(&projection)
            .unwrap()
            .then(&Projection::translate(at[0], at[1]).unwrap())
            .unwrap()
    };
    vec![
        ("scale_2x", Projection::scale(2.0).unwrap()),
        ("scale_half", Projection::scale(0.5).unwrap()),
        ("scale_quarter", Projection::scale(0.25).unwrap()),
        ("subcell_offset", Projection::translate(1.5, 0.5).unwrap()),
        ("affine_stretch", Projection::scale_xy(1.5, 0.75).unwrap()),
        (
            "rotate",
            place(Projection::rotate(0.3).unwrap(), [24.0, 10.0]),
        ),
        (
            "skew",
            place(Projection::skew(0.75, 0.0).unwrap(), [24.0, 10.0]),
        ),
        (
            "projective",
            Projection::quad_to_quad(
                Quad::from_cell_rect(Rect::new(0, 0, SCENE.width, SCENE.height)),
                Quad {
                    corners: [[8.0, 2.0], [40.0, 2.0], [46.0, 18.0], [2.0, 18.0]],
                },
            )
            .unwrap(),
        ),
    ]
}

fn snapshot_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/resample_snapshots")
        .join(format!("{name}.snap"))
}

/// Draw `picture` through `projection` into a blank frame with written spans tracked: the
/// frame's snapshot and the mapping.
fn drawn(
    picture: &Picture,
    projection: &Projection,
    options: ResampleOptions,
) -> (String, PictureMapping) {
    let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
    let mut frame = Frame::new(&mut buffer);
    track_writes(&mut frame);
    let draw = PaintCx::new(&mut frame)
        .draw_picture_resampled(picture, projection, options)
        .unwrap();
    (frame_snapshot(&frame), draw.mapping)
}

#[test]
fn golden_frames_for_every_projection_class() {
    let scenes: [(&str, Paint); 3] = [("card", card), ("chart", chart), ("code", code)];
    for (scene, paint) in scenes {
        let picture = record(paint);
        for (name, projection) in projections() {
            let (snapshot, _) = drawn(&picture, &projection, ResampleOptions::DEFAULT);
            check_snapshot(&snapshot_path(&format!("{scene}_{name}")), &snapshot);
        }
    }
}

#[test]
fn golden_frames_for_every_summary() {
    let picture = record(card);
    let projection = Projection::scale(0.5).unwrap();
    let summaries = [
        ("representative", GlyphSummary::Representative),
        ("density", GlyphSummary::Density),
        ("braille", GlyphSummary::Subcell(SubcellGlyphs::Braille)),
        ("quadrant", GlyphSummary::Subcell(SubcellGlyphs::Quadrant)),
        ("sextant", GlyphSummary::Subcell(SubcellGlyphs::Sextant)),
        (
            "half_block",
            GlyphSummary::Subcell(SubcellGlyphs::HalfBlock),
        ),
    ];
    for (name, glyphs) in summaries {
        let options = ResampleOptions::new()
            .glyphs(glyphs)
            .colors(ColorSummary::Average);
        let (snapshot, _) = drawn(&picture, &projection, options);
        check_snapshot(&snapshot_path(&format!("card_summary_{name}")), &snapshot);
    }
}

#[test]
fn integer_translation_takes_the_exact_path() {
    let picture = record(card);
    let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
    let mut frame = Frame::new(&mut buffer);
    track_writes(&mut frame);
    let draw = PaintCx::new(&mut frame)
        .draw_picture_resampled(
            &picture,
            &Projection::translate(5.0, 3.0).unwrap(),
            ResampleOptions::DEFAULT,
        )
        .unwrap();
    // The card writes a wide glyph, so it replays through its operations.
    assert_eq!(draw.path, ReplayPath::Operations);
    let replayed = frame_snapshot(&frame);
    let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
    let mut frame = Frame::new(&mut buffer);
    track_writes(&mut frame);
    PaintCx::new(&mut frame).draw_picture(&picture, 5, 3);
    assert_eq!(replayed, frame_snapshot(&frame));
    // Its mapping is the translation.
    assert_eq!(
        draw.mapping.to_local(Point::new(7, 4)),
        Some(Point::new(2, 1))
    );
    assert_eq!(
        draw.mapping.to_terminal(Point::new(2, 1)),
        Some(Point::new(7, 4))
    );
}

/// Row `y` of a frame snapshot's text.
fn text_row(snapshot: &str, y: usize) -> String {
    snapshot
        .lines()
        .skip_while(|line| *line != "[text]")
        .nth(y + 1)
        .unwrap()
        .to_owned()
}

#[test]
fn text_stays_legible_at_scale_one_and_two() {
    let picture = record(code);
    // A sub-cell offset at scale 1 shows every glyph, once, in order.
    let (snapshot, _) = drawn(
        &picture,
        &Projection::translate(0.5, 0.25).unwrap(),
        ResampleOptions::DEFAULT,
    );
    assert!(
        text_row(&snapshot, 1).contains("let rows = 1024;"),
        "{snapshot}"
    );
    // 2x spaces glyphs out on the upper rows of their blocks.
    let (snapshot, _) = drawn(
        &picture,
        &Projection::scale(2.0).unwrap(),
        ResampleOptions::DEFAULT,
    );
    assert!(
        text_row(&snapshot, 2).contains("l e t   r o w s"),
        "{snapshot}"
    );
    assert!(!text_row(&snapshot, 3).contains('l'), "{snapshot}");
}

/// The symbols of `buffer`'s rows, trailing blanks trimmed.
fn rows(buffer: &Buffer) -> Vec<String> {
    let area = buffer.area();
    (area.y..area.bottom())
        .map(|y| {
            (area.x..area.right())
                .map(|x| buffer.get(Point::new(x, y)).unwrap().symbol.as_str())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

#[test]
fn box_drawing_redraws_its_arms_at_any_axis_aligned_scale() {
    let picture = PictureRecording::new(Rect::new(0, 0, 3, 3))
        .record(|cx| {
            cx.write_line(LocalRect::new(0, 0, 3, 1), &Line::from("┌─┐"));
            cx.write_line(LocalRect::new(0, 1, 3, 1), &Line::from("├─┤"));
            cx.write_line(LocalRect::new(0, 2, 3, 1), &Line::from("└─┘"));
        })
        .unwrap();
    let text = |projection: Projection| {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 9, 9));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame)
            .draw_picture_resampled(&picture, &projection, ResampleOptions::DEFAULT)
            .unwrap();
        rows(frame.buffer())
    };
    assert_eq!(
        text(Projection::scale(2.0).unwrap())[..6],
        ["┌───┐", "│   │", "├───┤", "│   │", "└───┘", ""]
    );
    // At 3x each joint sits in the middle cell of its block.
    assert_eq!(
        text(Projection::scale(3.0).unwrap())[..9],
        [
            "",
            " ┌─────┐",
            " │     │",
            " │     │",
            " ├─────┤",
            " │     │",
            " │     │",
            " └─────┘",
            ""
        ]
    );
    // Flipped, the arms flip with it.
    let flipped = Projection::from_affine([-1.0, 0.0, 3.0, 0.0, 1.0, 0.0]).unwrap();
    assert_eq!(text(flipped)[..3], ["┌─┐", "├─┤", "└─┘"]);
}

#[test]
fn wide_glyphs_are_never_split() {
    let picture = PictureRecording::new(Rect::new(0, 0, 5, 1))
        .record(|cx| cx.write_line(LocalRect::new(0, 0, 5, 1), &Line::from("界a界")))
        .unwrap();
    for projection in [
        Projection::translate(0.5, 0.0).unwrap(),
        Projection::translate(0.25, 0.0).unwrap(),
        Projection::scale(2.0).unwrap(),
        Projection::scale(1.5).unwrap(),
        Projection::rotate(0.4).unwrap(),
        Projection::scale(0.5).unwrap(),
    ] {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 16, 4));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame)
            .draw_picture_resampled(&picture, &projection, ResampleOptions::DEFAULT)
            .unwrap();
        assert_wide_intact(frame.buffer());
    }
    // At a half-cell offset both wide glyphs and the narrow one show.
    let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
    let mut frame = Frame::new(&mut buffer);
    PaintCx::new(&mut frame)
        .draw_picture_resampled(
            &picture,
            &Projection::translate(0.5, 0.0).unwrap(),
            ResampleOptions::DEFAULT,
        )
        .unwrap();
    assert_eq!(rows(frame.buffer()), ["界a界"]);
    // A wide glyph whose leader lands on the clip's last column is dropped, as the exact path
    // drops it: nothing is written outside the clip.
    let wide = PictureRecording::new(Rect::new(0, 0, 8, 1))
        .record(|cx| cx.write_line(LocalRect::new(0, 0, 8, 1), &Line::from("界界界界")))
        .unwrap();
    let clipped = |projection: &Projection| {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
        let mut frame = Frame::new(&mut buffer);
        let mut cx = PaintCx::new(&mut frame);
        cx.fill(LocalRect::new(0, 0, 6, 1), "·", Style::new());
        cx.with_child(0, 0, LocalRect::new(0, 0, 3, 1), |cx| {
            cx.draw_picture_resampled(&wide, projection, ResampleOptions::DEFAULT)
                .unwrap();
        });
        assert_wide_intact(frame.buffer());
        rows(frame.buffer())
    };
    let exact = clipped(&Projection::translate(0.0, 0.0).unwrap());
    assert_eq!(exact, ["界····"]);
    for projection in [
        Projection::translate(0.5, 0.0).unwrap(),
        Projection::translate(0.0, 0.25).unwrap(),
    ] {
        assert_eq!(clipped(&projection), exact, "{projection:?}");
    }
}

/// Every wide leader is followed by its continuation, and every continuation follows a leader.
fn assert_wide_intact(buffer: &Buffer) {
    let area = buffer.area();
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            let cell = buffer.get(Point::new(x, y)).unwrap();
            if cell.is_wide_leader() {
                assert!(
                    buffer
                        .get(Point::new(x + 1, y))
                        .is_some_and(crate::buffer::CellRef::is_wide_continuation),
                    "leader without continuation at {x},{y}"
                );
            }
            if cell.is_wide_continuation() {
                assert!(
                    x > area.x
                        && buffer
                            .get(Point::new(x - 1, y))
                            .is_some_and(crate::buffer::CellRef::is_wide_leader),
                    "orphan continuation at {x},{y}"
                );
            }
        }
    }
}

/// Every visible terminal cell routes to the picture region drawn there, and every local cell
/// shown somewhere round-trips through the mapping.
fn assert_routing(picture: &Picture, projection: &Projection) {
    let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
    let mut frame = Frame::new(&mut buffer);
    let draw = PaintCx::new(&mut frame)
        .draw_picture_resampled(picture, projection, ResampleOptions::DEFAULT)
        .unwrap();
    let mapping = draw.mapping;
    let visible = mapping.visible();
    let sampled = |area: Rect| {
        (visible.y..visible.bottom()).any(|y| {
            (visible.x..visible.right()).any(|x| {
                mapping
                    .to_local(Point::new(x, y))
                    .is_some_and(|cell| area.contains(cell))
            })
        })
    };
    for y in 0..FRAME.height {
        for x in 0..FRAME.width {
            let terminal = Point::new(x, y);
            if !visible.contains(terminal) {
                assert_eq!(mapping.to_local(terminal), None);
            }
            let painted = frame.hits().hit_test(terminal).map(|hit| hit.id().clone());
            let routed = mapping
                .hit_test(picture, terminal)
                .map(|(_, region)| region.id.clone());
            if painted != routed {
                // Only a region no cell samples may claim a cell it does not show.
                let region = picture
                    .hits()
                    .regions()
                    .iter()
                    .find(|region| Some(&region.id) == painted.as_ref())
                    .unwrap_or_else(|| {
                        panic!("{terminal:?}: painted {painted:?}, routed {routed:?}")
                    });
                assert!(
                    !sampled(region.area),
                    "{terminal:?}: painted {painted:?}, routed {routed:?}"
                );
            }
        }
    }
    let bounds = picture.bounds();
    for y in bounds.y..bounds.bottom() {
        for x in bounds.x..bounds.right() {
            let cell = Point::new(x, y);
            if let Some(terminal) = mapping.to_terminal(cell) {
                assert_eq!(mapping.to_local(terminal), Some(cell), "{cell:?}");
            }
        }
    }
}

#[test]
fn clicks_on_projected_cells_reach_their_local_cells() {
    let picture = record(card);
    for (name, projection) in projections() {
        assert_routing(&picture, &projection);
        let mapping = drawn(&picture, &projection, ResampleOptions::DEFAULT).1;
        if matches!(name, "scale_2x" | "subcell_offset") {
            // Magnified on an axis-aligned grid, every local cell is shown and round-trips.
            for y in 0..SCENE.height {
                for x in 0..SCENE.width {
                    let terminal = mapping.to_terminal(Point::new(x, y));
                    assert!(terminal.is_some(), "{name}: {x},{y} not shown");
                }
            }
        }
    }
    // A click on the projected button forwards to the button's local cell.
    let projection = Projection::scale(2.0).unwrap();
    let mapping = drawn(&picture, &projection, ResampleOptions::DEFAULT).1;
    assert_eq!(
        mapping.to_terminal(Point::new(4, 5)),
        Some(Point::new(8, 10))
    );
    let event = MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(9, 11));
    let forwarded = mapping.forward_mouse(event).unwrap();
    assert_eq!(forwarded.position, Point::new(4, 5));
    let (local, region) = mapping.hit_test(&picture, Point::new(9, 11)).unwrap();
    assert_eq!((local, region.id.as_str()), (Point::new(4, 5), "ok"));
    assert_eq!(
        mapping.forward_mouse(MouseEvent {
            position: Point::new(47, 19),
            ..event
        }),
        None
    );
}

/// `position` routed through `projection` (with `clip`) from `cx`: the localized pointer, and
/// the topmost of `picture`'s hit regions whose visible rectangle in the routed context
/// contains it (as a component testing rectangles finds its target).
fn route(
    cx: &mut crate::component::EventCx<'_>,
    projection: &Projection,
    clip: Rect,
    picture: &Picture,
    position: Point,
) -> (Point, Option<String>, (i64, i64)) {
    use crate::component::LogicalRect;
    use crate::event::Event;
    let event = Event::Mouse(MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        position,
    ));
    cx.with_projection(projection, clip, &event, |cx, event| {
        let Event::Mouse(mouse) = event else {
            unreachable!("a pointer stays a pointer");
        };
        let target = picture
            .hits()
            .regions()
            .iter()
            .enumerate()
            .filter(|(_, region)| {
                let area = region.area;
                cx.visible_rect(LogicalRect::new(
                    u64::from(area.x),
                    u64::from(area.y),
                    u64::from(area.width),
                    u64::from(area.height),
                ))
                .contains(mouse.position)
            })
            .max_by_key(|(index, region)| (region.layer, *index))
            .map(|(_, region)| region.id.as_str().to_owned());
        (mouse.position, target, cx.local_point(mouse.position))
    })
}

#[test]
fn event_contexts_route_through_the_drawing_projection() {
    use crate::component::{EventCx, LayoutId, LayoutNode, LogicalSize};
    let picture = record(card);
    let node = LayoutNode::leaf(
        LayoutId::new("scene"),
        LogicalSize::new(u64::from(SCENE.width), u64::from(SCENE.height)),
    );
    let mut cases = projections();
    cases.push(("offset", Projection::offset(5, 3)));
    for (name, projection) in cases {
        let mapping = drawn(&picture, &projection, ResampleOptions::DEFAULT).1;
        let mut cx = EventCx::new(&node);
        // Every visible cell routes to the local cell it shows, and a rectangle test there
        // finds the region the picture's own hit test finds: exact under every class, so
        // neighbouring regions never both claim a pointer.
        let visible = mapping.visible();
        for y in visible.y..visible.bottom() {
            for x in visible.x..visible.right() {
                let terminal = Point::new(x, y);
                let Some(local) = mapping.to_local(terminal) else {
                    continue;
                };
                let (position, target, local_point) =
                    route(&mut cx, &projection, visible, &picture, terminal);
                // An integer translation keeps terminal positions; any other class localizes.
                let expected = if projection.translation().is_some() {
                    terminal
                } else {
                    local
                };
                assert_eq!(position, expected, "{name}: {terminal:?}");
                assert_eq!(
                    local_point,
                    (i64::from(local.x), i64::from(local.y)),
                    "{name}: {terminal:?}"
                );
                let expected = mapping
                    .hit_test(&picture, terminal)
                    .map(|(_, region)| region.id.as_str().to_owned());
                assert_eq!(target, expected, "{name}: {terminal:?}");
            }
        }
        // Outside the clip a localized pointer sees nothing (an integer translation keeps
        // the terminal clip, which the pointer is outside).
        if projection.translation().is_some() {
            continue;
        }
        let outside = Point::new(visible.right(), visible.bottom());
        let event = crate::event::Event::Mouse(MouseEvent::new(MouseEventKind::Move, outside));
        cx.with_projection(&projection, visible, &event, |cx, _| {
            assert!(
                cx.visible_rect(crate::component::LogicalRect::new(0, 0, 24, 8))
                    .is_empty(),
                "{name}"
            );
        });
        // Leaving the projection restores the integer fast path.
        assert_eq!(cx.projection(), Projection::IDENTITY);
    }
}

#[test]
fn event_contexts_route_through_a_draws_mapping_per_cell() {
    use crate::component::{EventCx, LayoutId, LayoutNode, LogicalRect, LogicalSize};
    use crate::event::Event;
    let picture = record(card);
    let node = LayoutNode::leaf(
        LayoutId::new("scene"),
        LogicalSize::new(u64::from(SCENE.width), u64::from(SCENE.height)),
    );
    let whole = LogicalRect::new(0, 0, u64::from(SCENE.width), u64::from(SCENE.height));
    let mut cases = projections();
    cases.push(("offset", Projection::offset(5, 3)));
    let mut outside_the_quad = 0;
    for (name, projection) in cases {
        let mapping = drawn(&picture, &projection, ResampleOptions::DEFAULT).1;
        let visible = mapping.visible();
        for y in visible.y.saturating_sub(1)..=visible.bottom() {
            for x in visible.x.saturating_sub(1)..=visible.right() {
                let terminal = Point::new(x, y);
                let shown = mapping.to_local(terminal);
                let event = Event::Mouse(MouseEvent::new(MouseEventKind::Move, terminal));
                // A context entered at an offset first: the mapping is in terminal cells, so
                // the context's own translation does not matter.
                let mut cx = EventCx::new(&node);
                cx.with_transform(0, 0, 2, 1, Rect::new(0, 0, 200, 100), |cx| {
                    cx.with_mapping(&mapping, &event, |cx, event| {
                        let Event::Mouse(mouse) = event else {
                            unreachable!("a pointer stays a pointer");
                        };
                        let inside = cx.visible_rect(whole).contains(mouse.position);
                        assert_eq!(inside, shown.is_some(), "{name}: {terminal:?}");
                        if let Some(local) = shown {
                            assert_eq!(
                                cx.local_point(mouse.position),
                                (i64::from(local.x), i64::from(local.y)),
                                "{name}: {terminal:?}"
                            );
                        }
                    });
                    assert_eq!(cx.projection(), Projection::offset(2, 1), "{name}");
                });
                // The rectangle test of `with_projection` claims cells of the bounding box that
                // show no cell of the picture; the mapping does not.
                if shown.is_none() && visible.contains(terminal) {
                    let mut cx = EventCx::new(&node);
                    cx.with_projection(&projection, visible, &event, |cx, event| {
                        let Event::Mouse(mouse) = event else {
                            unreachable!("a pointer stays a pointer");
                        };
                        if cx.visible_rect(LogicalRect::new(0, 0, 1, 1)).width > 0
                            && !cx.visible_rect(whole).contains(mouse.position)
                        {
                            outside_the_quad += 1;
                        }
                    });
                }
            }
        }
    }
    assert!(
        outside_the_quad > 0,
        "the rectangle clip admits cells outside a rotated or projected quad"
    );
}

#[test]
fn a_projection_below_a_placed_child_routes_through_both() {
    use crate::component::{ChildLayout, EventCx, LayoutId, LayoutNode, LogicalSize};
    let picture = record(card);
    let leaf = |id: &'static str, width: u64, height: u64| {
        LayoutNode::leaf(LayoutId::new(id), LogicalSize::new(width, height))
    };
    for (name, projection) in projections() {
        // Painted from a context whose origin is (3, 2).
        let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width + 3, FRAME.height + 2));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);
        let mut mapping = None;
        paint.with_child(
            3,
            2,
            LocalRect::new(0, 0, FRAME.width, FRAME.height),
            |cx| {
                mapping = Some(
                    cx.draw_picture_resampled(&picture, &projection, ResampleOptions::DEFAULT)
                        .unwrap()
                        .mapping,
                );
            },
        );
        let mapping = mapping.unwrap();
        let child = ChildLayout::new(3, 2, leaf("scene", 48, 20));
        let root = LayoutNode::with_children(
            LayoutId::new("root"),
            LogicalSize::new(51, 22),
            vec![child.clone()],
        );
        let mut cx = EventCx::new(&root);
        cx.with_child(&child, |cx| {
            let visible = mapping.visible();
            for y in visible.y..visible.bottom() {
                for x in visible.x..visible.right() {
                    let terminal = Point::new(x, y);
                    let Some(local) = mapping.to_local(terminal) else {
                        continue;
                    };
                    let (position, target, _) = route(cx, &projection, visible, &picture, terminal);
                    assert_eq!(position, local, "{name}: {terminal:?}");
                    let expected = mapping
                        .hit_test(&picture, terminal)
                        .map(|(_, region)| region.id.as_str().to_owned());
                    assert_eq!(target, expected, "{name}: {terminal:?}");
                }
            }
        });
    }
}

#[test]
fn nested_projections_localize_in_turn() {
    use crate::component::{EventCx, LayoutId, LayoutNode, LogicalSize};
    use crate::event::Event;
    let node = LayoutNode::leaf(LayoutId::new("scene"), LogicalSize::new(48, 20));
    let outer = Projection::scale(2.0).unwrap();
    let inner = projections()[5].1;
    let sample = |projection: &Projection, point: Point| {
        let local = projection
            .unproject([f64::from(point.x) + 0.5, f64::from(point.y) + 0.5])
            .unwrap();
        (
            super::floor(local[0]).unwrap(),
            super::floor(local[1]).unwrap(),
        )
    };
    let mut cx = EventCx::new(&node);
    let clip = Rect::new(0, 0, 96, 40);
    let mut checked = 0;
    for y in 0..40 {
        for x in 0..96 {
            let terminal = Point::new(x, y);
            // As nested resampled paints sample: the outer cell, then the inner cell its
            // centre samples.
            let (ox, oy) = sample(&outer, terminal);
            let outer_cell = Point::new(u16::try_from(ox).unwrap(), u16::try_from(oy).unwrap());
            let (ix, iy) = sample(&inner, outer_cell);
            let expected = u16::try_from(ix)
                .ok()
                .zip(u16::try_from(iy).ok())
                .map(|(x, y)| Point::new(x, y));
            let event = Event::Mouse(MouseEvent::new(MouseEventKind::Move, terminal));
            let routed = cx.with_projection(&outer, clip, &event, |cx, event| {
                cx.with_projection(&inner, clip, event, |_, event| match event {
                    Event::Mouse(mouse) => mouse.position,
                    _ => unreachable!("a pointer stays a pointer"),
                })
            });
            match expected {
                Some(expected) => {
                    assert_eq!(routed, expected, "{terminal:?}");
                    checked += 1;
                }
                None => assert_eq!(routed, Point::new(u16::MAX, u16::MAX), "{terminal:?}"),
            }
        }
    }
    assert!(checked > 100);
}

#[test]
fn a_translation_beyond_the_fast_path_localizes() {
    use crate::component::{EventCx, LayoutId, LayoutNode, LogicalRect, LogicalSize};
    use crate::event::Event;
    let node = LayoutNode::leaf(LayoutId::new("scene"), LogicalSize::new(4, 4));
    let mut cx = EventCx::new(&node);
    let far = Projection::offset(i64::from(i32::MAX) + 1, 0);
    let event = Event::Mouse(MouseEvent::new(MouseEventKind::Move, Point::new(2, 2)));
    let clip = Rect::new(0, 0, 10, 10);
    cx.with_projection(&far, clip, &event, |cx, event| {
        let Event::Mouse(mouse) = event else {
            unreachable!("a pointer stays a pointer");
        };
        // Nothing of the child can be under the pointer.
        assert_eq!(mouse.position, Point::new(u16::MAX, u16::MAX));
        assert!(cx.visible_rect(LogicalRect::new(0, 0, 4, 4)).is_empty());
    });
    // A key passes through unchanged, with nothing clipped.
    let key = Event::Paste("text".into());
    cx.with_projection(&projections()[5].1, clip, &key, |cx, event| {
        assert_eq!(event, &key);
        assert_eq!(cx.clip(), None);
    });
}

#[test]
fn a_child_at_a_logical_offset_finds_its_descendants_below_a_projection() {
    use crate::component::{ChildLayout, EventCx, LayoutId, LayoutNode, LogicalSize};
    use crate::event::Event;
    let leaf = LayoutNode::leaf(LayoutId::new("leaf"), LogicalSize::new(3, 1));
    let inner = LayoutNode::with_children(
        LayoutId::new("inner"),
        LogicalSize::new(10, 5),
        vec![ChildLayout::new(2, 2, leaf)],
    );
    let root = LayoutNode::with_children(
        LayoutId::new("root"),
        LogicalSize::new(40, 20),
        vec![ChildLayout::new(3, 1, inner)],
    );
    let projection = Projection::scale(2.0).unwrap();
    let mut cx = EventCx::new(&root);
    // The child at logical (3, 1), drawn from terminal (3, 1) at twice its size.
    let clip = Rect::new(3, 1, 20, 10);
    cx.with_transform(3, 1, 3, 1, clip, |cx| {
        for (terminal, inside) in [
            (Point::new(8, 6), true),
            (Point::new(12, 6), true),
            (Point::new(13, 6), false),
            (Point::new(8, 8), false),
        ] {
            let event = Event::Mouse(MouseEvent::new(MouseEventKind::Move, terminal));
            cx.with_projection(&projection, clip, &event, |cx, event| {
                let Event::Mouse(mouse) = event else {
                    unreachable!("a pointer stays a pointer");
                };
                let leaf = cx.find_visible_rect(&LayoutId::new("leaf")).unwrap();
                assert_eq!(leaf, Rect::new(2, 2, 3, 1));
                assert_eq!(leaf.contains(mouse.position), inside, "{terminal:?}");
            });
        }
    });
}

#[test]
fn metadata_follows_the_sampling() {
    let picture = record(card);
    let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
    let mut frame = Frame::new(&mut buffer);
    PaintCx::new(&mut frame)
        .draw_picture_resampled(
            &picture,
            &Projection::scale(2.0).unwrap(),
            ResampleOptions::DEFAULT,
        )
        .unwrap();
    // Regions double, and an axis-aligned region stays one rectangle.
    let hits = frame.hits().regions();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[1].area, Rect::new(4, 10, 16, 4));
    assert_eq!(hits[1].focus_scope, picture.hits().regions()[1].focus_scope);
    assert_eq!(
        frame.focus_scope().map(crate::hit::HitId::as_str),
        Some("card")
    );
    assert_eq!(frame.semantics().regions()[0].area, Rect::new(4, 2, 38, 2));
    assert_eq!(frame.selection().scopes()[0].area, Rect::new(2, 2, 44, 4));
    // Each title unit becomes a fragment over the cells showing it.
    let fragments = frame.selection().fragments();
    assert_eq!(fragments.len(), 19);
    assert_eq!(fragments[0].area, Rect::new(4, 2, 2, 2));
    assert_eq!(fragments[0].source_range, 0..1);
    assert_eq!(frame.cursor().unwrap().position, Point::new(6, 4));
    // The title keeps its link, under the key this frame gave it.
    let key = frame.links().iter().next().unwrap().0;
    assert_eq!(
        frame.buffer().get(Point::new(4, 2)).unwrap().style.link,
        Some(key)
    );

    // Rotated, fragments are dropped; the scope, semantics and hits stay.
    let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
    let mut frame = Frame::new(&mut buffer);
    PaintCx::new(&mut frame)
        .draw_picture_resampled(&picture, &projections()[5].1, ResampleOptions::DEFAULT)
        .unwrap();
    assert_eq!(frame.selection().fragments(), []);
    assert_eq!(frame.selection().scopes().len(), 1);
    assert_eq!(frame.semantics().regions().len(), 1);
    assert!(
        frame
            .hits()
            .regions()
            .iter()
            .any(|region| region.id.as_str() == "ok")
    );

    // Minified, summaries drop the link and the fragments no cell samples.
    let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
    let mut frame = Frame::new(&mut buffer);
    PaintCx::new(&mut frame)
        .draw_picture_resampled(
            &picture,
            &Projection::scale(0.25).unwrap(),
            ResampleOptions::DEFAULT,
        )
        .unwrap();
    assert!((0..6).all(|x| {
        frame
            .buffer()
            .get(Point::new(x, 0))
            .unwrap()
            .style
            .link
            .is_none()
    }));
    assert!(frame.selection().fragments().len() < 19);
    // The button stays reachable.
    assert!(
        frame
            .hits()
            .regions()
            .iter()
            .any(|region| region.id.as_str() == "ok")
    );
}

#[test]
fn minified_summaries_take_the_most_common_coverage() {
    // One filled cell under text drawn over every row: 15 of 16 cells are drawn over.
    let picture = PictureRecording::new(Rect::new(0, 0, 4, 4))
        .record(|cx| {
            cx.fill(LocalRect::new(0, 0, 1, 1), " ", Style::new().bg(Color::Red));
            for y in 0..4 {
                cx.write_line(LocalRect::new(0, y, 4, 1), &Line::from("abcd"));
            }
        })
        .unwrap();
    let draw = |under: Style, glyphs: GlyphSummary| {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        let mut frame = Frame::new(&mut buffer);
        let mut cx = PaintCx::new(&mut frame);
        cx.fill(LocalRect::new(0, 0, 2, 1), "·", under);
        let options = ResampleOptions {
            glyphs,
            ..ResampleOptions::DEFAULT
        };
        cx.draw_picture_resampled(&picture, &Projection::scale(0.25).unwrap(), options)
            .unwrap();
        frame.buffer().get(Point::new(0, 0)).unwrap().style
    };
    for glyphs in [
        GlyphSummary::Auto,
        GlyphSummary::Density,
        GlyphSummary::Representative,
    ] {
        // Drawn over: the frame's background shows through, as in the exact draw.
        assert_eq!(
            draw(Style::new().bg(Color::Blue), glyphs).bg,
            Some(Color::Blue),
            "{glyphs:?}"
        );
    }
    // Mostly opaque: the summary replaces the frame's cell with the opaque samples' background.
    let opaque = PictureRecording::new(Rect::new(0, 0, 4, 4))
        .record(|cx| {
            cx.fill(LocalRect::new(0, 0, 4, 3), " ", Style::new().bg(Color::Red));
            cx.write_line(LocalRect::new(0, 3, 4, 1), &Line::from("abcd"));
        })
        .unwrap();
    let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
    let mut frame = Frame::new(&mut buffer);
    let mut cx = PaintCx::new(&mut frame);
    cx.fill(
        LocalRect::new(0, 0, 2, 1),
        "·",
        Style::new().bg(Color::Blue),
    );
    cx.draw_picture_resampled(
        &opaque,
        &Projection::scale(0.25).unwrap(),
        ResampleOptions::DEFAULT,
    )
    .unwrap();
    assert_eq!(
        frame.buffer().get(Point::new(0, 0)).unwrap().style.bg,
        Some(Color::Red)
    );
}

#[test]
fn drawn_over_cells_keep_the_frame_under_them() {
    // Foreground-only text over nothing: drawn over whatever the frame has.
    let picture = PictureRecording::new(Rect::new(0, 0, 4, 1))
        .record(|cx| cx.write_line(LocalRect::new(0, 0, 4, 1), &Line::from("abcd")))
        .unwrap();
    let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 2));
    let mut frame = Frame::new(&mut buffer);
    let mut cx = PaintCx::new(&mut frame);
    cx.fill(
        LocalRect::new(0, 0, 10, 2),
        "·",
        Style::new().bg(Color::Blue),
    );
    cx.draw_picture_resampled(
        &picture,
        &Projection::scale(2.0).unwrap(),
        ResampleOptions::DEFAULT,
    )
    .unwrap();
    let cell = frame.buffer().get(Point::new(0, 0)).unwrap();
    assert_eq!(
        (cell.symbol.as_str(), cell.style.bg),
        ("a", Some(Color::Blue))
    );
    let below = frame.buffer().get(Point::new(0, 1)).unwrap();
    assert_eq!(below.style.bg, Some(Color::Blue));
    // Outside the projected bounds nothing changes.
    assert_eq!(
        frame
            .buffer()
            .get(Point::new(9, 0))
            .unwrap()
            .symbol
            .as_str(),
        "·"
    );
}

#[test]
fn resampled_draws_record_and_replay_exactly() {
    let scenes: [(&str, Paint); 2] = [("card", card), ("chart", chart)];
    for (scene, paint) in scenes {
        let picture = record(paint);
        for (name, projection) in projections() {
            check_picture_replay(&format!("{scene} {name}"), FRAME, |cx| {
                cx.draw_picture_resampled(&picture, &projection, ResampleOptions::DEFAULT)
                    .unwrap();
            });
        }
    }
}

/// The resampler issues its calls in its context's local coordinates, as every paint does, so a
/// resampled draw recorded through a frame holds the same operations wherever the frame has it:
/// the picture cache confirms a moving component by comparing two such recordings.
#[test]
fn resampled_draws_record_the_same_at_any_offset() {
    use crate::picture::PictureBudget;

    let scenes: [(&str, Paint); 2] = [("card", card), ("chart", chart)];
    let bounds = Rect::new(0, 0, FRAME.width, FRAME.height);
    let mut compared = 0;
    let mut with_metadata = 0;
    for (scene, paint) in scenes {
        let picture = record(paint);
        for (name, projection) in projections() {
            let draw = |cx: &mut PaintCx<'_, '_>| {
                cx.draw_picture_resampled(&picture, &projection, ResampleOptions::DEFAULT)
                    .unwrap();
            };
            let scratch = PictureRecording::new(bounds)
                .cells_only()
                .record(draw)
                .unwrap();
            let through = |x: i32, y: i64| {
                let mut buffer =
                    Buffer::empty(Rect::new(0, 0, FRAME.width + 16, FRAME.height + 12));
                let mut frame = Frame::new(&mut buffer);
                PaintCx::new(&mut frame)
                    .paint_through(x, y, bounds, PictureBudget::DEFAULT, draw)
                    .expect("a whole child in a plain frame records")
                    .ok()
            };
            let (Some(near), Some(far)) = (through(3, 2), through(13, 9)) else {
                assert!(
                    scratch.cell_replay_blocker().is_some(),
                    "{scene} {name}: a draw replaying through its cells keeps a picture"
                );
                continue;
            };
            assert!(
                near.same_paint(&far),
                "{scene} {name}: recorded differently at another offset"
            );
            assert!(
                near.same_paint(&scratch),
                "{scene} {name}: recorded through the frame differently from scratch"
            );
            compared += 1;
            // A picture recorded through the frame keeps only its metadata operations.
            if near.operations() > 0 {
                with_metadata += 1;
            }
        }
    }
    assert!(compared >= 8, "only {compared} draws kept a picture");
    assert!(
        with_metadata >= 8,
        "only {with_metadata} kept pictures carry metadata"
    );
}

#[test]
fn mapping_without_painting_matches_the_paint() {
    let picture = record(card);
    for (_, projection) in projections() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
        let mut frame = Frame::new(&mut buffer);
        let mut cx = PaintCx::new(&mut frame);
        cx.with_child(3, 2, LocalRect::new(0, 0, 40, 16), |cx| {
            let mapping = cx.picture_mapping(&picture, &projection);
            let draw = cx
                .draw_picture_resampled(&picture, &projection, ResampleOptions::DEFAULT)
                .unwrap();
            assert_eq!(mapping, draw.mapping);
            assert_eq!(mapping.origin(), [3, 2]);
            assert_eq!(
                Rect::new(3, 2, 40, 16).intersection(mapping.visible()),
                mapping.visible()
            );
        });
    }
}

/// A frame painted by `paint` at offset `(3, 2)` with written spans tracked: its snapshot.
fn painted_at_offset(paint: impl FnOnce(&mut PaintCx<'_, '_>)) -> String {
    let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
    let mut frame = Frame::new(&mut buffer);
    track_writes(&mut frame);
    PaintCx::new(&mut frame).with_child(3, 2, LocalRect::new(0, 0, 40, 16), paint);
    frame_snapshot(&frame)
}

#[test]
fn painting_through_a_projection_equals_drawing_its_picture() {
    let picture = record(card);
    let bounds = Rect::new(0, 0, SCENE.width, SCENE.height);
    let mut cases = projections();
    cases.push(("translate", Projection::translate(5.0, 3.0).unwrap()));
    cases.push(("offset", Projection::offset(-4, 1)));
    for (name, projection) in cases {
        let mut mappings = Vec::new();
        let painted = painted_at_offset(|cx| {
            mappings.push(cx.paint_projected(&projection, bounds, card).unwrap());
        });
        let drawn = painted_at_offset(|cx| {
            let draw = cx
                .draw_picture_resampled(&picture, &projection, ResampleOptions::DEFAULT)
                .unwrap();
            mappings.push(draw.mapping);
        });
        assert_eq!(painted, drawn, "{name}");
        assert_eq!(mappings[0], mappings[1], "{name}");
        // One projection from the picture to the terminal drives the mapping.
        assert_eq!(
            mappings[0].terminal_projection(),
            &projection.offset_by(3, 2),
            "{name}"
        );
    }
}

#[test]
fn a_context_reports_its_origin_as_a_projection() {
    let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
    let mut frame = Frame::new(&mut buffer);
    let mut cx = PaintCx::new(&mut frame);
    assert_eq!(cx.projection(), Projection::IDENTITY);
    cx.with_child(3, 2, LocalRect::new(0, 0, 4, 4), |cx| {
        cx.with_child(-1, 5, LocalRect::new(0, 0, 4, 4), |cx| {
            assert_eq!(cx.projection().translation(), Some([2, 7]));
        });
    });
}

#[test]
fn thumbnails_fit_their_size_and_keep_the_picture_recognizable() {
    let picture = record(card);
    let thumbnail = picture
        .thumbnail(Size::new(12, 4), ResampleOptions::DEFAULT)
        .unwrap();
    assert_eq!(thumbnail.bounds(), Rect::new(0, 0, 12, 4));
    // Every cell is drawn (the card is opaque), in the card's background.
    let buffer = thumbnail.buffer();
    for y in 0..4 {
        for x in 0..12 {
            assert_eq!(
                buffer.get(Point::new(x, y)).unwrap().style.bg,
                Some(Color::Rgb(20, 24, 48)),
                "{x},{y}"
            );
        }
    }
    // The border's corners still show ink.
    for point in [
        Point::new(0, 0),
        Point::new(11, 0),
        Point::new(0, 3),
        Point::new(11, 3),
    ] {
        assert_ne!(buffer.get(point).unwrap().symbol.as_str(), " ", "{point:?}");
    }
    // Hits carry over; a thumbnail of the picture's own size replays it exactly.
    assert_eq!(thumbnail.hits().regions()[0].area, Rect::new(0, 0, 12, 4));
    let same = picture.thumbnail(SCENE, ResampleOptions::DEFAULT).unwrap();
    assert_eq!(same.buffer(), picture.buffer());
    assert_eq!(same.hits(), picture.hits());
    let empty = picture
        .thumbnail(Size::new(0, 3), ResampleOptions::DEFAULT)
        .unwrap();
    assert!(empty.bounds().is_empty());
}

fn arbitrary_projection() -> impl Strategy<Value = Projection> {
    (
        0.2_f64..3.0,
        0.5_f64..2.0,
        -1.2_f64..1.2,
        -0.6_f64..0.6,
        -8.0_f64..30.0,
        -4.0_f64..14.0,
        prop::bool::ANY,
    )
        .prop_filter_map(
            "invertible",
            |(scale, aspect, angle, skew, dx, dy, perspective)| {
                let linear = Projection::scale_xy(scale, scale * aspect)
                    .ok()?
                    .then(&Projection::skew(skew, 0.0).ok()?)
                    .ok()?
                    .then(&Projection::rotate(angle).ok()?)
                    .ok()?
                    .then(&Projection::translate(dx, dy).ok()?)
                    .ok()?;
                if !perspective {
                    return Some(linear);
                }
                let m = linear.matrix();
                Projection::from_matrix([
                    m[0],
                    m[1],
                    m[2],
                    m[3],
                    m[4],
                    m[5],
                    0.01 * skew,
                    0.004 * angle,
                    1.0,
                ])
                .ok()
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn resampling_is_deterministic_bounded_and_routes_hits(projection in arbitrary_projection()) {
        let picture = record(card);
        let paint_over = |buffer: &mut Buffer| -> PictureMapping {
            let mut frame = Frame::new(buffer);
            let mut cx = PaintCx::new(&mut frame);
            cx.fill(LocalRect::new(0, 0, FRAME.width, FRAME.height), "·", Style::new());
            cx.draw_picture_resampled(&picture, &projection, ResampleOptions::DEFAULT)
                .unwrap()
                .mapping
        };
        let mut first = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
        let mapping = paint_over(&mut first);
        let mut second = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
        paint_over(&mut second);
        prop_assert!(first == second);
        let visible = mapping.visible();
        for y in 0..FRAME.height {
            for x in 0..FRAME.width {
                let point = Point::new(x, y);
                if !visible.contains(point) {
                    prop_assert_eq!(first.get(point).unwrap().symbol.as_str(), "·");
                }
            }
        }
        assert_wide_intact(&first);
        assert_routing(&picture, &projection);
    }

    #[test]
    fn clipped_resampling_writes_only_inside_the_clip(
        projection in arbitrary_projection(),
        clip in (0_u16..FRAME.width, 0_u16..FRAME.height, 1_u16..12, 1_u16..6),
    ) {
        // Wide glyphs at both column parities, so the clip's edges cut through them.
        let picture = PictureRecording::new(Rect::new(0, 0, 9, 3))
            .record(|cx| {
                cx.write_line(LocalRect::new(0, 0, 9, 1), &Line::from("界界界界a"));
                cx.write_line(LocalRect::new(0, 1, 9, 1), &Line::from("a界界界界"));
                cx.write_line(LocalRect::new(0, 2, 9, 1), &Line::from("界a界a界"));
            })
            .unwrap();
        let (left, top, width, height) = clip;
        let clip = Rect::new(left, top, width, height).intersection(Rect::new(
            0,
            0,
            FRAME.width,
            FRAME.height,
        ));
        let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME.width, FRAME.height));
        let mut frame = Frame::new(&mut buffer);
        let mut cx = PaintCx::new(&mut frame);
        cx.fill(LocalRect::new(0, 0, FRAME.width, FRAME.height), "·", Style::new());
        cx.with_child(
            0,
            0,
            LocalRect::new(i32::from(clip.x), i64::from(clip.y), clip.width, clip.height),
            |cx| {
                cx.draw_picture_resampled(&picture, &projection, ResampleOptions::DEFAULT)
                    .unwrap();
            },
        );
        let buffer = frame.buffer();
        for y in 0..FRAME.height {
            for x in 0..FRAME.width {
                let point = Point::new(x, y);
                if !clip.contains(point) {
                    prop_assert_eq!(buffer.get(point).unwrap().symbol.as_str(), "·");
                }
            }
        }
        assert_wide_intact(buffer);
    }
}
