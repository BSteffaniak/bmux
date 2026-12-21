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
