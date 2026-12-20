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
    let vertical = doc.tree.fragments().iter().any(
        |f| matches!(&f.fragment.kind, bmux_layout::fragment::FragmentKind::Text(t) if t.vertical),
    );
    assert!(vertical);
}
