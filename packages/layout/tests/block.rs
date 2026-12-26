//! Block formatting context tests (CSS 2.1 §8.3.1, §9.5, §10.3.3, §10.6.3).

mod common;

use common::{assert_xywh, layout};

#[test]
fn block_fills_width_and_stacks() {
    let doc = layout(
        r#"<div><div style="height:10px"></div><div style="height:20px"></div></div>"#,
        100.0,
    );
    assert_xywh(doc.xywh(0), (0.0, 0.0, 100.0, 30.0));
    assert_xywh(doc.xywh(1), (0.0, 0.0, 100.0, 10.0));
    assert_xywh(doc.xywh(2), (0.0, 10.0, 100.0, 20.0));
}

#[test]
fn sibling_margins_collapse() {
    let doc = layout(
        r#"<div><div style="height:10px;margin-bottom:20px"></div><div style="height:10px;margin-top:30px"></div></div>"#,
        100.0,
    );
    assert_xywh(doc.xywh(2), (0.0, 40.0, 100.0, 10.0));
    assert_xywh(doc.xywh(0), (0.0, 0.0, 100.0, 50.0));
}

#[test]
fn parent_and_first_child_margins_collapse() {
    let doc = layout(
        r#"<div style="display:flow-root"><div style="margin-top:10px"><div style="margin-top:20px;height:10px"></div></div></div>"#,
        100.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 20.0, 100.0, 10.0));
    assert_xywh(doc.xywh(2), (0.0, 20.0, 100.0, 10.0));
    assert_xywh(doc.xywh(0), (0.0, 0.0, 100.0, 30.0));
}

#[test]
fn border_prevents_collapse() {
    let doc = layout(
        r#"<div style="display:flow-root"><div style="margin-top:10px;border-top:1px solid"><div style="margin-top:20px;height:10px"></div></div></div>"#,
        100.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 10.0, 100.0, 31.0));
    assert_xywh(doc.xywh(2), (0.0, 31.0, 100.0, 10.0));
}

#[test]
fn collapse_through_empty_block() {
    let doc = layout(
        r#"<div style="display:flow-root"><div style="height:10px;margin-bottom:10px"></div><div style="margin-top:15px;margin-bottom:5px"></div><div style="height:10px;margin-top:12px"></div></div>"#,
        50.0,
    );
    assert_xywh(doc.xywh(3), (0.0, 25.0, 50.0, 10.0));
    assert_xywh(doc.xywh(2), (0.0, 25.0, 50.0, 0.0));
}

#[test]
fn negative_margins_collapse() {
    let doc = layout(
        r#"<div style="display:flow-root"><div style="height:10px;margin-bottom:20px"></div><div style="height:10px;margin-top:-5px"></div></div>"#,
        50.0,
    );
    assert_xywh(doc.xywh(2), (0.0, 25.0, 50.0, 10.0));
}

#[test]
fn auto_margins_center_and_min_max_width() {
    let doc = layout(
        r#"<div><div style="width:40px;margin:0 auto;height:5px"></div><div style="max-width:30px;height:5px"></div><div style="width:10px;min-width:20px;height:5px;margin-left:auto"></div></div>"#,
        100.0,
    );
    assert_xywh(doc.xywh(1), (30.0, 0.0, 40.0, 5.0));
    assert_xywh(doc.xywh(2), (0.0, 5.0, 30.0, 5.0));
    assert_xywh(doc.xywh(3), (80.0, 10.0, 20.0, 5.0));
}

