//! Table layout tests (CSS 2.1 §17).

mod common;

use common::{assert_xywh, layout};

#[test]
fn fixed_cells_and_spacing() {
    let doc = layout(
        r#"<table style="border-spacing:2px"><tr><td style="width:20px;height:10px"></td><td style="width:30px;height:15px"></td></tr><tr><td colspan="2" style="height:5px"></td></tr></table>"#,
        300.0,
    );
    // Columns 20 and 30 plus three 2px gaps.
    assert_xywh(doc.xywh(0), (0.0, 0.0, 56.0, 26.0));
    assert_xywh(doc.xywh(2), (2.0, 2.0, 20.0, 15.0));
    assert_xywh(doc.xywh(3), (24.0, 2.0, 30.0, 15.0));
    assert_xywh(doc.xywh(5), (2.0, 19.0, 52.0, 5.0));
}

#[test]
fn auto_table_width_distributes_extra() {
    let doc = layout(
        r#"<table style="width:100px;font-size:10px;line-height:10px"><tr><td>a</td><td>aaa</td></tr></table>"#,
        300.0,
    );
    // Max widths 10 and 30 scale up proportionally to 25 and 75.
    assert_xywh(doc.xywh(2), (0.0, 0.0, 25.0, 10.0));
    assert_xywh(doc.xywh(3), (25.0, 0.0, 75.0, 10.0));
}

#[test]
fn shrink_between_min_and_max() {
    let doc = layout(
        r#"<div style="width:50px;font-size:10px;line-height:10px"><table><tr><td>aa aa</td><td>bb bb</td></tr></table></div>"#,
        300.0,
    );
    // Min 20 each, max 50 each: 50px of room gives 25 each.
    assert_xywh(doc.xywh(3), (0.0, 0.0, 25.0, 20.0));
    assert_xywh(doc.xywh(4), (25.0, 0.0, 25.0, 20.0));
}

#[test]
fn rowspan_and_vertical_align() {
    let doc = layout(
        r#"<table><tr><td rowspan="2" style="width:10px;height:40px"></td><td style="width:10px;height:10px;vertical-align:middle"></td></tr><tr><td style="height:10px"></td></tr></table>"#,
        300.0,
    );
    assert_xywh(doc.xywh(2), (0.0, 0.0, 10.0, 40.0));
    // The rowspan cell's extra height goes to the last row.
    assert_xywh(doc.xywh(5), (10.0, 10.0, 10.0, 30.0));
}

#[test]
fn caption_and_anonymous_rows() {
    let doc = layout(
        r#"<table style="font-size:10px;line-height:10px"><caption>cap</caption><td style="width:40px;height:10px"></td></table>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 40.0, 10.0));
    assert_xywh(doc.xywh(2), (0.0, 10.0, 40.0, 10.0));
    assert_xywh(doc.xywh(0), (0.0, 0.0, 40.0, 20.0));
}

#[test]
fn collapsed_borders_are_shared() {
    let doc = layout(
        r#"<table style="border-collapse:collapse"><tr><td style="border:4px solid;width:20px;height:20px;box-sizing:border-box"></td><td style="border:2px solid;width:20px;height:20px;box-sizing:border-box"></td></tr></table>"#,
        300.0,
    );
    let first = doc.rect(2);
    let second = doc.rect(3);
    assert!(
        (second.x - first.right()).abs() < 0.01,
        "{first:?} {second:?}"
    );
}
