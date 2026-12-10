//! Thumbnails (the plane's generic `thumbnail` detail level) of representative component pictures:
//! a table, text, charts and a code view, each recorded and resampled to half and a quarter of its
//! size. The frames are snapshotted under `tests/frame_snapshots/thumbnail_*.snap` for review, and
//! each test checks the qualities a thumbnail must keep: where the ink is, the colours, the
//! structure, and the interaction regions.
#![cfg(feature = "all")]

mod frame_snapshot_support;

use std::cell::{Cell, RefCell};

use bmux_tui::buffer::Buffer;
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::{Picture, PictureRecording};
use bmux_tui::projection::Projection;
use bmux_tui::resample::{GlyphSummary, ResampleOptions};
use bmux_tui::style::{Color, Style};
use bmux_tui::text::{Line, Span};

/// Record `paint` over a `size` picture.
fn record(size: Size, paint: impl FnOnce(&mut PaintCx<'_, '_>)) -> Picture {
    PictureRecording::new(Rect::new(0, 0, size.width, size.height))
        .record(paint)
        .unwrap()
}

/// Lay `component` out tightly in `area` and paint it there.
fn place(cx: &mut PaintCx<'_, '_>, component: &(impl Component + ?Sized), area: Rect) {
    let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
    cx.with_child(
        i32::from(area.x),
        i64::from(area.y),
        LocalRect::new(0, 0, area.width, area.height),
        |cx| component.paint(&layout, cx),
    );
}

/// The thumbnail of `picture` at `size`, snapshotted as `thumbnail_{name}`. The draw it records
/// must itself replay exactly from a picture.
fn thumbnail(name: &str, picture: &Picture, size: Size, options: ResampleOptions) -> Picture {
    let thumbnail = picture.thumbnail(size, options).unwrap();
    let scale = Projection::scale_xy(
        f64::from(size.width) / f64::from(picture.size().width),
        f64::from(size.height) / f64::from(picture.size().height),
    )
    .unwrap();
    frame_snapshot_support::check_replay(name, size.width, size.height, |cx| {
        cx.draw_picture_resampled(picture, &scale, options).unwrap();
    });
    assert_eq!(thumbnail.bounds(), Rect::new(0, 0, size.width, size.height));
    let mut buffer = Buffer::empty(thumbnail.bounds());
    let mut frame = Frame::new(&mut buffer);
    PaintCx::new(&mut frame).draw_picture(&thumbnail, 0, 0);
    frame_snapshot_support::check(&format!("thumbnail_{name}"), &frame);
    thumbnail
}

/// Whether the cell at `point` of `buffer` shows a glyph.
fn inked(buffer: &Buffer, point: Point) -> bool {
    buffer
        .get(point)
        .is_some_and(|cell| !cell.symbol.as_str().trim().is_empty())
}

/// Whether any cell of `rows` of `buffer` shows a glyph.
fn rows_inked(buffer: &Buffer, rows: std::ops::Range<u16>) -> bool {
    let area = buffer.area();
    rows.into_iter()
        .any(|y| (area.x..area.right()).any(|x| inked(buffer, Point::new(x, y))))
}

/// A thumbnail row has ink exactly when the picture rows it covers do.
fn assert_ink_rows_follow(picture: &Picture, thumbnail: &Picture) {
    let factor = picture.size().height / thumbnail.size().height;
    for y in 0..thumbnail.size().height {
        let source = y * factor..(y + 1) * factor;
        assert_eq!(
            rows_inked(thumbnail.buffer(), y..y + 1),
            rows_inked(picture.buffer(), source.clone()),
            "thumbnail row {y} against picture rows {source:?}"
        );
    }
}

