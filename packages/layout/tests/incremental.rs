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
    assert_eq!(first.fragments().len(), second.fragments().len());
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
