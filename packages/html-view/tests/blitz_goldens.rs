//! Cell dumps of real layouts from the Blitz backend, painted by the view.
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

fn layout(cols: u16) -> Arc<LayoutSnapshot> {
    HtmlEngine::blitz()
        .load(LAYOUT, None, PagePolicy::default())
        .unwrap()
        .layout(Viewport::new(cols, 24))
}

fn dump(snapshot: &LayoutSnapshot, cols: u16) -> String {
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
