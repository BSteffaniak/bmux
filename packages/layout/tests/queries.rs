//! Geometry queries, hit testing, stacking order, sticky positioning and cell snapping.

mod common;

use bmux_layout::geom::{AvailableSpace, Point, Size};
use bmux_layout::snap::{CellSize, snap_to_cells};
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::tree::ScrollState;
use bmux_layout::{LayoutTree, markup};
use common::{assert_xywh, layout};

#[test]
fn offset_client_and_scroll_metrics() {
    let doc = layout(
        r#"<div style="position:relative;margin:10px;padding:5px"><div style="border:2px solid;padding:3px;width:50px;height:20px;overflow:hidden"><div style="height:100px"></div></div></div>"#,
        300.0,
    );
    let child = doc.nodes[1];
    let offset = doc.tree.offset_metrics(child).unwrap();
    assert_eq!(offset.parent, Some(doc.nodes[0]));
    assert!((offset.left - 5.0).abs() < 0.01 && (offset.top - 5.0).abs() < 0.01);
    assert!((offset.width - 60.0).abs() < 0.01 && (offset.height - 30.0).abs() < 0.01);
    let client = doc.tree.client_metrics(child).unwrap();
    assert!((client.left - 2.0).abs() < 0.01 && (client.width - 56.0).abs() < 0.01);
    let scroll = doc.tree.scroll_metrics(child).unwrap();
    assert!((scroll.height - 106.0).abs() < 0.01, "{scroll:?}");
}

#[test]
fn client_rects_of_inline_split_across_lines() {
    let doc = layout(
        r#"<div style="width:30px;font-size:10px;line-height:10px"><span>aa bb cc</span></div>"#,
        300.0,
    );
    let rects = doc.rects(1);
    assert_eq!(rects.len(), 3);
    let bounds = doc.rect(1);
    assert_xywh(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (0.0, 0.0, 20.0, 30.0),
    );
}

#[test]
fn hit_testing_respects_z_order_and_text() {
    let doc = layout(
        r#"<div style="font-size:10px;line-height:10px"><div style="height:20px">abc</div><div style="position:absolute;top:0;left:0;width:10px;height:10px;z-index:1"></div></div>"#,
        300.0,
    );
    let hit = doc.tree.hit_test(Point::new(5.0, 5.0)).unwrap();
    assert_eq!(hit.node, Some(doc.nodes[2]));
    let hit = doc.tree.hit_test(Point::new(25.0, 5.0)).unwrap();
    assert!(hit.text_offset.is_some(), "{hit:?}");
    let order = doc.tree.paint_order();
    let abs = doc.tree.fragments_of(doc.nodes[2])[0];
    let block = doc.tree.fragments_of(doc.nodes[1])[0];
    let pos = |i| order.iter().position(|&x| x == i).unwrap();
    assert!(pos(abs) > pos(block));
}

#[test]
fn negative_z_index_paints_below_blocks() {
    let doc = layout(
        r#"<div style="position:relative;z-index:0"><div style="height:10px"></div><div style="position:absolute;z-index:-1;width:5px;height:5px"></div></div>"#,
        300.0,
    );
    let order = doc.tree.paint_order();
    let neg = doc.tree.fragments_of(doc.nodes[2])[0];
    let block = doc.tree.fragments_of(doc.nodes[1])[0];
    let pos = |i| order.iter().position(|&x| x == i).unwrap();
    assert!(pos(neg) < pos(block));
    assert_eq!(doc.tree.stacking_context().children.len(), 1);
}

#[test]
fn sticky_follows_scroll_within_containing_block() {
    let (source, nodes) = markup::parse(
        r#"<div><div style="height:50px"></div><div style="height:200px"><div style="position:sticky;top:0;height:10px"></div></div><div style="height:1000px"></div></div>"#,
    );
    let mut layout = LayoutTree::new(&source);
    let viewport = Size::new(
        AvailableSpace::Definite(100.0),
        AvailableSpace::Definite(100.0),
    );
    let mut scroll = ScrollState {
        viewport: Point::new(0.0, 120.0),
        ..ScrollState::default()
    };
    let tree = layout.layout_with_scroll(viewport, &MonospaceMeasurer::ahem(), &scroll);
    // Stuck to the top of the viewport (client y 0).
    let rect = tree.bounding_client_rect(nodes[3]).unwrap();
    assert!(rect.y.abs() < 0.01, "{rect:?}");
    scroll.viewport = Point::new(0.0, 400.0);
    let tree = layout.layout_with_scroll(viewport, &MonospaceMeasurer::ahem(), &scroll);
    // Limited by the containing block's bottom (250 - 10 in document coordinates).
    let rect = tree.bounding_client_rect(nodes[3]).unwrap();
    assert!((rect.y - (240.0 - 400.0)).abs() < 0.01, "{rect:?}");
}

#[test]
fn fixed_boxes_ignore_viewport_scroll() {
    let (source, nodes) = markup::parse(
        r#"<div style="height:2000px"><div style="position:fixed;top:5px;width:10px;height:10px"></div></div>"#,
    );
    let mut layout = LayoutTree::new(&source);
    let viewport = Size::new(
        AvailableSpace::Definite(100.0),
        AvailableSpace::Definite(100.0),
    );
    let scroll = ScrollState {
        viewport: Point::new(0.0, 300.0),
        ..ScrollState::default()
    };
    let tree = layout.layout_with_scroll(viewport, &MonospaceMeasurer::ahem(), &scroll);
    let rect = tree.bounding_client_rect(nodes[1]).unwrap();
    assert!((rect.y - 5.0).abs() < 0.01, "{rect:?}");
}

#[test]
fn snapping_preserves_containment_for_every_fragment() {
    let doc = layout(
        r#"<div style="padding:3px;font-size:16px;line-height:20px"><div style="width:61px;height:17px;margin:5px"></div>text that wraps around <span style="padding:0 3px">spans</span> nicely<div style="display:flex"><div style="flex:1;height:9px"></div><div style="flex:2;height:9px"></div></div></div>"#,
        123.0,
    );
    let snapped = snap_to_cells(&doc.tree, CellSize::default());
    for s in &snapped {
        let f = &doc.tree.fragments()[s.index];
        if let Some(parent) = f.parent {
            let p = snapped[parent].rect;
            let parent_rect = doc.tree.fragments()[parent].rect;
            if parent_rect.union(&f.rect) == parent_rect {
                assert!(p.contains(&s.rect), "{:?} not in {:?}", s.rect, p);
            }
        }
    }
    let texts = snapped.iter().filter(|s| s.text_row.is_some()).count();
    assert!(texts > 0);
}

#[test]
fn line_breaks_have_a_zero_width_box_at_the_end_of_their_line() {
    let doc = layout(
        r#"<div style="font-size:10px;line-height:10px">ab<br/>cd</div>"#,
        300.0,
    );
    let br = doc.rect(1);
    assert_xywh((br.x, br.y, br.width, br.height), (20.0, 0.0, 0.0, 10.0));
    // The second line still starts at the left edge.
    let div = doc.rect(0);
    assert!((div.height - 20.0).abs() < 0.01, "{div:?}");
}
