//! Cell dumps of real layouts from the native backend, painted by the view.
//!
//! Each golden shows what a terminal displays for a page at a width: flex,
//! grid, a table grid, nested and rounded borders, headings, lists, CJK,
//! emoji sequences, and combining marks.

use std::sync::Arc;

use bmux_html::HtmlEngine;
use bmux_html::models::{LayoutSnapshot, PagePolicy, Viewport};
use bmux_html_view::{HtmlView, HtmlViewOptions, HtmlViewState};
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;

const LAYOUT: &str = include_str!("pages/layout.html");
/// Sub-cell padding on identical flex siblings, a `border` attribute table,
/// and unstyled text.
const CHECK: &str = include_str!("pages/check.html");

fn layout_page(source: &str, cols: u16) -> Arc<LayoutSnapshot> {
    HtmlEngine::native()
        .load(source, None, PagePolicy::default())
        .unwrap()
        .layout(Viewport::new(cols, 24))
}

fn layout(cols: u16) -> Arc<LayoutSnapshot> {
    layout_page(LAYOUT, cols)
}

fn paint(snapshot: &LayoutSnapshot, cols: u16) -> Buffer {
    let rows = u16::try_from(snapshot.rows).unwrap();
    let mut buffer = Buffer::empty(Rect::new(0, 0, cols, rows));
    {
        let mut frame = Frame::new(&mut buffer);
        let state = HtmlViewState::default();
        let options = HtmlViewOptions::new("golden");
        PaintCx::new(&mut frame).paint_component(
            &HtmlView::new(snapshot, &state, &options),
            Rect::new(0, 0, cols, rows),
        );
    }
    buffer
}

fn dump(snapshot: &LayoutSnapshot, cols: u16) -> String {
    let buffer = paint(snapshot, cols);
    let rows = buffer.area().height;
    (0..rows)
        .map(|y| buffer.row_symbols(y).unwrap().trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn layout_at_80_columns() {
    let snapshot = layout(80);
    assert!(snapshot.error.is_none());
    insta::assert_snapshot!(dump(&snapshot, 80));
}

#[test]
fn layout_at_40_columns() {
    let snapshot = layout(40);
    insta::assert_snapshot!(dump(&snapshot, 40));
}

#[test]
fn painted_rows_never_exceed_the_viewport() {
    for cols in [80u16, 40, 24] {
        let snapshot = layout(cols);
        for row in dump(&snapshot, cols).lines() {
            assert!(
                bmux_cell_geometry::display_width(row) <= usize::from(cols),
                "{cols}: {row}"
            );
        }
    }
}

#[test]
fn padded_siblings_tables_and_host_colors_at_60_columns() {
    let snapshot = layout_page(CHECK, 60);
    insta::assert_snapshot!(dump(&snapshot, 60));
    // Text the page leaves unstyled keeps the terminal's own colors.
    let buffer = paint(&snapshot, 60);
    for cell in buffer.cells() {
        if cell.symbol.chars().any(char::is_alphanumeric) {
            assert_eq!(cell.style.fg, None, "{:?}", cell.symbol);
            assert_eq!(cell.style.bg, None, "{:?}", cell.symbol);
        }
    }
}
