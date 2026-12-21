//! Fixtures derived from web-platform-tests `css/css-break/` (vendored verbatim in
//! `tests/wpt/css-break/`, BSD-3-Clause, see `tests/wpt/LICENSE.md`). Each restates its test's
//! markup for the markup reader and asserts the geometry its reference requires.

mod common;

use common::{assert_xywh, layout};

fn rects(doc: &common::Doc, n: usize) -> Vec<(f32, f32, f32, f32)> {
    doc.rects(n)
        .iter()
        .map(|r| (r.x, r.y, r.width, r.height))
        .collect()
}

/// `break-between-avoid-000.html`: three 50px blocks fit in the first 160px column, but
/// `break-before: avoid` on the fourth moves the break between the second and third.
#[test]
fn break_between_avoid_000() {
    let doc = layout(
        r#"<div style="columns:2;column-fill:auto;column-gap:0;width:100px;height:160px"><div style="height:50px;break-inside:avoid"></div><div style="height:50px;break-inside:avoid"></div><div style="height:50px;break-inside:avoid"></div><div style="height:50px;break-inside:avoid;break-before:avoid"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 50.0, 50.0));
    assert_xywh(doc.xywh(2), (0.0, 50.0, 50.0, 50.0));
    assert_xywh(doc.xywh(3), (50.0, 0.0, 50.0, 50.0));
    assert_xywh(doc.xywh(4), (50.0, 50.0, 50.0, 50.0));
}

/// `break-between-avoid-001.html`: the same with `break-after: avoid` on the third block.
#[test]
fn break_between_avoid_001() {
    let doc = layout(
        r#"<div style="columns:2;column-fill:auto;column-gap:0;width:100px;height:160px"><div style="height:50px;break-inside:avoid"></div><div style="height:50px;break-inside:avoid"></div><div style="height:50px;break-inside:avoid;break-after:avoid"></div><div style="height:50px;break-inside:avoid"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(3), (50.0, 0.0, 50.0, 50.0));
    assert_xywh(doc.xywh(4), (50.0, 50.0, 50.0, 50.0));
}

/// `forced-break-at-fragmentainer-start-000.html`: a forced break after an empty block at
/// the start of the column is honoured, so the 99px block moves to the next column.
#[test]
fn forced_break_at_fragmentainer_start_000() {
    let doc = layout(
        r#"<div style="columns:1;column-fill:auto;width:100px;height:100px"><div style="break-after:column"></div><div style="height:99px"></div></div>"#,
        400.0,
    );
    let (x, y, _, h) = doc.xywh(2);
    assert!(x >= 100.0, "the block left the first column: x = {x}");
    assert_eq!((y, h), (0.0, 99.0));
}

/// `box-decoration-break-clone-001.html`: a cloned 5px padding and 10px border at each cut
/// edge leave the 140px child 70px in each of two 100px columns.
#[test]
fn box_decoration_break_clone_001() {
    let doc = layout(
        r#"<div style="column-count:2;column-gap:0;column-fill:auto;width:100px;height:100px"><div style="padding:5px 0;border-top:10px solid;border-bottom:10px solid;box-decoration-break:clone"><div style="height:140px"></div></div></div>"#,
        400.0,
    );
    let container = rects(&doc, 1);
    assert_eq!(container.len(), 2, "{container:?}");
    assert_xywh(container[0], (0.0, 0.0, 50.0, 100.0));
    assert_xywh(container[1], (50.0, 0.0, 50.0, 100.0));
    let child = rects(&doc, 2);
    assert_eq!(child.len(), 2, "{child:?}");
    assert_xywh(child[0], (0.0, 15.0, 50.0, 70.0));
    assert_xywh(child[1], (50.0, 15.0, 50.0, 70.0));
}