#[test]
fn table_thumbnails_keep_their_rows_and_regions() {
    use bmux_tui_components::table::{TableColumn, TableComponent, TableRow, TableState};
    let columns = [
        TableColumn::new("Asset").fixed(22),
        TableColumn::new("Rows").fixed(8),
        TableColumn::new("State").fixed(10),
    ];
    let names = [
        "silver/sales/orders",
        "silver/sales/returns",
        "",
        "gold/finance/revenue",
        "gold/finance/margin",
        "",
        "bronze/raw/events",
        "bronze/raw/sessions",
        "",
        "silver/ops/alerts",
        "silver/ops/pages",
    ];
    let rows: Vec<TableRow> = names
        .iter()
        .map(|name| {
            if name.is_empty() {
                TableRow::new(["", "", ""])
            } else {
                TableRow::new([*name, "1,024", "fresh"])
            }
        })
        .collect();
    let state = RefCell::new(TableState::new(Some(3)));
    let size = Size::new(40, 12);
    let picture = record(size, |cx| {
        place(
            cx,
            &TableComponent::new("assets", &columns, &rows, &state),
            Rect::new(0, 0, size.width, size.height),
        );
    });
    let half = thumbnail(
        "table_half",
        &picture,
        Size::new(20, 6),
        ResampleOptions::DEFAULT,
    );
    assert_ink_rows_follow(&picture, &half);
    let quarter = thumbnail(
        "table_quarter",
        &picture,
        Size::new(10, 3),
        ResampleOptions::DEFAULT,
    );
    assert_ink_rows_follow(&picture, &quarter);
    // Every region of the table that a thumbnail cell samples keeps its id there.
    for region in half.hits().regions() {
        assert!(
            picture
                .hits()
                .regions()
                .iter()
                .any(|source| source.id == region.id),
            "{:?}",
            region.id
        );
    }
    assert!(!half.hits().regions().is_empty());
}

#[test]
fn text_thumbnails_keep_their_paragraphs() {
    use bmux_tui_components::scroll_view::ScrollViewState;
    use bmux_tui_components::text_view::{TextViewComponent, TextViewPolicy};
    let text = [
        "Assets materialize on a schedule or when",
        "their upstream data changes.",
        "",
        "",
        "A failed run leaves the previous version",
        "in place and raises an alert.",
        "",
        "",
        "Backfills replay partitions in order.",
        "",
        "",
        "",
    ];
    let lines: Vec<Line> = text
        .iter()
        .map(|line| Line::from_spans([Span::styled(*line, Style::new().fg(Color::White))]))
        .collect();
    let size = Size::new(40, 12);
    let state = Cell::new(ScrollViewState::new());
    let picture = record(size, |cx| {
        place(
            cx,
            &TextViewComponent::new("text", &lines, &state).policy(TextViewPolicy::bare()),
            Rect::new(0, 0, size.width, size.height),
        );
    });
    let half = thumbnail(
        "text_half",
        &picture,
        Size::new(20, 6),
        ResampleOptions::DEFAULT,
    );
    assert_ink_rows_follow(&picture, &half);
    // The ink keeps the text's colour.
    let buffer = half.buffer();
    let point = Point::new(0, 0);
    assert!(inked(buffer, point));
    assert_eq!(buffer.get(point).unwrap().style.fg, Some(Color::White));
    // A density summary shades longer lines more.
    let density = thumbnail(
        "text_density",
        &picture,
        Size::new(20, 6),
        ResampleOptions::new().glyphs(GlyphSummary::Density),
    );
    let shaded = |y: u16| {
        (0..20)
            .filter(|x| inked(density.buffer(), Point::new(*x, y)))
            .count()
    };
    assert!(shaded(0) > shaded(4), "{} {}", shaded(0), shaded(4));
}

