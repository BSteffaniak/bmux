//! Behavior tests for row-level diff layout.

use super::*;
use crate::diff_viewer::DiffViewerStyle;
use bmux_tui::buffer::Buffer;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::prelude::Color;
use bmux_tui::selection::painted_text_cells;

const TEXTS: &[&str] = &[
    "",
    "plain ascii content that is long enough to wrap",
    "東京都の天気は晴れです。明日も晴れ",
    "family 👨‍👩‍👧‍👦 faces 😀😃 flags 🇯🇵",
    "e\u{301}a\u{308}o\u{302} combining e\u{301}\u{302} marks",
    "zero\u{200b}width\u{200b}\u{200b}joins",
    "\u{200b}leading zero width",
    "tab\tseparated\tcontrol",
    "界",
];

fn style() -> DiffViewerStyle {
    DiffViewerStyle::default()
}

fn painted_width(line: &Line) -> usize {
    line.spans
        .iter()
        .flat_map(|span| bmux_unicode_segmentation::graphemes(&span.content))
        .map(|grapheme| usize::from(painted_grapheme_width(grapheme)))
        .sum()
}

fn paint(layout: &DiffRowLayout) -> Buffer {
    let width = u16::try_from(layout.width() + 4).unwrap();
    let height = u16::try_from(layout.height()).unwrap();
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
    for (row, line) in layout.rows().iter().enumerate() {
        let y = u16::try_from(row).unwrap();
        buffer.write_line(Rect::new(0, y, width, 1), line);
    }
    buffer
}

fn symbol(buffer: &Buffer, column: usize, row: usize) -> String {
    buffer
        .get(Point::new(
            u16::try_from(column).unwrap(),
            u16::try_from(row).unwrap(),
        ))
        .map(|cell| cell.symbol.to_string())
        .unwrap_or_default()
}

fn row_text(buffer: &Buffer, columns: Range<usize>, row: usize) -> String {
    columns.map(|column| symbol(buffer, column, row)).collect()
}

const fn unified(kind: DiffLineKind, text: DiffRowText<'_>) -> DiffRowItem<'_> {
    DiffRowItem::Unified {
        kind,
        old_line: Some(41),
        new_line: Some(42),
        text,
    }
}

const fn options(shape: DiffGutterShape, overflow: DiffRowOverflow) -> DiffRowOptions {
    DiffRowOptions::new(DiffRowGutter::for_max_line_number(9_999, shape)).with_overflow(overflow)
}

/// An inset like a frame's: one cell before, an edge and a shadow cell after.
const FRAME_INSET: DiffColumnInset = DiffColumnInset::new(1, 2);

const SHAPES: [DiffGutterShape; 2] = [
    DiffGutterShape::LineNumbersThenMarker,
    DiffGutterShape::MarkerThenLineNumber,
];

const OVERFLOWS: [DiffRowOverflow; 4] = [
    DiffRowOverflow::Wrap,
    DiffRowOverflow::Truncate,
    DiffRowOverflow::Scroll { offset: 0 },
    DiffRowOverflow::Scroll { offset: 3 },
];

const fn side_by_side<'a>(old: &'a str, new: &'a str) -> DiffRowItem<'a> {
    DiffRowItem::SideBySide {
        old: Some(DiffRowCell::new(
            DiffLineKind::Removed,
            Some(7),
            DiffRowText::plain(old),
        )),
        new: Some(DiffRowCell::new(
            DiffLineKind::Added,
            Some(8),
            DiffRowText::plain(new),
        )),
    }
}

/// A laid-out item with the old-side and new-side texts it was built from.
struct Laid<'a> {
    layout: DiffRowLayout,
    old: &'a str,
    new: &'a str,
}

impl Laid<'_> {
    const fn source(&self, side: DiffSourceSide) -> &str {
        match side {
            DiffSourceSide::Old => self.old,
            DiffSourceSide::New => self.new,
        }
    }
}

/// Every item shape the layout produces, at one width.
fn all_layouts(text: &str, width: u16) -> Vec<Laid<'_>> {
    let mut output = Vec::new();
    for shape in SHAPES {
        for (overflow, inset) in OVERFLOWS
            .into_iter()
            .flat_map(|overflow| [(overflow, None), (overflow, Some(FRAME_INSET))])
        {
            let plain = options(shape, overflow);
            let options = inset.map_or(plain, |inset| {
                plain
                    .with_inset(DiffSourceSide::Old, inset)
                    .with_inset(DiffSourceSide::New, inset)
            });
            for kind in [
                DiffLineKind::Added,
                DiffLineKind::Removed,
                DiffLineKind::Context,
            ] {
                output.push(Laid {
                    layout: layout_diff_row(
                        unified(kind, DiffRowText::plain(text)),
                        width,
                        options,
                        &style(),
                    ),
                    old: text,
                    new: text,
                });
            }
            output.push(Laid {
                layout: layout_diff_row(side_by_side(text, "short"), width, options, &style()),
                old: text,
                new: "short",
            });
            output.push(Laid {
                layout: layout_diff_row(
                    DiffRowItem::SideBySide {
                        old: None,
                        new: Some(DiffRowCell::new(
                            DiffLineKind::Added,
                            Some(1),
                            DiffRowText::plain(text),
                        )),
                    },
                    width,
                    options,
                    &style(),
                ),
                old: "",
                new: text,
            });
        }
    }
    output
}

