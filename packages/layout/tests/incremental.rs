//! Incremental relayout: the cache and dirty marking.

use bmux_layout::geom::{AvailableSpace, Size};
use bmux_layout::markup;
use bmux_layout::simple::style_from_css;
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::{LayoutTree, StyleChange};

fn viewport() -> Size<AvailableSpace> {
    Size::new(
        AvailableSpace::Definite(200.0),
        AvailableSpace::Definite(200.0),
    )
}

#[test]
fn unchanged_relayout_hits_the_cache() {
    let (source, _) = markup::parse(
        r#"<div><div style="display:flex"><div style="flex:1">a</div><div>b</div></div><div style="display:grid">c</div></div>"#,
    );
    let mut layout = LayoutTree::new(&source);
    let measurer = MonospaceMeasurer::ahem();
    let first = layout.layout(viewport(), &measurer);
    layout.reset_stats();
    let second = layout.layout(viewport(), &measurer);
    assert_eq!(layout.stats().layouts, 0, "{:?}", layout.stats());
    assert_eq!(first.fragments().count(), second.fragments().count());
}

#[test]
fn style_change_relayouts_only_the_dirty_path() {
    let (mut source, nodes) = markup::parse(
        r#"<div><div style="display:flow-root"><div style="height:10px"></div></div><div style="display:flow-root"><div style="display:flex"><div style="height:5px"></div></div></div></div>"#,
    );
    let mut layout = LayoutTree::new(&source);
    let measurer = MonospaceMeasurer::ahem();
    layout.layout(viewport(), &measurer);
    // Make the innermost box of the first subtree taller.
    let parent_style = source.style(nodes[1]).cloned();
    let new_style = style_from_css(parent_style.as_ref(), "display:block;height:30px");
    source.set_style(nodes[2], new_style.clone());
    assert_eq!(
        layout.update_style(nodes[2], &new_style),
        StyleChange::Layout
    );
    layout.reset_stats();
    let tree = layout.layout(viewport(), &measurer);
    // The root and the first flow root relayout; the second subtree is reused.
    assert!(layout.stats().layouts <= 2, "{:?}", layout.stats());
    assert!(layout.stats().cache_hits >= 1);
    let rect = tree.bounding_client_rect(nodes[3]).unwrap();
    assert!((rect.y - 30.0).abs() < 0.01, "{rect:?}");
}

