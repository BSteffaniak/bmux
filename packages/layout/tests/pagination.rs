//! Paged layout (`LayoutTree::paginate`): content fragmented across pages.

use std::sync::Arc;

use bmux_layout::fragment::{Fragment, FragmentKind};
use bmux_layout::geom::Size;
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::{LayoutTree, markup};

/// The border boxes of `node`'s fragments on `page` (page coordinates).
fn boxes_of(page: &Fragment, node: bmux_layout::input::NodeKey) -> Vec<(f32, f32, f32, f32)> {
    fn walk(
        f: &Fragment,
        x: f32,
        y: f32,
        node: bmux_layout::input::NodeKey,
        out: &mut Vec<(f32, f32, f32, f32)>,
    ) {
        if f.node == Some(node) && matches!(f.kind, FragmentKind::Box) {
            out.push((x, y, f.size.width, f.size.height));
        }
        for c in &f.children {
            walk(&c.fragment, x + c.offset.x, y + c.offset.y, node, out);
        }
    }
    let mut out = Vec::new();
    walk(page, 0.0, 0.0, node, &mut out);
    out
}

fn paginate(
    markup_text: &str,
    page: Size,
) -> (Vec<Arc<Fragment>>, Vec<bmux_layout::input::NodeKey>) {
    let (source, nodes) = markup::parse(markup_text);
    let mut layout = LayoutTree::new(&source);
    (layout.paginate(page, &MonospaceMeasurer::ahem()), nodes)
}

#[test]
fn blocks_flow_onto_pages() {
    let (pages, nodes) = paginate(
        r#"<div><div style="height:40px"></div><div style="height:40px"></div><div style="height:40px"></div></div>"#,
        Size::new(100.0, 50.0),
    );
    assert_eq!(pages.len(), 3);
    for page in &pages {
        assert_eq!(page.size, Size::new(100.0, 50.0));
    }
    assert_eq!(boxes_of(&pages[0], nodes[1]), vec![(0.0, 0.0, 100.0, 40.0)]);
    assert_eq!(boxes_of(&pages[1], nodes[2]), vec![(0.0, 0.0, 100.0, 40.0)]);
    assert_eq!(boxes_of(&pages[2], nodes[3]), vec![(0.0, 0.0, 100.0, 40.0)]);
    assert!(boxes_of(&pages[1], nodes[1]).is_empty());
}

#[test]
fn a_paragraph_breaks_between_lines_across_pages() {
    // Five 10px lines on 25px pages: two lines fit per page, but the initial `widows: 2`
    // keeps the last two together, so the second page holds one.
    let (pages, nodes) = paginate(
        r#"<div style="font-size:10px;line-height:10px;width:20px">aa bb cc dd ee</div>"#,
        Size::new(20.0, 25.0),
    );
    assert_eq!(pages.len(), 3);
    assert_eq!(boxes_of(&pages[0], nodes[0]), vec![(0.0, 0.0, 20.0, 20.0)]);
    assert_eq!(boxes_of(&pages[1], nodes[0]), vec![(0.0, 0.0, 20.0, 10.0)]);
    assert_eq!(boxes_of(&pages[2], nodes[0]), vec![(0.0, 0.0, 20.0, 20.0)]);
}

#[test]
fn a_vertical_document_pages_along_its_block_axis() {
    // vertical-rl: blocks stack right to left, and pages break along x.
    let (pages, nodes) = paginate(
        r#"<div style="writing-mode:vertical-rl"><div style="width:40px"></div><div style="width:40px"></div></div>"#,
        Size::new(50.0, 100.0),
    );
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0].size, Size::new(50.0, 100.0));
    assert_eq!(
        boxes_of(&pages[0], nodes[1]),
        vec![(10.0, 0.0, 40.0, 100.0)]
    );
    assert_eq!(
        boxes_of(&pages[1], nodes[2]),
        vec![(10.0, 0.0, 40.0, 100.0)]
    );
}
