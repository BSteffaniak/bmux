//! Hand-written flex and grid scenarios (complementing the Taffy fixtures).

mod common;

use common::{assert_xywh, layout};

#[test]
fn flex_grow_shrink_and_gap() {
    let doc = layout(
        r#"<div style="display:flex;width:100px;column-gap:10px"><div style="flex:1;height:10px"></div><div style="flex:3;height:10px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 22.5, 10.0));
    assert_xywh(doc.xywh(2), (32.5, 0.0, 67.5, 10.0));
}

#[test]
fn flex_wrap_and_align_content() {
    let doc = layout(
        r#"<div style="display:flex;flex-wrap:wrap;width:50px;height:100px;align-content:space-between"><div style="width:30px;height:10px"></div><div style="width:30px;height:10px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(2), (0.0, 90.0, 30.0, 10.0));
}

#[test]
fn flex_baseline_alignment() {
    let doc = layout(
        r#"<div style="display:flex;align-items:baseline;font-size:10px;line-height:10px"><div style="padding-top:20px">a</div><div>b</div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(2), (10.0, 20.0, 10.0, 10.0));
}

#[test]
fn flex_column_reverse_and_auto_margins() {
    let doc = layout(
        r#"<div style="display:flex;flex-direction:column-reverse;height:100px;width:100px"><div style="height:10px;width:10px;margin-left:auto"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (90.0, 90.0, 10.0, 10.0));
}

#[test]
fn grid_template_areas_and_fr() {
    let doc = layout(
        r#"<div style="display:grid;width:100px;grid-template-columns:20px 1fr;grid-template-rows:10px 30px;grid-template-areas:'h h' 's m'"><div style="grid-area:m"></div><div style="grid-area:h"></div><div style="grid-area:s"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (20.0, 10.0, 80.0, 30.0));
    assert_xywh(doc.xywh(2), (0.0, 0.0, 100.0, 10.0));
    assert_xywh(doc.xywh(3), (0.0, 10.0, 20.0, 30.0));
}

#[test]
fn grid_auto_fill_and_dense_placement() {
    let doc = layout(
        r#"<div style="display:grid;width:100px;grid-template-columns:repeat(auto-fill, 30px);grid-auto-rows:10px;grid-auto-flow:row dense"><div style="grid-column:span 2"></div><div style="grid-column:span 2"></div><div></div></div>"#,
        300.0,
    );
    // Three 30px columns fit; the single item backfills the hole on the first row.
    assert_xywh(doc.xywh(3), (60.0, 0.0, 30.0, 10.0));
    assert_xywh(doc.xywh(2), (0.0, 10.0, 60.0, 10.0));
}

#[test]
fn grid_minmax_and_alignment() {
    let doc = layout(
        r#"<div style="display:grid;width:100px;grid-template-columns:minmax(10px, 40px) auto;justify-items:center;align-items:end;grid-template-rows:50px"><div style="width:10px;height:10px"></div><div style="width:10px;height:10px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (15.0, 40.0, 10.0, 10.0));
    assert_xywh(doc.xywh(2), (65.0, 40.0, 10.0, 10.0));
}