#[test]
fn every_row_is_exactly_the_requested_width() {
    for text in TEXTS {
        for width in 0..48_u16 {
            for laid in all_layouts(text, width) {
                assert!(laid.layout.height() >= 1, "{text:?} {width}");
                for row in laid.layout.rows() {
                    assert_eq!(
                        painted_width(row),
                        usize::from(width),
                        "{text:?} width={width} row={row:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn zero_width_is_one_empty_row_without_hit_regions() {
    for laid in all_layouts("content", 0) {
        assert_eq!(laid.layout.height(), 1);
        assert_eq!(laid.layout.rows()[0].spans, []);
        assert_eq!(laid.layout.segments(), []);
        assert_eq!(laid.layout.hit(0, 0), None);
    }
}

#[test]
fn wrapped_segments_cover_the_source_exactly_once() {
    for text in TEXTS {
        for width in 1..48_u16 {
            for shape in SHAPES {
                let layout = layout_diff_row(
                    unified(DiffLineKind::Added, DiffRowText::plain(text)),
                    width,
                    options(shape, DiffRowOverflow::Wrap),
                    &style(),
                );
                let mut byte = 0;
                let mut grapheme = 0;
                for (row, segment) in layout.segments().iter().enumerate() {
                    assert_eq!(segment.row, row);
                    assert_eq!(segment.bytes.start, byte, "{text:?} {width}");
                    assert_eq!(segment.graphemes.start, grapheme);
                    assert_eq!(segment.continuation, row > 0);
                    assert_eq!(segment.side, DiffSourceSide::New);
                    assert_eq!(segment.line, Some(42));
                    byte = segment.bytes.end;
                    grapheme = segment.graphemes.end;
                }
                assert_eq!(byte, text.len(), "{text:?} {width}");
                assert_eq!(grapheme, bmux_unicode_segmentation::graphemes(text).count());
                assert_eq!(layout.segments().len(), layout.height());
            }
        }
    }
}

/// Selection units of a segment, hit testing, and painted cells must all
/// describe the same cells.
#[test]
fn hit_regions_selection_cells_and_paint_agree() {
    for text in TEXTS {
        for width in [0_u16, 1, 2, 5, 9, 14, 17, 23, 40] {
            for laid in all_layouts(text, width) {
                let layout = &laid.layout;
                let buffer = paint(layout);
                for segment in layout.segments() {
                    let source = laid.source(segment.side);
                    assert_segment_agrees(layout, &buffer, segment, source);
                }
            }
        }
    }
}

fn assert_segment_agrees(
    layout: &DiffRowLayout,
    buffer: &Buffer,
    segment: &DiffRowSegment,
    source: &str,
) {
    let units = layout.selection_cells(segment);
    if !source[segment.bytes.clone()].contains('\t') {
        // Without tabs the units are exactly the buffer's own advance over the row's text.
        let painted = painted_text_cells(
            &source[segment.bytes.clone()],
            segment.bytes.start,
            u16::try_from(segment.content.end.saturating_sub(segment.x)).unwrap(),
        )
        .into_iter()
        .map(|cell| {
            SelectionCell::new(
                cell.x + u16::try_from(segment.x).unwrap(),
                cell.width,
                cell.source_range(),
            )
        })
        .collect::<Vec<_>>();
        if units.is_empty() {
            // A row without painted graphemes has no units; the buffer helper reports one
            // boundary unit for an empty or all-zero-width row instead.
            assert!(painted.len() <= 1, "{source:?} {segment:?}");
        } else {
            assert_eq!(units, painted, "{source:?} {segment:?}");
        }
    }
    for unit in &units {
        assert!(usize::from(unit.x) >= segment.content.start);
        assert!(usize::from(unit.x + unit.width) <= segment.content.end);
        let grapheme = bmux_unicode_segmentation::graphemes(&source[unit.source_range()])
            .find(|grapheme| *grapheme == "\t" || painted_grapheme_width(grapheme) > 0)
            .expect("a painted grapheme");
        let x = usize::from(unit.x);
        let cells = x..x + usize::from(unit.width);
        if grapheme == "\t" {
            assert_eq!(
                row_text(buffer, cells.clone(), segment.row),
                " ".repeat(cells.len())
            );
        } else if grapheme.chars().any(char::is_control) {
            assert_eq!(symbol(buffer, x, segment.row), "\u{fffd}");
        } else {
            assert_eq!(
                symbol(buffer, x, segment.row),
                grapheme,
                "{source:?} {segment:?}"
            );
        }
        for column in cells.clone() {
            let hit = layout.hit(segment.row, column).expect("content hit");
            assert_eq!(hit.target, DiffRowHitTarget::Content);
            assert_eq!(hit.side, segment.side);
            assert_eq!(hit.line, segment.line);
            assert_eq!(hit.byte_offset, unit.start, "{source:?} column={column}");
        }
        assert!(
            layout
                .source_cells(segment.side, unit.source_range())
                .iter()
                .any(|covered| covered.row == segment.row && covered.cells == cells),
            "{source:?} {segment:?}"
        );
    }
    if units.is_empty() {
        assert!(
            layout
                .source_cells(segment.side, segment.bytes.clone())
                .iter()
                .all(|covered| covered.row != segment.row)
        );
    }
    for column in segment.cells.start..segment.content.start {
        let hit = layout.hit(segment.row, column).expect("gutter hit");
        assert_eq!(hit.target, DiffRowHitTarget::Gutter);
        assert_eq!(hit.byte_offset, segment.bytes.start);
    }
}

/// Content text of a unified row (gutter excluded), as painted.
fn content_rows(text: &str, width: u16, options: DiffRowOptions) -> Vec<String> {
    let layout = layout_diff_row(
        unified(DiffLineKind::Context, DiffRowText::plain(text)),
        width,
        options,
        &style(),
    );
    let buffer = paint(&layout);
    layout
        .segments()
        .iter()
        .map(|segment| row_text(&buffer, segment.content.clone(), segment.row))
        .collect()
}

#[test]
fn tabs_expand_to_tab_stops_of_the_whole_line() {
    let gutter = DiffRowGutter::for_max_line_number(9, DiffGutterShape::MarkerThenLineNumber);
    let options = DiffRowOptions::new(gutter).with_tab_width(4);
    let prefix = gutter.unified_width();
    let width = u16::try_from(prefix + 12).unwrap();
    // Stops every four columns, counted from the start of the line.
    assert_eq!(content_rows("\tx", width, options), ["    x       "]);
    assert_eq!(
        content_rows("ab\tc\t界\td", width, options),
        ["ab  c   界  ", "d           "]
    );
    // The default stop is eight cells; zero is treated as one.
    assert_eq!(
        content_rows(
            "a\tb",
            u16::try_from(prefix + 10).unwrap(),
            DiffRowOptions::new(gutter)
        ),
        ["a       b "]
    );
    assert_eq!(
        content_rows("a\t\tb", width, options.with_tab_width(0)),
        ["a  b        "]
    );
    // Wrapping moves a tab to the next row whole, keeping line-relative stops: after the
    // break at column 12 the tab (column 14) expands to column 16.
    assert_eq!(
        content_rows("0123456789ab\t\tz", width, options.with_tab_width(4)),
        ["0123456789ab", "        z   "]
    );
    // A tab wider than the content area fills it rather than taking an unpainted row.
    let narrow = u16::try_from(prefix + 3).unwrap();
    assert_eq!(
        content_rows("\tab", narrow, options.with_tab_width(8)),
        ["   ", "ab "]
    );
    // Truncation and horizontal scrolling place tabs at the same columns.
    assert_eq!(
        content_rows(
            "a\tbcdefghijk",
            width,
            options.with_overflow(DiffRowOverflow::Truncate)
        ),
        ["a   bcdefgh…"]
    );
    assert_eq!(
        content_rows(
            "a\tbc",
            width,
            options.with_overflow(DiffRowOverflow::Scroll { offset: 2 })
        ),
        ["  bc        "]
    );
}

#[test]
fn tab_selection_units_cover_the_whole_expansion() {
    let gutter = DiffRowGutter::for_max_line_number(9, DiffGutterShape::MarkerThenLineNumber);
    let options = DiffRowOptions::new(gutter).with_tab_width(4);
    let layout = layout_diff_row(
        unified(DiffLineKind::Added, DiffRowText::plain("a\t界\u{200b}\tb")),
        40,
        options,
        &style(),
    );
    let start = gutter.unified_width();
    let column = |offset: usize| u16::try_from(start + offset).unwrap();
    assert_eq!(
        layout.selection_cells(&layout.segments()[0]),
        vec![
            SelectionCell::new(column(0), 1, 0..1),
            SelectionCell::new(column(1), 3, 1..2),
            SelectionCell::new(column(4), 2, 2..8),
            SelectionCell::new(column(6), 2, 8..9),
            SelectionCell::new(column(8), 1, 9..10),
        ]
    );
    // A hit anywhere in the expansion resolves to the tab's byte.
    for offset in 1..4 {
        assert_eq!(layout.hit(0, start + offset).unwrap().byte_offset, 1);
    }
    assert_eq!(
        layout.source_cells(DiffSourceSide::New, 1..2),
        vec![DiffRowCells {
            row: 0,
            cells: start + 1..start + 4
        }]
    );
}

#[test]
fn tabs_measure_like_they_lay_out() {
    for text in ["\t", "a\tb\tc\td", "\t\t\t\t\t\t", "界\t界\t界\t"] {
        for tab_width in [1, 2, 4, 8] {
            for width in 0..40_u16 {
                let options = options(DiffGutterShape::MarkerThenLineNumber, DiffRowOverflow::Wrap)
                    .with_tab_width(tab_width);
                let item = unified(DiffLineKind::Context, DiffRowText::plain(text));
                assert_eq!(
                    diff_row_height(item, width, options),
                    layout_diff_row(item, width, options, &style()).height(),
                    "{text:?} tab={tab_width} width={width}"
                );
            }
        }
    }
}

#[test]
fn gutter_is_derived_once_and_aligns_every_row() {
    let gutter = DiffRowGutter::for_max_line_number(12_345, DiffGutterShape::LineNumbersThenMarker);
    assert_eq!(gutter.number_width, 5);
    for (old_line, new_line) in [(Some(1), Some(1)), (None, Some(99)), (Some(12_345), None)] {
        let layout = layout_diff_row(
            DiffRowItem::Unified {
                kind: DiffLineKind::Context,
                old_line,
                new_line,
                text: DiffRowText::plain("body"),
            },
            30,
            DiffRowOptions::new(gutter),
            &style(),
        );
        let buffer = paint(&layout);
        assert_eq!(layout.columns()[0].content.start, gutter.unified_width());
        assert_eq!(symbol(&buffer, gutter.unified_width(), 0), "b");
        let old = old_line.map_or_else(String::new, |line| line.to_string());
        let new = new_line.map_or_else(String::new, |line| line.to_string());
        assert_eq!(row_text(&buffer, 1..6, 0), format!("{old:>5}"));
        assert_eq!(row_text(&buffer, 7..12, 0), format!("{new:>5}"));
    }
}

#[test]
fn compact_gutter_shows_one_number_and_a_placeholder() {
    let gutter = DiffRowGutter::new(3, DiffGutterShape::MarkerThenLineNumber);
    let render = |old_line, new_line| {
        let layout = layout_diff_row(
            DiffRowItem::Unified {
                kind: DiffLineKind::Removed,
                old_line,
                new_line,
                text: DiffRowText::plain("x"),
            },
            20,
            DiffRowOptions::new(gutter),
            &style(),
        );
        row_text(&paint(&layout), 0..gutter.unified_width(), 0)
    };
    assert_eq!(render(Some(5), None), "  -  5 │ ");
    assert_eq!(render(Some(5), Some(9)), "  -  9 │ ");
    assert_eq!(render(None, None), "  -  · │ ");
}

#[test]
fn oversized_numbers_never_render_partially() {
    let gutter = DiffRowGutter::new(2, DiffGutterShape::LineNumbersThenMarker);
    let layout = layout_diff_row(
        DiffRowItem::Unified {
            kind: DiffLineKind::Added,
            old_line: None,
            new_line: Some(12_345),
            text: DiffRowText::plain("x"),
        },
        20,
        DiffRowOptions::new(gutter),
        &style(),
    );
    let row = row_text(&paint(&layout), 0..20, 0);
    assert!(!row.contains('1') && !row.contains('5'), "{row:?}");
    assert!(row.starts_with("     … + x"), "{row:?}");
}

#[test]
fn narrow_columns_degrade_explicitly() {
    let options = options(
        DiffGutterShape::LineNumbersThenMarker,
        DiffRowOverflow::Wrap,
    );
    let gutter = options.gutter.unified_width();
    let at = |width: usize| {
        layout_diff_row(
            unified(DiffLineKind::Added, DiffRowText::plain("abc")),
            u16::try_from(width).unwrap(),
            options,
            &style(),
        )
    };
    let full = at(gutter);
    assert_eq!(full.columns()[0].gutter, DiffGutterMode::Full);
    assert!(full.columns()[0].content.is_empty());
    assert_eq!(
        full.segments()[0].bytes,
        0..3,
        "unpainted content stays mapped"
    );

    let marker = at(gutter - 1);
    assert_eq!(marker.columns()[0].gutter, DiffGutterMode::MarkerOnly);
    assert_eq!(marker.columns()[0].content, 1..gutter - 1);
    let buffer = paint(&marker);
    assert_eq!(symbol(&buffer, 0, 0), "+");
    assert_eq!(symbol(&buffer, 1, 0), "a");

    let hidden = at(1);
    assert_eq!(hidden.columns()[0].gutter, DiffGutterMode::Hidden);
    assert_eq!(hidden.height(), 3);
    assert_eq!(symbol(&paint(&hidden), 0, 2), "c");

    assert_eq!(at(0).columns()[0].gutter, DiffGutterMode::Empty);
}

#[test]
fn wide_graphemes_never_overflow_a_one_cell_area() {
    let layout = layout_diff_row(
        unified(DiffLineKind::Context, DiffRowText::plain("a界b")),
        1,
        options(
            DiffGutterShape::LineNumbersThenMarker,
            DiffRowOverflow::Wrap,
        ),
        &style(),
    );
    assert_eq!(layout.height(), 3);
    let buffer = paint(&layout);
    assert_eq!(symbol(&buffer, 0, 0), "a");
    assert_eq!(symbol(&buffer, 0, 1), " ", "unpainted reservation");
    assert_eq!(symbol(&buffer, 0, 2), "b");
    assert_eq!(layout.segments()[1].bytes, 1..4);
    assert_eq!(layout.hit(1, 0).map(|hit| hit.byte_offset), Some(4));
    assert_eq!(layout.source_cells(DiffSourceSide::New, 1..4), []);
}

#[test]
fn truncation_marks_clipped_content_and_maps_only_visible_bytes() {
    let options = options(
        DiffGutterShape::LineNumbersThenMarker,
        DiffRowOverflow::Truncate,
    );
    let content = options.gutter.unified_width();
    let layout = layout_diff_row(
        unified(DiffLineKind::Added, DiffRowText::plain("東京abcdef")),
        u16::try_from(content + 6).unwrap(),
        options,
        &style(),
    );
    assert_eq!(layout.height(), 1);
    let buffer = paint(&layout);
    let shown = row_text(&buffer, content..content + 6, 0).replace(' ', "");
    assert_eq!(shown, "東京a…");
    assert_eq!(layout.segments()[0].bytes, 0..7);
    assert_eq!(
        layout.hit(0, content + 5).map(|hit| hit.byte_offset),
        Some(7)
    );

    let fits = layout_diff_row(
        unified(DiffLineKind::Added, DiffRowText::plain("東京")),
        u16::try_from(content + 4).unwrap(),
        options,
        &style(),
    );
    let shown = row_text(&paint(&fits), content..content + 4, 0).replace(' ', "");
    assert_eq!(shown, "東京");
}

#[test]
fn horizontal_scroll_blanks_cut_graphemes_and_shifts_mapping() {
    let gutter = DiffRowGutter::new(1, DiffGutterShape::LineNumbersThenMarker);
    let content = gutter.unified_width();
    let layout = layout_diff_row(
        unified(DiffLineKind::Context, DiffRowText::plain("東京ab")),
        u16::try_from(content + 4).unwrap(),
        DiffRowOptions::new(gutter).with_overflow(DiffRowOverflow::Scroll { offset: 1 }),
        &style(),
    );
    let segment = &layout.segments()[0];
    assert_eq!(segment.bytes, 3..7);
    assert_eq!(segment.x, content + 1);
    let buffer = paint(&layout);
    assert_eq!(symbol(&buffer, content, 0), " ");
    assert_eq!(symbol(&buffer, content + 1, 0), "京");
    assert_eq!(symbol(&buffer, content + 3, 0), "a");
    assert_eq!(layout.hit(0, content).map(|hit| hit.byte_offset), Some(3));

    let past_end = layout_diff_row(
        unified(DiffLineKind::Context, DiffRowText::plain("ab")),
        u16::try_from(content + 4).unwrap(),
        DiffRowOptions::new(gutter).with_overflow(DiffRowOverflow::Scroll { offset: 10 }),
        &style(),
    );
    assert_eq!(past_end.segments()[0].bytes, 2..2);
}

#[test]
fn side_by_side_maps_each_side_and_pads_the_shorter_one() {
    let gutter = DiffRowGutter::new(2, DiffGutterShape::LineNumbersThenMarker);
    let layout = layout_diff_row(
        side_by_side("old text that wraps", "new"),
        31,
        DiffRowOptions::new(gutter),
        &style(),
    );
    let [old, new] = layout.columns() else {
        panic!("two columns");
    };
    assert_eq!(old.cells, 0..15);
    assert_eq!(new.cells, 16..31);
    assert!(layout.hit(0, 15).is_none(), "divider has no source");
    assert_eq!(symbol(&paint(&layout), 15, 0), "│");
    assert!(layout.height() > 1);
    for row in 0..layout.height() {
        assert_eq!(
            layout.hit(row, 20).map(|hit| hit.side),
            Some(DiffSourceSide::New)
        );
        assert_eq!(
            layout.hit(row, 3).map(|hit| hit.side),
            Some(DiffSourceSide::Old)
        );
    }
    let padded = layout.hit(layout.height() - 1, 28).unwrap();
    assert_eq!(padded.line, Some(8));
    assert_eq!(
        padded.byte_offset, 3,
        "padding rows map to the end of the line"
    );
    assert_eq!(layout.hit(0, 3).map(|hit| hit.line), Some(Some(7)));
}

#[test]
fn side_by_side_absent_side_is_blank_and_unmapped() {
    let layout = layout_diff_row(
        DiffRowItem::SideBySide {
            old: None,
            new: Some(DiffRowCell::new(
                DiffLineKind::Added,
                Some(3),
                DiffRowText::plain("added"),
            )),
        },
        40,
        DiffRowOptions::new(DiffRowGutter::new(
            2,
            DiffGutterShape::LineNumbersThenMarker,
        ))
        .with_columns(DiffSplitColumns::OldWidth(10)),
        &style(),
    );
    assert!(!layout.columns()[0].present);
    assert_eq!(layout.columns()[0].cells, 0..10);
    assert_eq!(layout.columns()[1].cells, 11..40);
    for column in 0..11 {
        assert!(layout.hit(0, column).is_none());
    }
    assert!(
        layout
            .segments()
            .iter()
            .all(|segment| segment.side == DiffSourceSide::New)
    );
}

#[test]
fn emphasis_and_syntax_style_exactly_their_graphemes() {
    let style = style();
    let keyword = Style::new().fg(Color::Magenta);
    let syntax = [DiffSyntaxRange::new(0, 3, keyword)];
    // "東京x": bytes 4..11.
    let changed = [ChangedRange::new(4, 11)];
    let text = "let 東京x = 1";
    let gutter = DiffRowGutter::new(1, DiffGutterShape::LineNumbersThenMarker);
    let layout = layout_diff_row(
        unified(
            DiffLineKind::Added,
            DiffRowText::plain(text)
                .with_syntax(&syntax)
                .with_changed_ranges(&changed),
        ),
        40,
        DiffRowOptions::new(gutter),
        &style,
    );
    let buffer = paint(&layout);
    let content = gutter.unified_width();
    let cell_style = |column: usize| {
        buffer
            .get(Point::new(u16::try_from(column).unwrap(), 0))
            .unwrap()
            .style
    };
    let base = style.added_row.patch(style.added);
    assert_eq!(cell_style(content), base.patch(keyword));
    assert_eq!(cell_style(content + 3), base, "space is unstyled");
    assert_eq!(cell_style(content + 4), base.patch(style.added_emphasis));
    assert_eq!(
        cell_style(content + 8),
        base.patch(style.added_emphasis),
        "x"
    );
    assert_eq!(cell_style(content + 9), base, "after the changed range");
    assert_eq!(
        cell_style(39),
        style.added_row,
        "padding uses the row style"
    );
}

#[test]
fn resizing_relays_out_deterministically() {
    let text = TEXTS[3];
    let options = options(
        DiffGutterShape::LineNumbersThenMarker,
        DiffRowOverflow::Wrap,
    );
    let at = |width| {
        layout_diff_row(
            unified(DiffLineKind::Added, DiffRowText::plain(text)),
            width,
            options,
            &style(),
        )
    };
    let wide = at(80);
    let narrow = at(20);
    assert_eq!(wide.height(), 1);
    assert!(narrow.height() > 2);
    assert_eq!(wide, at(80));
    let anchor = narrow.segments()[2].bytes.start;
    let row = wide
        .segments()
        .iter()
        .find(|segment| segment.bytes.contains(&anchor))
        .map(|segment| segment.row);
    assert_eq!(row, Some(0), "source offsets resolve to rows at any width");
}

#[test]
fn line_number_digits_are_computed_once() {
    assert_eq!(DiffRowGutter::line_number_digits(0), 1);
    assert_eq!(DiffRowGutter::line_number_digits(9), 1);
    assert_eq!(DiffRowGutter::line_number_digits(10), 2);
    assert_eq!(DiffRowGutter::line_number_digits(u32::MAX), 10);
}

#[test]
fn height_only_measurement_matches_the_laid_out_rows() {
    let gutters = [
        DiffRowGutter::new(4, DiffGutterShape::LineNumbersThenMarker),
        DiffRowGutter::new(2, DiffGutterShape::MarkerThenLineNumber),
    ];
    let overflows = [
        DiffRowOverflow::Wrap,
        DiffRowOverflow::Truncate,
        DiffRowOverflow::Scroll { offset: 3 },
    ];
    for text in TEXTS {
        for width in 0..48_u16 {
            for gutter in gutters {
                for overflow in overflows {
                    for (columns, inset) in [
                        (DiffSplitColumns::Even, DiffColumnInset::NONE),
                        (DiffSplitColumns::OldWidth(5), DiffColumnInset::NONE),
                        (DiffSplitColumns::Even, FRAME_INSET),
                        (DiffSplitColumns::OldWidth(20), DiffColumnInset::new(3, 0)),
                    ] {
                        let options = DiffRowOptions::new(gutter)
                            .with_overflow(overflow)
                            .with_columns(columns)
                            .with_inset(DiffSourceSide::New, inset);
                        let items = [
                            unified(DiffLineKind::Added, DiffRowText::plain(text)),
                            DiffRowItem::SideBySide {
                                old: Some(DiffRowCell::new(
                                    DiffLineKind::Removed,
                                    Some(1),
                                    DiffRowText::plain(text),
                                )),
                                new: Some(DiffRowCell::new(
                                    DiffLineKind::Added,
                                    Some(1),
                                    DiffRowText::plain("short"),
                                )),
                            },
                            DiffRowItem::SideBySide {
                                old: None,
                                new: Some(DiffRowCell::new(
                                    DiffLineKind::Added,
                                    Some(12_345),
                                    DiffRowText::plain(text),
                                )),
                            },
                        ];
                        for item in items {
                            assert_eq!(
                                diff_row_height(item, width, options),
                                layout_diff_row(item, width, options, &style()).height(),
                                "{text:?} at {width} with {options:?}: {item:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Badges of different cell widths: ASCII, a wide CJK grapheme, and an emoji.
fn badges() -> Vec<Vec<Span>> {
    vec![
        vec![Span::styled("[3]", Style::default().fg(Color::Yellow))],
        vec![Span::raw("["), Span::raw("界"), Span::raw("]")],
        vec![Span::raw("😀")],
    ]
}

const FITS: [DiffTrailingFit; 2] = [DiffTrailingFit::Reserve, DiffTrailingFit::IfRoom];

/// Items whose new side (and unified line) carry `trailing`.
fn trailing_items<'a>(text: &'a str, trailing: DiffRowTrailing<'a>) -> Vec<DiffRowItem<'a>> {
    vec![
        unified(
            DiffLineKind::Added,
            DiffRowText::plain(text).with_trailing(trailing),
        ),
        DiffRowItem::SideBySide {
            old: Some(DiffRowCell::new(
                DiffLineKind::Removed,
                Some(1),
                DiffRowText::plain(text),
            )),
            new: Some(DiffRowCell::new(
                DiffLineKind::Added,
                Some(1),
                DiffRowText::plain(text).with_trailing(trailing),
            )),
        },
    ]
}

/// The same item without any trailing adornment.
fn without_trailing(item: DiffRowItem<'_>) -> DiffRowItem<'_> {
    fn strip(mut text: DiffRowText<'_>) -> DiffRowText<'_> {
        text.trailing = None;
        text
    }
    match item {
        DiffRowItem::Unified {
            kind,
            old_line,
            new_line,
            text,
        } => DiffRowItem::Unified {
            kind,
            old_line,
            new_line,
            text: strip(text),
        },
        DiffRowItem::SideBySide { old, new } => DiffRowItem::SideBySide {
            old: old.map(|cell| DiffRowCell::new(cell.kind, cell.line, strip(cell.text))),
            new: new.map(|cell| DiffRowCell::new(cell.kind, cell.line, strip(cell.text))),
        },
    }
}

#[test]
fn trailing_adornments_are_painted_where_reported_and_never_under_content() {
    for badge in badges() {
        let expected: String = badge.iter().map(|span| span.content.clone()).collect();
        for fit in FITS {
            let trailing = DiffRowTrailing::new(&badge, fit);
            for text in TEXTS {
                for width in 0..48_u16 {
                    for overflow in OVERFLOWS {
                        let options = options(DiffGutterShape::LineNumbersThenMarker, overflow);
                        for item in trailing_items(text, trailing) {
                            let layout = layout_diff_row(item, width, options, &style());
                            let context = format!("{text:?} {width} {overflow:?} {fit:?}");
                            for row in layout.rows() {
                                assert_eq!(painted_width(row), usize::from(width), "{context}");
                            }
                            assert_eq!(
                                diff_row_height(item, width, options),
                                layout.height(),
                                "{context}"
                            );
                            assert!(layout.trailing().len() <= 1, "{context}");
                            let buffer = paint(&layout);
                            for trailing in layout.trailing() {
                                assert_eq!(trailing.side, DiffSourceSide::New, "{context}");
                                assert_eq!(trailing.row, 0, "{context}");
                                assert!(trailing.cells.end <= usize::from(width), "{context}");
                                let column = layout
                                    .columns()
                                    .iter()
                                    .find(|column| column.side == DiffSourceSide::New)
                                    .unwrap();
                                assert!(
                                    trailing.cells.start >= column.content.start
                                        && trailing.cells.end == column.content.end,
                                    "right-aligned in its column's content: {context}"
                                );
                                let painted =
                                    row_text(&buffer, trailing.cells.clone(), 0).replace(' ', "");
                                assert_eq!(painted, expected, "{context}");
                                // No source grapheme is painted in the adornment's cells or
                                // the gap before it.
                                for segment in layout.segments().iter().filter(|segment| {
                                    segment.row == 0 && segment.side == DiffSourceSide::New
                                }) {
                                    for cell in layout.selection_cells(segment) {
                                        let end = usize::from(cell.x + cell.width);
                                        assert!(end < trailing.cells.start, "{context}");
                                    }
                                }
                                let middle = trailing.cells.start;
                                assert_eq!(
                                    layout.trailing_at(0, middle).map(|found| &found.cells),
                                    Some(&trailing.cells),
                                    "{context}"
                                );
                                assert_eq!(layout.trailing_at(1, middle), None, "{context}");
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn if_room_adornments_keep_the_content_geometry() {
    for badge in badges() {
        let trailing = DiffRowTrailing::new(&badge, DiffTrailingFit::IfRoom);
        for text in TEXTS {
            for width in 0..48_u16 {
                for overflow in OVERFLOWS {
                    let options = options(DiffGutterShape::MarkerThenLineNumber, overflow);
                    for item in trailing_items(text, trailing) {
                        let with = layout_diff_row(item, width, options, &style());
                        let without =
                            layout_diff_row(without_trailing(item), width, options, &style());
                        assert_eq!(with.segments(), without.segments(), "{text:?} {width}");
                        assert_eq!(with.height(), without.height(), "{text:?} {width}");
                    }
                }
            }
        }
    }
}

#[test]
fn reserved_adornments_show_on_short_and_long_lines_and_degrade_when_narrow() {
    let badge = [Span::raw("[12]")];
    let trailing = DiffRowTrailing::new(&badge, DiffTrailingFit::Reserve);
    let options = options(
        DiffGutterShape::LineNumbersThenMarker,
        DiffRowOverflow::Wrap,
    );
    let gutter = options.gutter.unified_width();
    let long = "a long line of content that keeps going well past the badge";
    for text in ["short", long] {
        let item = unified(
            DiffLineKind::Context,
            DiffRowText::plain(text).with_trailing(trailing),
        );
        let layout = layout_diff_row(item, 40, options, &style());
        assert_eq!(layout.trailing().len(), 1, "{text}");
        assert_eq!(layout.trailing()[0].cells, 36..40, "{text}");
        let buffer = paint(&layout);
        assert_eq!(row_text(&buffer, 35..40, 0), " [12]", "{text}");
    }
    // A long line wraps before the badge, so it may take more rows than without it.
    let item = unified(DiffLineKind::Context, DiffRowText::plain(long));
    let reserved = unified(
        DiffLineKind::Context,
        DiffRowText::plain(long).with_trailing(trailing),
    );
    assert!(diff_row_height(reserved, 40, options) >= diff_row_height(item, 40, options));
    // Too narrow for the badge, the gap and one content cell: nothing is reserved, and the row
    // is exactly the row without the badge.
    for width in 0..48_u16 {
        let layout = layout_diff_row(reserved, width, options, &style());
        let plain = layout_diff_row(item, width, options, &style());
        let content = layout.columns()[0].content.len();
        if content > 4 + 1 {
            assert_eq!(layout.trailing().len(), 1, "{width}");
        } else {
            assert_eq!(layout.trailing(), [], "{width}");
            assert_eq!(layout.rows(), plain.rows(), "{width}");
        }
    }
    assert!(gutter > 5);
}

#[test]
fn if_room_adornments_are_omitted_when_the_first_row_is_full() {
    let badge = [Span::raw("[1]")];
    let trailing = DiffRowTrailing::new(&badge, DiffTrailingFit::IfRoom);
    let long = "a long line of content that keeps going well past the badge";
    for overflow in [DiffRowOverflow::Wrap, DiffRowOverflow::Truncate] {
        let options = options(DiffGutterShape::LineNumbersThenMarker, overflow);
        let item = unified(
            DiffLineKind::Added,
            DiffRowText::plain(long).with_trailing(trailing),
        );
        assert_eq!(
            layout_diff_row(item, 30, options, &style()).trailing(),
            [],
            "{overflow:?}"
        );
        let short = unified(
            DiffLineKind::Added,
            DiffRowText::plain("x").with_trailing(trailing),
        );
        assert_eq!(
            layout_diff_row(short, 30, options, &style())
                .trailing()
                .len(),
            1
        );
    }
}

/// Items whose sides (and unified line) carry `lane` content.
fn lane_items<'a>(text: &'a str, lane: &'a [Span]) -> Vec<DiffRowItem<'a>> {
    vec![
        unified(
            DiffLineKind::Added,
            DiffRowText::plain(text).with_lane(lane),
        ),
        DiffRowItem::SideBySide {
            old: Some(DiffRowCell::new(
                DiffLineKind::Removed,
                Some(1),
                DiffRowText::plain(text).with_lane(lane),
            )),
            new: Some(DiffRowCell::new(
                DiffLineKind::Added,
                Some(1),
                DiffRowText::plain("short"),
            )),
        },
        DiffRowItem::SideBySide {
            old: None,
            new: Some(DiffRowCell::new(
                DiffLineKind::Added,
                Some(1),
                DiffRowText::plain(text).with_lane(lane),
            )),
        },
    ]
}

#[test]
fn lanes_reserve_the_same_cells_on_every_row_and_paint_where_reported() {
    let lanes: [&[Span]; 4] = [
        &[Span::styled("💬2", Style::default().fg(Color::Yellow))],
        &[Span::raw("#9+")],
        &[Span::raw("界界界")],
        &[],
    ];
    for lane_content in lanes {
        let expected: String = lane_content
            .iter()
            .map(|span| span.content.clone())
            .collect();
        for lane in [1_usize, 3, 4] {
            for text in TEXTS {
                for width in 0..48_u16 {
                    for overflow in OVERFLOWS {
                        let options = options(DiffGutterShape::LineNumbersThenMarker, overflow)
                            .with_lane(lane);
                        for item in lane_items(text, lane_content) {
                            let layout = layout_diff_row(item, width, options, &style());
                            let context = format!("{text:?} {width} {lane} {overflow:?}");
                            for row in layout.rows() {
                                assert_eq!(painted_width(row), usize::from(width), "{context}");
                            }
                            assert_eq!(
                                diff_row_height(item, width, options),
                                layout.height(),
                                "{context}"
                            );
                            let buffer = paint(&layout);
                            for column in layout.columns().iter().filter(|column| column.present) {
                                let Some(cells) = column.lane.clone() else {
                                    // Without a lane, the content takes the whole area.
                                    assert_eq!(column.content.end, column.cells.end, "{context}");
                                    continue;
                                };
                                assert_eq!(cells.len(), lane, "{context}");
                                assert_eq!(cells.end, column.cells.end, "{context}");
                                assert!(
                                    column.content.end + 1 == cells.start
                                        && column.content.start < column.content.end,
                                    "a gap and at least one content cell: {context}"
                                );
                                // Every row of the column keeps the lane: no source grapheme is
                                // painted in the gap or the lane.
                                for segment in layout
                                    .segments()
                                    .iter()
                                    .filter(|segment| segment.side == column.side)
                                {
                                    assert_eq!(segment.lane.as_ref(), Some(&cells), "{context}");
                                    for cell in layout.selection_cells(segment) {
                                        let end = usize::from(cell.x + cell.width);
                                        assert!(end < cells.start, "{context}");
                                    }
                                    for x in cells.clone() {
                                        assert_eq!(
                                            layout.hit(segment.row, x).map(|hit| hit.target),
                                            Some(DiffRowHitTarget::Lane),
                                            "{context}"
                                        );
                                    }
                                    if segment.row > 0 {
                                        let blank = row_text(&buffer, cells.clone(), segment.row);
                                        assert_eq!(blank.trim(), "", "{context}");
                                    }
                                }
                            }
                            for painted in layout.lanes() {
                                assert_eq!(painted.row, 0, "{context}");
                                let column = layout
                                    .columns()
                                    .iter()
                                    .find(|column| column.side == painted.side)
                                    .unwrap();
                                let lane_cells = column.lane.clone().unwrap();
                                assert_eq!(painted.cells.start, lane_cells.start, "{context}");
                                assert!(painted.cells.end <= lane_cells.end, "{context}");
                                let shown = row_text(&buffer, painted.cells.clone(), 0);
                                assert!(expected.starts_with(&shown), "{shown:?}: {context}");
                                assert_eq!(
                                    layout.lane_at(0, painted.cells.start).map(|at| &at.cells),
                                    Some(&painted.cells),
                                    "{context}"
                                );
                                assert_eq!(layout.lane_at(1, painted.cells.start), None);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn lane_content_is_clipped_whole_and_a_lane_without_content_stays_blank() {
    let options = options(
        DiffGutterShape::LineNumbersThenMarker,
        DiffRowOverflow::Wrap,
    )
    .with_lane(3);
    let wide = [Span::raw("界界")];
    let item = unified(
        DiffLineKind::Added,
        DiffRowText::plain("x").with_lane(&wide),
    );
    let layout = layout_diff_row(item, 40, options, &style());
    // Two wide graphemes need four cells: only the first is painted, never half of one.
    let painted = &layout.lanes()[0];
    assert_eq!(painted.cells.len(), 2);
    assert_eq!(row_text(&paint(&layout), painted.cells.clone(), 0), "界");
    let item = unified(DiffLineKind::Added, DiffRowText::plain("x"));
    let layout = layout_diff_row(item, 40, options, &style());
    assert_eq!(layout.lanes(), []);
    let lane = layout.columns()[0].lane.clone().unwrap();
    assert_eq!(row_text(&paint(&layout), lane, 0).trim(), "");
}

#[test]
fn lanes_are_dropped_explicitly_when_a_side_is_too_narrow() {
    let lane = 4;
    let options = options(
        DiffGutterShape::LineNumbersThenMarker,
        DiffRowOverflow::Wrap,
    )
    .with_lane(lane);
    let gutter = options.gutter.unified_width();
    let content = [Span::raw("💬2")];
    let at = |width: usize| {
        let item = unified(
            DiffLineKind::Added,
            DiffRowText::plain("text").with_lane(&content),
        );
        layout_diff_row(item, u16::try_from(width).unwrap(), options, &style())
    };
    // The narrowest side with a lane keeps one content cell and the gap.
    let narrowest = gutter + 1 + 1 + lane;
    assert!(at(narrowest).columns()[0].lane.is_some());
    let without = at(narrowest - 1);
    assert_eq!(without.columns()[0].lane, None);
    assert_eq!(without.lanes(), []);
    // A lane does not change how a line without one wraps in the same narrow area.
    assert_eq!(
        without.segments(),
        layout_diff_row(
            unified(DiffLineKind::Added, DiffRowText::plain("text")),
            u16::try_from(narrowest - 1).unwrap(),
            options,
            &style()
        )
        .segments()
    );
}

#[test]
fn rows_with_and_without_lane_content_wrap_alike() {
    // The lane is the document's: a line with lane content and one without wrap identically.
    let options =
        options(DiffGutterShape::MarkerThenLineNumber, DiffRowOverflow::Wrap).with_lane(4);
    let content = [Span::raw("💬1")];
    for text in TEXTS {
        for width in 0..48_u16 {
            let with = layout_diff_row(
                unified(
                    DiffLineKind::Context,
                    DiffRowText::plain(text).with_lane(&content),
                ),
                width,
                options,
                &style(),
            );
            let without = layout_diff_row(
                unified(DiffLineKind::Context, DiffRowText::plain(text)),
                width,
                options,
                &style(),
            );
            assert_eq!(with.segments(), without.segments(), "{text:?} {width}");
            assert_eq!(with.columns(), without.columns(), "{text:?} {width}");
        }
    }
}

#[test]
fn insets_keep_blank_cells_at_a_columns_ends_and_the_split_between_sides() {
    let options = options(
        DiffGutterShape::LineNumbersThenMarker,
        DiffRowOverflow::Wrap,
    );
    let framed = options.with_inset(DiffSourceSide::New, FRAME_INSET);
    let text = "let retry = base * 2u32.pow(attempt);";
    for width in [30_u16, 47, 80] {
        let plain = layout_diff_row(side_by_side(text, text), width, options, &style());
        let laid = layout_diff_row(side_by_side(text, text), width, framed, &style());
        // The old side and the divider are untouched; the new column keeps its cells.
        assert_eq!(plain.columns()[0], laid.columns()[0]);
        let (before, after) = (&plain.columns()[1], &laid.columns()[1]);
        assert_eq!(before.cells, after.cells, "{width}");
        assert_eq!(after.inset, FRAME_INSET);
        assert_eq!(
            framed.granted_inset(DiffSourceSide::New, true, width),
            FRAME_INSET
        );
        assert_eq!(after.content.start, before.content.start + 1);
        assert_eq!(after.content.end, before.content.end - 2);
        let buffer = paint(&laid);
        for row in 0..laid.height() {
            assert_eq!(
                row_text(&buffer, after.cells.start..after.cells.start + 1, row),
                " "
            );
            assert_eq!(
                row_text(&buffer, after.cells.end - 2..after.cells.end, row),
                "  ",
                "{width} row {row}"
            );
            // Inset cells map to no source content.
            assert!(
                laid.hit(row, after.cells.start)
                    .is_none_or(|hit| hit.target != DiffRowHitTarget::Content)
            );
        }
        for segment in laid
            .segments()
            .iter()
            .filter(|s| s.side == DiffSourceSide::New)
        {
            assert_eq!(segment.cells, after.cells);
            assert!(segment.content.start > after.cells.start);
            assert!(segment.content.end <= after.cells.end - 2);
        }
    }
}

#[test]
fn an_inset_is_granted_only_when_the_gutter_and_a_content_cell_still_fit() {
    let options = options(
        DiffGutterShape::LineNumbersThenMarker,
        DiffRowOverflow::Wrap,
    )
    .with_inset(DiffSourceSide::New, FRAME_INSET)
    .with_inset(DiffSourceSide::Old, FRAME_INSET);
    let gutter = options.gutter.unified_width();
    for width in 0..40_u16 {
        let granted = options.granted_inset(DiffSourceSide::New, false, width);
        let fits = usize::from(width) > gutter + 3;
        assert_eq!(granted.is_empty(), !fits, "{width}");
        let layout = layout_diff_row(
            unified(DiffLineKind::Added, DiffRowText::plain("界界界")),
            width,
            options,
            &style(),
        );
        if let Some(column) = layout.columns().first() {
            assert_eq!(column.inset, granted, "{width}");
            if width > 0 {
                assert_eq!(column.gutter, gutter_mode(usize::from(width), gutter).0);
            }
        }
    }
}
