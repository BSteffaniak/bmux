//! Vertical writing modes (CSS Writing Modes 4) for vertical documents.

mod common;

use common::{assert_xywh, layout};

#[test]
fn vertical_rl_stacks_blocks_right_to_left() {
    let doc = layout(
        r#"<div style="writing-mode:vertical-rl;height:100px"><div style="width:20px"></div><div style="width:30px"></div></div>"#,
        400.0,
    );
    // The root's block start is the viewport's right edge.
    assert_xywh(doc.xywh(0), (350.0, 0.0, 50.0, 100.0));
    assert_xywh(doc.xywh(1), (380.0, 0.0, 20.0, 100.0));
    assert_xywh(doc.xywh(2), (350.0, 0.0, 30.0, 100.0));
}

#[test]
fn vertical_lr_maps_physical_margins() {
    let doc = layout(
        r#"<div style="writing-mode:vertical-lr;height:100px"><div style="width:20px;margin-left:5px;margin-top:10px;height:50px"></div><div style="width:30px"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (5.0, 10.0, 20.0, 50.0));
    assert_xywh(doc.xywh(2), (25.0, 0.0, 30.0, 100.0));
}

#[test]
fn vertical_text_wraps_at_the_block_height() {
    // Ahem 10px: "aa bb" needs 50px of inline (vertical) space; at 30px it takes two lines,
    // i.e. two 10px columns.
    let doc = layout(
        r#"<div style="writing-mode:vertical-lr;height:30px;font-size:10px;line-height:10px">aa bb</div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(0), (0.0, 0.0, 20.0, 30.0));
    let vertical = doc.tree.fragments().any(
        |(_, f)| matches!(&f.fragment.kind, bmux_layout::fragment::FragmentKind::Text(t) if t.vertical),
    );
    assert!(vertical);
}

fn has_text(doc: &common::Doc, vertical: bool) -> bool {
    doc.tree.fragments().any(
        |(_, f)| matches!(&f.fragment.kind, bmux_layout::fragment::FragmentKind::Text(t) if t.vertical == vertical),
    )
}

#[test]
fn a_vertical_box_in_a_horizontal_document_is_an_orthogonal_flow() {
    // The box's width stretches (its block size); its height (inline size) fits its line
    // against the initial containing block (600px): "aa bb" at 10px is 50px.
    let doc = layout(
        r#"<div><div style="writing-mode:vertical-rl;font-size:10px;line-height:10px">aa bb</div><div style="height:10px"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 400.0, 50.0));
    assert_xywh(doc.xywh(2), (0.0, 50.0, 400.0, 10.0));
    assert!(has_text(&doc, true));
    assert!(!has_text(&doc, false));
}

#[test]
fn an_orthogonal_flow_wraps_at_its_height_from_the_right() {
    // 30px of inline space: two lines, the first in the rightmost 10px column.
    let doc = layout(
        r#"<div><div style="writing-mode:vertical-rl;height:30px;font-size:10px;line-height:10px"><span>aa</span> <span>bb</span></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 400.0, 30.0));
    assert_xywh(doc.xywh(2), (390.0, 0.0, 10.0, 20.0));
    assert_xywh(doc.xywh(3), (380.0, 0.0, 10.0, 20.0));
}

#[test]
fn an_orthogonal_float_shrinks_to_its_block_size() {
    // Shrink-to-fit uses the contents' block size at the fallback inline size: one column.
    let doc = layout(
        r#"<div><div style="float:left;writing-mode:vertical-lr;font-size:10px;line-height:10px;padding:1px">aa bb</div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 12.0, 52.0));
}

#[test]
fn a_horizontal_box_in_a_vertical_document_is_an_orthogonal_flow() {
    // In a vertical-rl root 100px tall, the box stretches to the root's height (its block
    // size) and its width fits its line against the viewport width: 50px, at the right edge.
    let doc = layout(
        r#"<div style="writing-mode:vertical-rl;height:100px"><div style="writing-mode:horizontal-tb;font-size:10px;line-height:10px">aa bb</div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(0), (350.0, 0.0, 50.0, 100.0));
    assert_xywh(doc.xywh(1), (350.0, 0.0, 50.0, 100.0));
    assert!(has_text(&doc, false));
    assert!(!has_text(&doc, true));
}

#[test]
fn an_orthogonal_flex_container_keeps_its_formatting() {
    // A vertical-lr flex container: its items flow along its inline axis (down).
    let doc = layout(
        r#"<div><div style="display:flex;writing-mode:vertical-lr;height:100px"><div style="height:20px;width:5px"></div><div style="height:30px;width:5px"></div></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 400.0, 100.0));
    assert_xywh(doc.xywh(2), (0.0, 0.0, 5.0, 20.0));
    assert_xywh(doc.xywh(3), (0.0, 20.0, 5.0, 30.0));
}

/// A box whose block flow runs the other way than its parent's (`vertical-lr` in
/// `vertical-rl`) stacks its children in its own direction (an independent formatting
/// context, CSS Writing Modes 3 §3.2).
#[test]
fn vertical_lr_inside_vertical_rl_flips_its_block_flow() {
    let doc = layout(
        r#"<div style="writing-mode:vertical-rl;height:100px;width:100px"><div style="writing-mode:vertical-lr"><div style="width:20px"></div><div style="width:30px"></div></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (350.0, 0.0, 50.0, 100.0));
    assert_xywh(doc.xywh(2), (350.0, 0.0, 20.0, 100.0));
    assert_xywh(doc.xywh(3), (370.0, 0.0, 30.0, 100.0));
}

/// An inline box with another writing mode than its parent becomes an inline-block (§3.2).
#[test]
fn an_orthogonal_inline_becomes_an_inline_block() {
    let doc = layout(
        r#"<div><span style="writing-mode:vertical-rl;font-size:10px;line-height:10px">aa bb</span></div>"#,
        400.0,
    );
    let (_, _, w, h) = doc.xywh(1);
    assert_eq!((w, h), (10.0, 50.0));
}

/// A table cell can be an orthogonal flow root (rotated headers).
#[test]
fn an_orthogonal_table_cell() {
    let doc = layout(
        r#"<table><tr><td style="writing-mode:vertical-rl;font-size:10px;line-height:10px">aa bb</td></tr></table>"#,
        400.0,
    );
    let (_, _, w, h) = doc.xywh(2);
    assert_eq!((w, h), (10.0, 50.0));
}

/// The static position of an absolutely positioned box in an orthogonal flow is in the
/// flow's frame, mapped to the parent's.
#[test]
fn a_static_position_in_an_orthogonal_flow_is_rotated() {
    let doc = layout(
        r#"<div><div style="writing-mode:vertical-rl;height:100px;width:50px"><div style="width:20px"></div><div style="position:absolute;width:5px;height:5px"></div></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(3), (25.0, 0.0, 5.0, 5.0));
}

/// The fallback size of an orthogonal flow (§7.3.1) is bounded by its containing block's
/// `max-height`...
#[test]
fn the_orthogonal_fallback_takes_the_containing_blocks_max_size() {
    let doc = layout(
        r#"<div style="max-height:30px"><div style="writing-mode:vertical-rl;font-size:10px;line-height:10px">aa bb</div></div>"#,
        400.0,
    );
    assert_eq!(doc.xywh(1).3, 30.0);
}

/// ... and by the nearest fixed-size scrollport.
#[test]
fn the_orthogonal_fallback_takes_a_fixed_scrollport() {
    let doc = layout(
        r#"<div style="height:30px;overflow:auto"><div><div style="writing-mode:vertical-rl;font-size:10px;line-height:10px">aa bb</div></div></div>"#,
        400.0,
    );
    assert_eq!(doc.xywh(2).3, 30.0);
}

/// Multi-column layout in a vertical document runs its columns along the inline axis.
#[test]
fn vertical_multicol_runs_columns_down_the_inline_axis() {
    let doc = layout(
        r#"<div style="writing-mode:vertical-rl;height:100px;width:100px;columns:2;column-gap:0"><div style="width:30px"></div><div style="width:30px"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(2), (370.0, 50.0, 30.0, 50.0));
}

/// An inline box parallel to its parent but flowing the other way is an inline-block too.
#[test]
fn a_parallel_inline_of_another_mode_becomes_an_inline_block() {
    let doc = layout(
        r#"<div style="writing-mode:vertical-rl;height:100px;font-size:10px;line-height:10px"><span style="writing-mode:vertical-lr">aa bb</span></div>"#,
        400.0,
    );
    let (_, _, w, h) = doc.xywh(1);
    assert_eq!((w, h), (10.0, 50.0));
}

/// The containing block's minimum size floors its maximum in the fallback (§7.3.1).
#[test]
fn the_orthogonal_fallback_floors_the_max_size_by_the_min_size() {
    let doc = layout(
        r#"<div style="max-height:30px;min-height:40px"><div style="writing-mode:vertical-rl;font-size:10px;line-height:10px">aa bb</div></div>"#,
        400.0,
    );
    assert_eq!(doc.xywh(1).3, 40.0);
}

/// An orthogonal cell sits in its row beside other cells: the row is at least as tall as its
/// inline size, and the cells beside it as tall as the row.
#[test]
fn an_orthogonal_cell_sets_its_rows_height() {
    let doc = layout(
        r#"<table style="border-spacing:0"><tr><td style="writing-mode:vertical-rl;font-size:10px;line-height:10px;padding:0;vertical-align:top">aa bb</td><td style="padding:0;font-size:10px;line-height:10px;vertical-align:top">c</td></tr></table>"#,
        400.0,
    );
    let (_, _, w, h) = doc.xywh(2);
    assert_eq!((w, h), (10.0, 50.0));
    assert_eq!(doc.xywh(3).3, 50.0);
}

/// In `vertical-lr` the block start is the left: a static position after a child stays at
/// that child's right.
#[test]
fn a_static_position_in_a_vertical_lr_flow_stays_after_the_child() {
    let doc = layout(
        r#"<div><div style="writing-mode:vertical-lr;height:100px;width:50px"><div style="width:20px"></div><div style="position:absolute;width:5px;height:5px"></div></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(3), (20.0, 0.0, 5.0, 5.0));
}

/// An absolutely positioned box in an orthogonal flow whose containing block lies outside
/// the flow is placed and sized in that containing block's frame: its insets and sizes are
/// physical there.
#[test]
fn a_positioned_box_in_an_orthogonal_flow_takes_its_containing_blocks_frame() {
    let flow = r#"<div style="writing-mode:vertical-rl;height:100px;width:50px">"#;
    let doc = layout(
        &format!(
            r#"<div style="position:relative;width:300px;height:200px">{flow}<div style="position:absolute;top:3px;left:4px;width:20px;height:8px"></div></div></div>"#
        ),
        400.0,
    );
    assert_xywh(doc.xywh(2), (4.0, 3.0, 20.0, 8.0));
    // Its contents keep its own (vertical) writing mode: it is an orthogonal flow there.
    let doc = layout(
        &format!(
            r#"<div style="position:relative;width:300px;height:200px">{flow}<div style="position:absolute;top:0;left:0;font-size:10px;line-height:10px">aa bb</div></div></div>"#
        ),
        400.0,
    );
    assert_xywh(doc.xywh(2), (0.0, 0.0, 10.0, 50.0));
    // A horizontal box in the vertical flow lays out horizontally in the horizontal frame.
    let doc = layout(
        &format!(
            r#"<div style="position:relative;width:300px;height:200px">{flow}<div style="writing-mode:horizontal-tb;position:absolute;top:0;left:0;font-size:10px;line-height:10px">aa bb</div></div></div>"#
        ),
        400.0,
    );
    assert_xywh(doc.xywh(2), (0.0, 0.0, 50.0, 10.0));
}

/// A positioned orthogonal box is the containing block of the positioned boxes in it.
#[test]
fn a_positioned_orthogonal_box_holds_its_positioned_boxes() {
    let doc = layout(
        r#"<div style="width:300px"><div style="writing-mode:vertical-rl;position:relative;height:100px;width:50px;margin-left:10px"><div style="position:absolute;top:3px;left:4px;width:20px;height:8px"></div></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(2), (14.0, 3.0, 20.0, 8.0));
}

/// A replaced element's natural size is physical: in a vertical frame its natural width is
/// the block size, and it paints unrotated at its natural size.
#[test]
fn a_replaced_element_keeps_its_natural_size_in_a_vertical_frame() {
    for markup_text in [
        // A vertical root.
        r#"<div style="writing-mode:vertical-rl"><img width="40" height="10"></div>"#,
        // A vertical orthogonal flow.
        r#"<div><div style="writing-mode:vertical-rl;height:100px"><img width="40" height="10"></div></div>"#,
        // A vertical image in a horizontal flow (orthogonal to it).
        r#"<div><img width="40" height="10" style="writing-mode:vertical-rl;display:block"></div>"#,
    ] {
        let doc = layout(markup_text, 400.0);
        let last = doc.nodes.len() - 1;
        let (_, _, w, h) = doc.xywh(last);
        assert_eq!((w, h), (40.0, 10.0), "{markup_text}");
    }
}

/// A replaced element sized by one dimension in a vertical frame keeps its natural ratio
/// (width over height, physical).
#[test]
fn a_replaced_element_keeps_its_ratio_in_a_vertical_frame() {
    let doc = layout(
        r#"<div><div style="writing-mode:vertical-rl;height:100px"><img width="40" height="10" style="height:20px"></div></div>"#,
        400.0,
    );
    let (_, _, w, h) = doc.xywh(2);
    assert_eq!((w, h), (80.0, 20.0));
    // Absolutely positioned in an orthogonal flow, placed in the horizontal frame.
    let doc = layout(
        r#"<div style="position:relative"><div style="writing-mode:vertical-rl;height:100px"><img width="40" height="10" style="position:absolute;top:0;left:0;width:20px"></div></div>"#,
        400.0,
    );
    let (_, _, w, h) = doc.xywh(2);
    assert_eq!((w, h), (20.0, 5.0));
}

/// Lines with upright text (`text-orientation` mixed or upright in `vertical-*` modes)
/// align on the central baseline: text of every size is centred across the line.
#[test]
fn vertical_lines_align_on_the_central_baseline() {
    let doc = layout(
        r#"<div style="writing-mode:vertical-rl;font-size:10px;line-height:40px;height:100px"><span>a</span><span style="font-size:20px">b</span></div>"#,
        400.0,
    );
    let centre = |n: usize| {
        let (x, _, w, _) = doc.xywh(n);
        x + w / 2.0
    };
    assert!(
        (centre(1) - centre(2)).abs() < 1e-3,
        "{} {}",
        centre(1),
        centre(2)
    );
    // Sideways lines keep the alphabetic baseline: the boxes' centres differ.
    let doc = layout(
        r#"<div style="writing-mode:vertical-rl;text-orientation:sideways;font-size:10px;line-height:40px;height:100px"><span>a</span><span style="font-size:20px">b</span></div>"#,
        400.0,
    );
    let centre = |n: usize| {
        let (x, _, w, _) = doc.xywh(n);
        x + w / 2.0
    };
    assert!((centre(1) - centre(2)).abs() > 1.0);
}

/// `text-orientation: upright` makes the used direction `ltr`: a right-to-left line of it
/// starts at the top.
#[test]
fn upright_text_runs_left_to_right() {
    let page = |orientation: &str| {
        format!(
            r#"<div><div style="writing-mode:vertical-rl;direction:rtl;text-orientation:{orientation};font-size:10px;line-height:10px;height:100px"><span>ab</span></div></div>"#
        )
    };
    assert_eq!(layout(&page("upright"), 400.0).xywh(2).1, 0.0);
    assert_eq!(layout(&page("mixed"), 400.0).xywh(2).1, 80.0);
}