#[test]
fn chart_thumbnails_keep_their_shape() {
    use bmux_tui_components::bar_chart::{BarChartComponent, BarChartItem};
    use bmux_tui_components::chart::{Chart, ChartBounds, ChartDataset, ChartPoint};
    let points: Vec<ChartPoint> = (0..40_u32)
        .map(|x| {
            let x = f64::from(x);
            ChartPoint::new(x, (x / 4.0).sin().mul_add(4.0, 5.0))
        })
        .collect();
    let datasets = [ChartDataset::line("load", &points).style(Style::new().fg(Color::Cyan))];
    let items = [
        BarChartItem::new("alpha", 40),
        BarChartItem::new("beta", 10),
        BarChartItem::new("gamma", 25),
        BarChartItem::new("delta", 5),
    ];
    let size = Size::new(40, 16);
    let picture = record(size, |cx| {
        place(
            cx,
            &Chart::new(&datasets, ChartBounds::new(0.0, 39.0, 0.0, 10.0)),
            Rect::new(0, 0, 40, 8),
        );
        place(
            cx,
            &BarChartComponent::new("usage", &items),
            Rect::new(0, 8, 40, 8),
        );
    });
    let half = thumbnail(
        "chart_half",
        &picture,
        Size::new(20, 8),
        ResampleOptions::DEFAULT,
    );
    // The line chart still has ink in most columns of its band.
    let line_columns = (0..20)
        .filter(|x| (0..4).any(|y| inked(half.buffer(), Point::new(*x, y))))
        .count();
    assert!(line_columns >= 15, "{line_columns}");
    // Each bar row pair ends where the longer of its bars' fills ends (the empty track, a light
    // shade, summarizes as no ink), so the bars keep their order of length.
    let end_of = |buffer: &Buffer, y: u16, width: u16, filled: bool| {
        (0..width).rev().find(|x| {
            let point = Point::new(*x, y);
            if filled {
                buffer.get(point).is_some_and(|cell| cell.symbol == "█")
            } else {
                inked(buffer, point)
            }
        })
    };
    let mut ends = Vec::new();
    for y in 4..6 {
        let thumb = end_of(half.buffer(), y, 20, false).unwrap();
        let source = (y * 2..y * 2 + 2)
            .filter_map(|row| end_of(picture.buffer(), row, 40, true))
            .max()
            .unwrap();
        assert!(
            thumb.abs_diff(source / 2) <= 1,
            "row {y}: thumbnail ends at {thumb}, picture at {source}"
        );
        ends.push(thumb);
    }
    assert!(ends[0] > ends[1], "{ends:?}");
}

#[test]
fn code_thumbnails_keep_their_frame_and_magnify_legibly() {
    use bmux_tui_components::source_viewer::{SourceViewerInput, source_viewer_rows};
    let contents = "pub fn total(rows: &[u64]) -> u64 {\n    rows.iter().sum()\n}\n\n\
                    fn main() {\n    let rows = [1, 2, 3];\n    println!(\"{}\", total(&rows));\n}";
    let input = SourceViewerInput {
        label: "src/main.rs",
        styled_lines: None,
        contents,
        start_line: 1,
        max_lines: 20,
        truncated_message: "more lines",
        line_numbers: true,
    };
    let size = Size::new(40, 10);
    let rows = source_viewer_rows(input, size.width);
    let picture = record(size, |cx| {
        for (y, line) in (0..size.height).zip(&rows) {
            cx.write_line(LocalRect::new(0, i64::from(y), size.width, 1), line);
        }
    });
    let half = thumbnail(
        "code_half",
        &picture,
        Size::new(20, 5),
        ResampleOptions::DEFAULT,
    );
    // The card's frame still shows on its four sides.
    let buffer = half.buffer();
    let frame_left = (0..20).find(|x| inked(buffer, Point::new(*x, 2))).unwrap();
    assert!(inked(buffer, Point::new(frame_left, 0)));
    assert!(inked(buffer, Point::new(frame_left, 4)));
    assert!((frame_left + 1..20).any(|x| inked(buffer, Point::new(x, 0))));
    // At 2x the code reads, spaced out.
    let mut magnified = Buffer::empty(Rect::new(0, 0, 80, 20));
    let mut frame = Frame::new(&mut magnified);
    PaintCx::new(&mut frame)
        .draw_picture_resampled(
            &picture,
            &Projection::scale(2.0).unwrap(),
            ResampleOptions::DEFAULT,
        )
        .unwrap();
    let row: String = (0..80)
        .map(|x| {
            frame
                .buffer()
                .get(Point::new(x, 2))
                .unwrap()
                .symbol
                .as_str()
                .to_owned()
        })
        .collect();
    assert!(row.contains("p u b   f n   t o t a l"), "{row}");
}