#[test]
fn paint_only_changes_keep_layout() {
    let (source, nodes) = markup::parse(r#"<div><div style="height:10px;color:red"></div></div>"#);
    let mut layout = LayoutTree::new(&source);
    layout.layout(viewport(), &MonospaceMeasurer::ahem());
    let parent = source.style(nodes[0]).cloned();
    let recolored = style_from_css(
        parent.as_ref(),
        "display:block;height:10px;color:blue;background-color:green",
    );
    assert_eq!(
        layout.update_style(nodes[1], &recolored),
        StyleChange::Paint
    );
    layout.reset_stats();
    layout.layout(viewport(), &MonospaceMeasurer::ahem());
    assert_eq!(layout.stats().layouts, 0);
}

#[test]
fn structural_change_requests_rebuild() {
    let (mut source, nodes) = markup::parse(r#"<div><div style="height:10px"></div></div>"#);
    let mut layout = LayoutTree::new(&source);
    let parent = source.style(nodes[0]).cloned();
    let hidden = style_from_css(parent.as_ref(), "display:none");
    source.set_style(nodes[1], hidden.clone());
    assert_eq!(layout.update_style(nodes[1], &hidden), StyleChange::Rebuild);
    assert!(layout.needs_rebuild());
    layout.rebuild(&source);
    let tree = layout.layout(viewport(), &MonospaceMeasurer::ahem());
    assert!(tree.bounding_client_rect(nodes[1]).is_none());
}

#[test]
fn text_change_relayouts() {
    let (mut source, nodes) =
        markup::parse(r#"<div style="width:50px;font-size:10px;line-height:10px">aa</div>"#);
    let mut layout = LayoutTree::new(&source);
    let tree = layout.layout(viewport(), &MonospaceMeasurer::ahem());
    assert!((tree.bounding_client_rect(nodes[0]).unwrap().height - 10.0).abs() < 0.01);
    let text = source.child_keys(nodes[0])[0];
    source.set_text(text, "aaa bbb ccc");
    layout.update_text(text, "aaa bbb ccc");
    let tree = layout.layout(viewport(), &MonospaceMeasurer::ahem());
    assert!((tree.bounding_client_rect(nodes[0]).unwrap().height - 30.0).abs() < 0.01);
}

/// Every element's border box and every text fragment, for comparing two layouts.
fn geometry(
    tree: &bmux_layout::tree::FragmentTree,
    source: &bmux_layout::simple::SimpleTree,
    nodes: &[bmux_layout::input::NodeKey],
) -> Vec<String> {
    let mut out: Vec<String> = nodes
        .iter()
        .map(|&node| format!("{node:?} {:?}", tree.bounding_client_rect(node)))
        .collect();
    for (index, flat) in tree.fragments() {
        if let bmux_layout::fragment::FragmentKind::Text(text) = &flat.fragment.kind {
            out.push(format!("{:?} {:?}", text.as_str(), tree.rect(index)));
        }
    }
    let _ = source;
    out
}

#[test]
fn structural_changes_rebuild_only_their_subtree() {
    use bmux_layout::input::{LayoutSource, NodeKey};

    let (mut source, nodes) = markup::parse(
        r#"<div><div style="display:flow-root"><p>one</p><ol style="list-style-type:decimal"><li>a</li><li>b</li></ol></div><div style="display:flow-root"><div style="display:flex"><span>x</span><div>y</div></div></div><div style="display:flow-root">untouched</div></div>"#,
    );
    let measurer = MonospaceMeasurer::ahem();
    let mut layout = LayoutTree::new(&source);
    layout.layout(viewport(), &measurer);
    let boxes = layout.box_tree().len();

    // Insert a paragraph and a list item, remove the flex container's span, and hide its div.
    let first = nodes[1];
    let parent = source.style(first).cloned();
    let p = source.element(None, style_from_css(parent.as_ref(), "display:block"));
    source.text(p, "inserted paragraph");
    source.insert(first, 1, p);
    let list = source.child_keys(first)[2];
    let list_style = source.style(list).cloned();
    let li = source.element(
        None,
        style_from_css(list_style.as_ref(), "display:list-item"),
    );
    source.text(li, "c");
    source.insert(list, 0, li);
    let flex = source.child_keys(nodes[6])[0];
    let span = source.child_keys(flex)[0];
    source.detach(span);
    let div = source.child_keys(flex)[0];
    let hidden = style_from_css(source.style(flex), "display:none");
    source.set_style(div, hidden);

    let changed: Vec<NodeKey> = vec![first, list, flex, div];
    assert!(layout.rebuild_subtrees(&source, &changed));
    assert!(layout.box_tree().garbage() > 0);
    assert!(
        layout.box_tree().len() > boxes,
        "rebuilt in place, not from scratch"
    );
    layout.reset_stats();
    let incremental = layout.layout(viewport(), &measurer);
    // The third flow root kept its cached layout.
    assert!(layout.stats().cache_hits >= 1, "{:?}", layout.stats());

    let mut all = nodes.clone();
    all.extend([p, li]);
    let fresh = LayoutTree::new(&source).layout(viewport(), &measurer);
    assert_eq!(
        geometry(&incremental, &source, &all),
        geometry(&fresh, &source, &all)
    );
    // The list item numbering follows the insertion.
    let markers: Vec<String> = incremental
        .fragments()
        .filter_map(|(_, flat)| match &flat.fragment.kind {
            bmux_layout::fragment::FragmentKind::Text(text) if text.as_str().ends_with(". ") => {
                Some(text.as_str().to_string())
            }
            bmux_layout::fragment::FragmentKind::Text(text) if text.as_str() == "c" => {
                Some("c".to_string())
            }
            _ => None,
        })
        .collect();
    assert_eq!(markers, ["1. ", "c", "2. ", "3. "]);
    assert!(source.parent(p) == Some(first));
}

#[test]
fn changes_at_the_root_need_a_full_rebuild() {
    use bmux_layout::input::NodeKey;

    let (mut source, nodes) = markup::parse(r#"<div><p>a</p></div>"#);
    let mut layout = LayoutTree::new(&source);
    layout.layout(viewport(), &MonospaceMeasurer::ahem());
    let p = source.element(
        None,
        style_from_css(source.style(nodes[0]), "display:block"),
    );
    source.insert(nodes[0], 0, p);
    let changed: Vec<NodeKey> = vec![nodes[0]];
    assert!(!layout.rebuild_subtrees(&source, &changed));
    layout.rebuild(&source);
    assert_eq!(layout.box_tree().garbage(), 0);
}

#[test]
fn reused_lines_move_with_earlier_content() {
    let markup_text = r#"<div style="width:100px;font-size:10px;line-height:10px"><p style="margin:5px 0">aa</p><div style="margin-top:7px"><p style="margin-top:3px">bb cc dd ee ff gg</p><p style="padding-top:2px">hh <span style="display:inline-block;width:20px;height:15px"></span> ii</p></div><div style="float:left;width:30px;height:30px"></div><p>jj kk ll mm nn oo pp</p></div>"#;
    let (mut source, nodes) = markup::parse(markup_text);
    let measurer = MonospaceMeasurer::ahem();
    let mut layout = LayoutTree::new(&source);
    layout.layout(viewport(), &measurer);
    let text = source.child_keys(nodes[1])[0];
    for replacement in ["aa bb cc dd ee ff gg hh ii jj kk", "a", ""] {
        source.set_text(text, replacement);
        layout.update_text(text, replacement);
        layout.reset_stats();
        let incremental = layout.layout(viewport(), &measurer);
        assert!(layout.stats().cache_hits > 0, "{:?}", layout.stats());
        let fresh = LayoutTree::new(&source).layout(viewport(), &measurer);
        assert_eq!(
            geometry(&incremental, &source, &nodes),
            geometry(&fresh, &source, &nodes),
            "{replacement:?}"
        );
    }
}

/// Incremental changes in documents whose styles are mapped to logical frames (a vertical
/// root, orthogonal flows) match a build from scratch without rebuilding the tree.
#[test]
fn mapped_frames_relayout_incrementally() {
    use bmux_layout::input::NodeKey;

    let (mut source, nodes) = markup::parse(
        r#"<div style="writing-mode:vertical-rl;height:150px"><div style="width:20px">aa</div><div style="writing-mode:horizontal-tb;font-size:10px;line-height:10px"><div style="display:flow-root"><p>one</p></div><div style="height:5px"></div></div><div style="display:flow-root"><div style="width:10px"></div></div></div>"#,
    );
    let measurer = MonospaceMeasurer::ahem();
    let mut layout = LayoutTree::new(&source);
    layout.layout(viewport(), &measurer);
    let boxes = layout.box_tree().len();
    let compare =
        |layout: &mut LayoutTree, source: &bmux_layout::simple::SimpleTree, all: &[NodeKey]| {
            let incremental = layout.layout(viewport(), &measurer);
            let fresh = LayoutTree::new(source).layout(viewport(), &measurer);
            assert_eq!(
                geometry(&incremental, source, all),
                geometry(&fresh, source, all)
            );
        };

    // A style change in the vertical root's frame (a physical width) relayouts in place.
    let root_style = source.style(nodes[0]).cloned();
    let wider = style_from_css(root_style.as_ref(), "display:block;width:35px");
    source.set_style(nodes[1], wider.clone());
    assert_eq!(layout.update_style(nodes[1], &wider), StyleChange::Layout);
    assert!(!layout.needs_rebuild());
    compare(&mut layout, &source, &nodes);

    // A style change on the orthogonal box (its height bounds its inline size).
    let ortho = nodes[2];
    let taller = style_from_css(
        root_style.as_ref(),
        "display:block;writing-mode:horizontal-tb;font-size:10px;line-height:10px;width:80px",
    );
    source.set_style(ortho, taller.clone());
    assert_eq!(layout.update_style(ortho, &taller), StyleChange::Layout);
    compare(&mut layout, &source, &nodes);

    // A structural change inside the orthogonal flow rebuilds only that subtree.
    let flow_root = nodes[3];
    let parent = source.style(flow_root).cloned();
    let p = source.element(None, style_from_css(parent.as_ref(), "display:block"));
    source.text(p, "inserted");
    source.insert(flow_root, 0, p);
    assert!(layout.rebuild_subtrees(&source, &[flow_root]));
    assert!(
        layout.box_tree().len() > boxes,
        "rebuilt in place, not from scratch"
    );
    let mut all = nodes.clone();
    all.push(p);
    compare(&mut layout, &source, &all);

    // A block inserted among the vertical root's flow-root children by splicing.
    let host = nodes[6];
    let host_style = source.style(host).cloned();
    let block = source.element(
        None,
        style_from_css(host_style.as_ref(), "display:block;width:7px"),
    );
    source.insert(host, 1, block);
    assert!(layout.splice_children(&source, host, &[block], &[]));
    all.push(block);
    compare(&mut layout, &source, &all);
}

/// An orthogonal flow added below a rebuilt subtree in a document that mapped no frames yet
/// is split and laid out in its own frame, as a build from scratch does.
#[test]
fn a_rebuilt_subtree_splits_a_new_orthogonal_flow() {
    let (mut source, nodes) = markup::parse(
        r#"<div><div style="display:flow-root"><p>one</p></div><div style="height:10px"></div></div>"#,
    );
    let measurer = MonospaceMeasurer::ahem();
    let mut layout = LayoutTree::new(&source);
    layout.layout(viewport(), &measurer);
    assert!(!layout.box_tree().maps_frames());

    let flow_root = nodes[1];
    let parent = source.style(flow_root).cloned();
    let vertical = source.element(
        None,
        style_from_css(
            parent.as_ref(),
            "display:block;writing-mode:vertical-rl;font-size:10px;line-height:10px",
        ),
    );
    source.text(vertical, "aa bb");
    source.insert(flow_root, 1, vertical);
    assert!(layout.rebuild_subtrees(&source, &[flow_root]));
    assert!(layout.box_tree().maps_frames(), "the new flow was split");
    let incremental = layout.layout(viewport(), &measurer);
    let fresh = LayoutTree::new(&source).layout(viewport(), &measurer);
    let mut all = nodes.clone();
    all.push(vertical);
    assert_eq!(
        geometry(&incremental, &source, &all),
        geometry(&fresh, &source, &all)
    );
    let vertical_text = incremental.fragments().any(|(_, f)| {
        matches!(&f.fragment.kind, bmux_layout::fragment::FragmentKind::Text(t) if t.vertical)
    });
    assert!(vertical_text);
}

/// A grid keeps its explicit grid and placement across widths; a child's placement change
/// (and the grid's own template change) must place again, as a fresh layout does.
#[test]
fn grid_placement_changes_place_again() {
    let (mut source, nodes) = markup::parse(
        r#"<div><div style="display:grid;grid-template-columns:auto 1fr;gap:4px"><div>key</div><div>value</div><div>more</div></div></div>"#,
    );
    let mut layout = LayoutTree::new(&source);
    let measurer = MonospaceMeasurer::ahem();
    let at = |width: f32| {
        Size::new(
            AvailableSpace::Definite(width),
            AvailableSpace::Definite(200.0),
        )
    };
    layout.layout(at(200.0), &measurer);
    // Another width reuses the placement.
    let wider = layout.layout(at(260.0), &measurer);
    let fresh = LayoutTree::new(&source).layout(at(260.0), &measurer);
    assert_eq!(
        geometry(&wider, &source, &nodes),
        geometry(&fresh, &source, &nodes)
    );
    // The first child moves to the second column of the second row.
    let grid_style = source.style(nodes[1]).cloned();
    let moved = style_from_css(
        grid_style.as_ref(),
        "display:block;grid-column:2;grid-row:2",
    );
    source.set_style(nodes[2], moved.clone());
    let _ = layout.update_style(nodes[2], &moved);
    let after = layout.layout(at(200.0), &measurer);
    let fresh = LayoutTree::new(&source).layout(at(200.0), &measurer);
    assert_eq!(
        geometry(&after, &source, &nodes),
        geometry(&fresh, &source, &nodes)
    );
    // The grid gets three columns.
    let root_style = source.style(nodes[0]).cloned();
    let three = style_from_css(
        root_style.as_ref(),
        "display:grid;grid-template-columns:auto auto 1fr;gap:4px",
    );
    source.set_style(nodes[1], three.clone());
    let _ = layout.update_style(nodes[1], &three);
    let after = layout.layout(at(230.0), &measurer);
    let fresh = LayoutTree::new(&source).layout(at(230.0), &measurer);
    assert_eq!(
        geometry(&after, &source, &nodes),
        geometry(&fresh, &source, &nodes)
    );
}
