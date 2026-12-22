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
        let Some(f) = doc.tree.get(s.index) else {
            continue;
        };
        if let Some(parent) = f.parent {
            let p = snapped[parent].rect;
            let parent_rect = doc.tree.rect(parent);
            if parent_rect.union(&doc.tree.rect(s.index)) == parent_rect {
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

#[test]
fn body_overflow_propagates_to_the_viewport() {
    // `overflow` on the body moves to the viewport when the root's is visible: the body
    // itself no longer clips or scrolls.
    let doc = layout(
        r#"<html style="height:100%"><body style="height:100%;overflow:auto"><div style="height:2000px"></div></body></html>"#,
        300.0,
    );
    let viewport = doc.layout.box_tree().viewport_overflow();
    assert_eq!(viewport.source, Some(doc.nodes[1]));
    assert_eq!(viewport.y, bmux_css::properties::keywords::Overflow::Auto);
    assert!(doc.tree.scroll_containers().is_empty());
    assert!(doc.tree.scroll_range(doc.nodes[1]).is_none());
    // The tall child extends the document.
    assert!(doc.tree.document_size().height >= 2000.0);
}

#[test]
fn root_overflow_wins_over_the_body() {
    let doc = layout(
        r#"<html style="overflow:hidden"><body style="overflow:scroll;height:50px"><div style="height:200px"></div></body></html>"#,
        300.0,
    );
    let viewport = doc.layout.box_tree().viewport_overflow();
    assert_eq!(viewport.source, Some(doc.nodes[0]));
    assert_eq!(viewport.clips(), (true, true));
    // The body keeps its own overflow: it is a scroll container.
    assert_eq!(doc.tree.scroll_containers().len(), 1);
    let range = doc.tree.scroll_range(doc.nodes[1]).unwrap();
    assert!((range.height - 150.0).abs() < 0.01, "{range:?}");
}

#[test]
fn propagation_survives_style_updates() {
    let (source, nodes) = markup::parse(
        r#"<html><body style="overflow:auto;height:100px"><div style="height:500px"></div></body></html>"#,
    );
    let mut layout = LayoutTree::new(&source);
    // A paint-only change of the body keeps its used overflow visible.
    let style = bmux_layout::simple::style_from_css(
        source.style(nodes[0]),
        "display:block;overflow:auto;height:100px;background-color:red",
    );
    assert_ne!(
        layout.update_style(nodes[1], &style),
        bmux_layout::StyleChange::Rebuild
    );
    let viewport = Size::new(
        AvailableSpace::Definite(100.0),
        AvailableSpace::Definite(100.0),
    );
    let tree = layout.layout(viewport, &MonospaceMeasurer::ahem());
    assert!(tree.scroll_containers().is_empty());
    // Changing the body's overflow may change what propagates: rebuild.
    let style =
        bmux_layout::simple::style_from_css(source.style(nodes[0]), "display:block;height:100px");
    assert_eq!(
        layout.update_style(nodes[1], &style),
        bmux_layout::StyleChange::Rebuild
    );
}

#[test]
fn rescrolling_moves_and_clips_without_layout() {
    let (source, nodes) = markup::parse(
        r#"<div><div style="height:100px;overflow:auto"><div style="height:30px"></div><div style="height:300px"></div></div></div>"#,
    );
    let mut layout = LayoutTree::new(&source);
    let viewport = Size::new(
        AvailableSpace::Definite(100.0),
        AvailableSpace::Definite(100.0),
    );
    let tree = layout.layout(viewport, &MonospaceMeasurer::ahem());
    let scroller = nodes[1];
    assert_eq!(
        tree.scroll_containers(),
        tree.fragments_of(scroller).to_vec()
    );
    let range = tree.scroll_range(scroller).unwrap();
    assert!((range.height - 230.0).abs() < 0.01, "{range:?}");
    assert!(range.width.abs() < 0.01, "{range:?}");
    let mut scroll = ScrollState::default();
    scroll.containers.insert(scroller, Point::new(0.0, 50.0));
    layout.reset_stats();
    let mut moved = tree.clone();
    moved.set_scroll(&scroll);
    assert_eq!(layout.stats().layouts, 0);
    let rect = moved.bounding_client_rect(nodes[3]).unwrap();
    assert!((rect.y - (30.0 - 50.0)).abs() < 0.01, "{rect:?}");
    let clip = moved.clip_rect(moved.fragments_of(nodes[3])[0]);
    assert_eq!(
        clip,
        Some(bmux_layout::geom::Rect::new(0.0, 0.0, 100.0, 100.0))
    );
    assert_eq!(moved.scroll_state(), &scroll);
    let metrics = moved.scroll_metrics(scroller).unwrap();
    assert!((metrics.top - 50.0).abs() < 0.01);
    // The same as laying out with the offsets.
    let laid = layout.layout_with_scroll(viewport, &MonospaceMeasurer::ahem(), &scroll);
    assert_eq!(
        laid.bounding_client_rect(nodes[3]),
        moved.bounding_client_rect(nodes[3])
    );
}

/// The topmost fragment at a document point by scanning the whole paint order backwards.
fn scanned_hit(tree: &bmux_layout::tree::FragmentTree, point: Point) -> Option<usize> {
    tree.paint_order().iter().rev().copied().find(|&index| {
        let f = tree.get(index).unwrap();
        index != 0
            && f.visible
            && !matches!(
                f.fragment.kind,
                bmux_layout::fragment::FragmentKind::Line { .. }
            )
            && tree
                .clip_rect(index)
                .is_none_or(|clip| clip.contains(point))
            && tree.rect(index).contains(point)
    })
}

#[test]
fn indexed_hit_tests_match_a_full_scan_at_any_scroll() {
    let mut rows = String::new();
    for index in 0..40 {
        rows.push_str(&format!(
            "<p style=\"margin:0;height:12px\">row {index} <span style=\"position:relative;z-index:1\">over</span></p>"
        ));
    }
    let markup_text = format!(
        r#"<div style="height:90px;overflow:auto"><h3 style="position:sticky;top:0;height:10px;margin:0;background:red">sticky</h3>{rows}<div style="height:40px;overflow:auto">{rows}</div></div><div style="position:fixed;top:5px;left:50px;width:40px;height:30px;z-index:2">fixed</div><div style="position:absolute;top:20px;left:10px;width:60px;height:20px;z-index:-1">under</div>{rows}"#
    );
    let (source, nodes) = markup::parse(&markup_text);
    let mut layout = LayoutTree::new(&source);
    let viewport = Size::new(
        AvailableSpace::Definite(200.0),
        AvailableSpace::Definite(100.0),
    );
    let mut tree = layout.layout(viewport, &MonospaceMeasurer::ahem());
    let scrollers: Vec<_> = tree
        .scroll_containers()
        .iter()
        .filter_map(|&index| tree.get(index)?.node())
        .collect();
    assert_eq!(scrollers.len(), 2, "{nodes:?}");
    for (outer, inner, viewport_y) in [
        (0.0, 0.0, 0.0),
        (37.0, 0.0, 0.0),
        (120.0, 15.0, 0.0),
        (400.0, 200.0, 30.0),
    ] {
        let mut scroll = ScrollState::default();
        scroll
            .containers
            .insert(scrollers[0], Point::new(0.0, outer));
        scroll
            .containers
            .insert(scrollers[1], Point::new(0.0, inner));
        scroll.viewport = Point::new(0.0, viewport_y);
        tree.set_scroll(&scroll);
        for y in (0..300).step_by(3) {
            for x in (0..200).step_by(7) {
                #[allow(clippy::cast_precision_loss)]
                let point = Point::new(x as f32 + 0.5, y as f32 + 0.5);
                let document = Point::new(point.x, point.y + viewport_y);
                assert_eq!(
                    tree.hit_test(point).map(|hit| hit.fragment),
                    scanned_hit(&tree, document),
                    "at {point:?} with {scroll:?}"
                );
            }
        }
    }
}

#[test]
fn content_visibility_contains_paint_stacking_and_positioned_boxes() {
    // `content-visibility: auto` (its contents laid out) and `contain: paint` clip their
    // contents to the padding box, start a stacking context and hold absolutely
    // positioned descendants (CSS Contain 2 §3.2, §3.4, §4).
    for style in ["content-visibility:auto", "contain:paint"] {
        let doc = layout(
            &format!(
                r#"<div><div style="height:30px"></div><div style="{style};width:50px;height:20px;padding:5px"><div style="width:200px;height:200px"></div><div style="position:absolute;top:0;left:0;width:10px;height:10px"></div></div></div>"#
            ),
            300.0,
        );
        let inner = doc.tree.fragments_of(doc.nodes[3])[0];
        assert_eq!(
            doc.tree.clip_rect(inner),
            Some(bmux_layout::geom::Rect::new(0.0, 30.0, 60.0, 30.0)),
            "{style}"
        );
        let abs = doc.rect(4);
        assert!((abs.y - 30.0).abs() < 0.01, "{style}: {abs:?}");
    }
    let plain = layout(
        r#"<div><div style="height:30px"></div><div style="width:50px;height:20px"><div style="width:200px;height:200px"></div></div></div>"#,
        300.0,
    );
    assert_eq!(
        plain
            .tree
            .clip_rect(plain.tree.fragments_of(plain.nodes[3])[0]),
        None
    );
}