#[test]
fn box_sizing_and_percentages() {
    let doc = layout(
        r#"<div style="width:200px;height:100px"><div style="width:50%;height:50%;padding:10px"></div><div style="box-sizing:border-box;width:50%;padding:10px;border:5px solid;height:40px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 120.0, 70.0));
    assert_xywh(doc.xywh(2), (0.0, 70.0, 100.0, 40.0));
}

#[test]
fn floats_and_clear() {
    let doc = layout(
        r#"<div style="width:100px"><div style="float:left;width:30px;height:20px"></div><div style="float:right;width:30px;height:10px"></div><div style="clear:both;height:5px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 30.0, 20.0));
    assert_xywh(doc.xywh(2), (70.0, 0.0, 30.0, 10.0));
    assert_xywh(doc.xywh(3), (0.0, 20.0, 100.0, 5.0));
    assert_xywh(doc.xywh(0), (0.0, 0.0, 100.0, 25.0));
}

#[test]
fn bfc_root_contains_floats_and_avoids_them() {
    let doc = layout(
        r#"<div style="width:100px"><div style="float:left;width:30px;height:20px"></div><div style="overflow:hidden;height:10px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(2), (30.0, 0.0, 70.0, 10.0));
    let doc = layout(
        r#"<div style="display:flow-root;width:100px"><div style="float:left;width:30px;height:20px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(0), (0.0, 0.0, 100.0, 20.0));
}

#[test]
fn clearance_separates_margins() {
    let doc = layout(
        r#"<div style="display:flow-root;width:100px"><div style="float:left;width:30px;height:50px"></div><div style="clear:left;margin-top:10px;height:5px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(2), (0.0, 50.0, 100.0, 5.0));
}

#[test]
fn inline_text_wraps_into_lines() {
    let doc = layout(
        r#"<div style="width:50px;font-size:10px;line-height:10px">aaa bbb ccc</div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(0), (0.0, 0.0, 50.0, 30.0));
}

#[test]
fn lines_shorten_next_to_floats() {
    let doc = layout(
        r#"<div style="width:100px;font-size:10px;line-height:10px"><div style="float:left;width:50px;height:15px"></div>aaa bbb ccc</div>"#,
        300.0,
    );
    // Two lines beside the float (one word each), then one full-width line.
    assert_xywh(doc.xywh(0), (0.0, 0.0, 100.0, 30.0));
}

/// A float whose line goes back to a break before it (the word after it does not fit) is
/// placed once: beside that line when it fits there, else below it.
#[test]
fn a_float_before_a_word_that_wraps_is_placed_once() {
    for (width, top) in [(10, 0.0), (20, 0.0), (40, 10.0), (90, 10.0)] {
        let doc = layout(
            &format!(
                r#"<div style="width:100px;font-size:10px;line-height:10px">aaa bbb <div style="float:right;width:{width}px;height:5px"></div>cccccccc</div>"#
            ),
            300.0,
        );
        let tops: Vec<f32> = doc.rects(1).iter().map(|rect| rect.y).collect();
        assert_eq!(tops, [top], "{width}px wide");
    }
}

#[test]
fn text_align_center_and_right() {
    let doc = layout(
        r#"<div style="width:100px;font-size:10px;text-align:center"><span>ab</span></div>"#,
        300.0,
    );
    let (x, _, w, _) = doc.xywh(1);
    assert!(
        (x - 40.0).abs() < 0.01 && (w - 20.0).abs() < 0.01,
        "{:?}",
        doc.xywh(1)
    );
    let doc = layout(
        r#"<div style="width:100px;font-size:10px;text-align:right"><span>ab</span></div>"#,
        300.0,
    );
    assert!((doc.xywh(1).0 - 80.0).abs() < 0.01);
}

#[test]
fn inline_block_baseline_and_height() {
    let doc = layout(
        r#"<div style="font-size:10px;line-height:10px">x<span style="display:inline-block;width:20px;height:30px"></span></div>"#,
        300.0,
    );
    // The inline-block sits on the baseline: its bottom edge is at baseline 8px from the
    // strut top; the line grows above.
    assert_xywh(doc.xywh(1), (10.0, 0.0, 20.0, 30.0));
    assert_xywh(doc.xywh(0), (0.0, 0.0, 300.0, 32.0));
}

#[test]
fn split_inline_fragments_across_lines() {
    let doc = layout(
        r#"<div style="width:50px;font-size:10px;line-height:10px"><span style="padding:0 5px">aa bb cc</span></div>"#,
        300.0,
    );
    let rects = doc.rects(1);
    assert_eq!(rects.len(), 3, "{rects:?}");
    // First fragment has the start padding, last has the end padding.
    assert!((rects[0].x - 0.0).abs() < 0.01);
    // "aa" plus the start padding; the trailing space hangs and is not part of the box.
    assert!((rects[0].width - 25.0).abs() < 0.01, "{rects:?}");
    assert!((rects[2].width - 25.0).abs() < 0.01, "{rects:?}");
}

#[test]
fn block_in_inline_splits() {
    let doc = layout(
        r#"<div style="font-size:10px;line-height:10px"><span>aa<div style="height:7px"></div>bb</span></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(2), (0.0, 10.0, 300.0, 7.0));
    assert_eq!(doc.rects(1).len(), 2);
    assert_xywh(doc.xywh(0), (0.0, 0.0, 300.0, 27.0));
}

#[test]
fn display_none_and_contents() {
    let doc = layout(
        r#"<div><div style="display:none;height:50px"></div><div style="display:contents"><div style="height:10px"></div></div></div>"#,
        100.0,
    );
    assert_xywh(doc.xywh(0), (0.0, 0.0, 100.0, 10.0));
    assert_xywh(doc.xywh(3), (0.0, 0.0, 100.0, 10.0));
}

#[test]
fn absolute_positioning() {
    let doc = layout(
        r#"<div style="position:relative;width:100px;height:100px;padding:10px"><div style="position:absolute;right:5px;bottom:5px;width:20px;height:20px"></div><div style="position:absolute;left:0;right:0;top:0;height:10px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (95.0, 95.0, 20.0, 20.0));
    assert_xywh(doc.xywh(2), (0.0, 0.0, 120.0, 10.0));
}

#[test]
fn absolute_static_position_and_auto_width() {
    let doc = layout(
        r#"<div style="position:relative;font-size:10px;line-height:10px"><div style="height:30px"></div><div style="position:absolute">abc</div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(2), (0.0, 30.0, 30.0, 10.0));
}

#[test]
fn relative_offsets() {
    let doc = layout(
        r#"<div><div style="position:relative;left:10px;top:-5px;height:10px"></div></div>"#,
        100.0,
    );
    assert_xywh(doc.xywh(1), (10.0, -5.0, 100.0, 10.0));
}

#[test]
fn list_item_outside_marker() {
    let doc = layout(
        r#"<ul style="font-size:10px;line-height:10px;padding-left:40px"><li>a</li></ul>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (40.0, 0.0, 260.0, 10.0));
    let markers = doc
        .tree
        .fragments()
        .filter(|(_, f)| f.fragment.flags.marker)
        .count();
    assert_eq!(markers, 1);
    // The marker (`white-space: pre`) keeps its suffix space: it ends at the content edge
    // and is as wide as the bullet and the space.
    let marker = doc
        .tree
        .fragments()
        .find(|(_, f)| f.fragment.flags.marker)
        .map(|(index, _)| doc.tree.rect(index))
        .unwrap();
    let width_of = |text: &str| {
        let doc = layout(
            &format!(
                r#"<div style="font-size:10px;line-height:10px"><span style="display:inline-block;white-space:pre">{text}</span></div>"#
            ),
            300.0,
        );
        doc.xywh(1).2
    };
    assert!((marker.right() - 40.0).abs() < 0.01, "{:?}", marker);
    assert!((marker.width - width_of("\u{2022} ")).abs() < 0.01);
    assert!(marker.width > width_of("\u{2022}"));
}

#[test]
fn replaced_percentage_width_clamped_by_max_width_keeps_ratio() {
    // CSS 2.1 §10.4: width 100% of 400px is clamped to 100px first; the auto height then
    // follows the 2:1 ratio from the used width.
    let doc = layout(
        r#"<div><img width="200" height="100" style="display:block;width:100%;max-width:100px"/></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 100.0, 50.0));
}

#[test]
fn replaced_width_raised_by_min_width_keeps_ratio() {
    let doc = layout(
        r#"<div><img width="200" height="100" style="display:block;width:20px;min-width:60px"/></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 60.0, 30.0));
}
