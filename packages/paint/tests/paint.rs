//! Display lists from laid-out markup: items, the cell projection and the pixel raster.

use std::collections::BTreeMap;

use bmux_css::properties::ComputedValues;
use bmux_html_models::{LineStyle, NodeId, Rgba};
use bmux_layout::LayoutTree;
use bmux_layout::geom::{AvailableSpace, Size};
use bmux_layout::input::NodeKey;
use bmux_layout::simple::SimpleTree;
use bmux_layout::snap::CellSize;
use bmux_layout::text::MonospaceMeasurer;
use bmux_paint::{
    ControlContent, DisplayItem, IslandContent, PaintSource, Resolved, Semantics, build, cells,
};

/// A markup tree as painting sees it: every element paints with its own style.
struct Source {
    tree: SimpleTree,
    parents: BTreeMap<NodeKey, NodeKey>,
    links: BTreeMap<NodeKey, String>,
    focused: Option<NodeKey>,
}

impl Source {
    fn new(markup: &str) -> (Self, Vec<NodeKey>) {
        let (tree, elements) = bmux_layout::markup::parse(markup);
        let mut parents = BTreeMap::new();
        for &element in &elements {
            for &child in tree.child_keys(element) {
                parents.insert(child, element);
            }
        }
        let source = Self {
            tree,
            parents,
            links: BTreeMap::new(),
            focused: None,
        };
        (source, elements)
    }
}

impl PaintSource for Source {
    fn resolve(&self, node: NodeKey) -> Option<Resolved<'_>> {
        Some(Resolved {
            element: node,
            node: NodeId(node.0),
            pseudo: None,
            style: self.tree.style(node)?,
            heavy: [false; 4],
            bar: None,
        })
    }

    fn parent(&self, node: NodeKey) -> Option<NodeKey> {
        self.parents.get(&node).copied()
    }

    fn style(&self, element: NodeKey) -> Option<&ComputedValues> {
        self.tree.style(element)
    }

    fn node_id(&self, element: NodeKey) -> NodeId {
        NodeId(element.0)
    }

    fn semantics(&self, element: NodeKey) -> Semantics {
        Semantics {
            focused: self.focused == Some(element),
            ..Semantics::default()
        }
    }

    fn code_like(&self, _: NodeKey) -> bool {
        false
    }

    fn link_href(&self, element: NodeKey) -> Option<String> {
        self.links.get(&element).cloned()
    }

    fn id_attribute(&self, _: NodeKey) -> Option<String> {
        None
    }

    fn island(&self, _: NodeKey) -> Option<IslandContent> {
        None
    }

    fn controls(&self, _: NodeKey) -> Vec<ControlContent> {
        Vec::new()
    }
}

const CELL: CellSize = CellSize {
    width: 8.0,
    height: 16.0,
};

fn lay_out(source: &Source) -> bmux_layout::tree::FragmentTree {
    let mut layout = LayoutTree::new(&source.tree);
    layout.layout(
        Size::new(
            AvailableSpace::Definite(320.0),
            AvailableSpace::Definite(160.0),
        ),
        &MonospaceMeasurer::ahem(),
    )
}

const MARKUP: &str = r#"<body><div style="background-color: rgb(255, 0, 0); border: 8px solid rgb(0, 0, 255); width: 160px; height: 48px; opacity: 0.5"><span>Hello world</span></div><p style="outline: 2px dashed rgb(0, 128, 0)"><a>link</a></p></body>"#;

#[test]
fn boxes_text_and_outlines_in_paint_order() {
    let (mut source, elements) = Source::new(MARKUP);
    source
        .links
        .insert(elements[4], "https://example.test/".into());
    source.focused = Some(elements[1]);
    let tree = lay_out(&source);
    let list = build(&tree, &source);
    let boxes: Vec<_> = list
        .items(&tree)
        .filter_map(|(_, item)| match item {
            DisplayItem::Box(item) => Some(item),
            _ => None,
        })
        .collect();
    let div = boxes
        .iter()
        .find(|item| item.node == NodeId(elements[1].0))
        .expect("the div paints a box");
    assert_eq!(div.style.background, Some(Rgba::new(255, 0, 0, 255)));
    assert_eq!(div.style.borders.top.line, LineStyle::Solid);
    assert_eq!(div.border_widths, [8.0; 4]);
    assert!((div.opacity - 0.5).abs() < 1e-6);
    let texts: Vec<_> = list
        .items(&tree)
        .filter_map(|(_, item)| match item {
            DisplayItem::Text(item) => Some(item),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|text| text.as_str().contains("Hello")));
    let link_text = texts
        .iter()
        .find(|text| text.as_str() == "link")
        .expect("link text");
    assert_eq!(link_text.link, Some(0));
    assert_eq!(&*list.links[0].href, "https://example.test/");
    let outlines: Vec<_> = list
        .items(&tree)
        .filter_map(|(_, item)| match item {
            DisplayItem::Outline(item) => Some(item),
            _ => None,
        })
        .collect();
    assert!(
        outlines
            .iter()
            .any(|o| o.focus_ring && o.node == NodeId(elements[1].0))
    );
    assert!(
        outlines
            .iter()
            .any(|o| !o.focus_ring && o.line == LineStyle::Dashed && (o.width - 2.0).abs() < 1e-6)
    );
}

#[test]
fn cell_projection_snaps_boxes_runs_and_links() {
    let (mut source, elements) = Source::new(MARKUP);
    source
        .links
        .insert(elements[4], "https://example.test/".into());
    let tree = lay_out(&source);
    let list = build(&tree, &source);
    let projected = cells::project(&list, &tree, CELL);
    let snapshot = projected.snapshot;
    let div = snapshot
        .boxes
        .iter()
        .find(|item| item.node == NodeId(elements[1].0))
        .expect("div box");
    assert_eq!((div.rect.col, div.rect.row), (0, 0));
    assert_eq!(div.rect.width, 22, "160px content plus two 8px borders");
    let hello = snapshot
        .runs
        .iter()
        .find(|run| run.text.starts_with("Hello"))
        .expect("text run");
    assert_eq!(hello.origin.col, 1, "inside the left border");
    assert_eq!(snapshot.links.len(), 1);
    assert!(!snapshot.links[0].rects.is_empty());
    assert!(
        snapshot
            .focusables
            .iter()
            .any(|f| f.node == NodeId(elements[4].0))
    );
    assert!(!cells::node_rects(&list, &tree, CELL, NodeId(elements[1].0)).is_empty());
}

#[test]
fn links_a_scroll_container_clips_take_only_their_shown_cells() {
    // A 32px (two-row) scroller over four rows of links: the last two are clipped away and
    // must not catch clicks below it.
    let markup = r#"<div style="height:32px;overflow:auto"><div><a>one</a></div><div><a>two</a></div><div><a>three</a></div><div><a>four</a></div></div><p>after</p>"#;
    let (mut source, elements) = Source::new(markup);
    for (index, href) in [(2, "one"), (4, "two"), (6, "three"), (8, "four")] {
        source
            .links
            .insert(elements[index], format!("https://example.test/{href}"));
    }
    let tree = lay_out(&source);
    let list = build(&tree, &source);
    let snapshot = cells::project(&list, &tree, CELL).snapshot;
    let rects = |name: &str| {
        snapshot
            .links
            .iter()
            .find(|link| link.href.ends_with(name))
            .map(|link| link.rects.clone())
            .unwrap_or_default()
    };
    assert_eq!(rects("one").len(), 1);
    assert_eq!(rects("two").len(), 1);
    assert!(rects("three").is_empty(), "{:?}", rects("three"));
    assert!(rects("four").is_empty());
    // Text the clip hides entirely is left out of the snapshot; the shown text stays.
    assert!(!snapshot.runs.iter().any(|run| run.text == "three"));
    assert!(snapshot.runs.iter().any(|run| run.text == "two"));
}

#[cfg(feature = "raster")]
#[test]
fn raster_draws_backgrounds_borders_and_glyphs() {
    use bmux_paint::raster::{NoIslands, RasterOptions, rasterize};
    let (source, _) = Source::new(MARKUP);
    let tree = lay_out(&source);
    let list = build(&tree, &source);
    let options = RasterOptions {
        area: Some(bmux_layout::geom::Rect::new(0.0, 0.0, 320.0, 160.0)),
        ..RasterOptions::default()
    };
    let pixmap = rasterize(&list, &tree, &options, &NoIslands);
    assert_eq!((pixmap.width, pixmap.height), (320, 160));
    let straight = |x: usize, y: usize| {
        let p = pixmap.pixel(x, y);
        bmux_raster::path::composite::unpremultiply(p)
    };
    // The border (blue at half opacity over the border-box background) and the background
    // (red at half opacity over white).
    let border = straight(2, 2);
    assert!(border[2] > 200 && border[1] < 100, "{border:?}");
    let fill = straight(150, 40);
    assert!(fill[0] > 200 && fill[1] > 100 && fill[1] < 150, "{fill:?}");
    // Glyphs darken some pixels of the text's row.
    let row_has_ink = (8..120).any(|x| {
        let p = straight(x, 16);
        p[0] < 200
    });
    assert!(row_has_ink);
    // Outside everything stays the canvas colour.
    assert_eq!(straight(300, 150), [255, 255, 255, 255]);
}

/// Cells cannot turn glyphs: a vertical line's text stacks upright, one grapheme per row
/// down the line and centred across it, its lines right to left in `vertical-rl`.
#[test]
fn vertical_text_stacks_a_grapheme_per_row() {
    let (source, _) = Source::new(
        r#"<div><div style="writing-mode:vertical-rl;text-orientation:upright;font-size:16px;line-height:16px;height:32px;width:32px">ab cd</div></div>"#,
    );
    let mut layout = LayoutTree::new(&source.tree);
    let tree = layout.layout(
        Size::new(
            AvailableSpace::Definite(320.0),
            AvailableSpace::Definite(160.0),
        ),
        &MonospaceMeasurer::default(),
    );
    let list = build(&tree, &source);
    assert!(list.all_items().any(|item| matches!(
        item,
        DisplayItem::Text(text) if text.vertical == Some(bmux_paint::VerticalText::Upright)
    )));
    let snapshot = cells::project(&list, &tree, CELL).snapshot;
    let mut runs: Vec<(String, u32, u32)> = snapshot
        .runs
        .iter()
        .map(|run| (run.text.clone(), run.origin.col, run.origin.row))
        .collect();
    runs.sort();
    assert_eq!(
        runs,
        [
            ("a".to_string(), 3, 0),
            ("b".to_string(), 3, 1),
            ("c".to_string(), 1, 0),
            ("d".to_string(), 1, 1),
        ]
    );
}

/// Pixels set a vertical line's glyphs down its column: upright ones stacked, sideways ones
/// turned a quarter clockwise; either way the ink stays in the line's column and runs down
/// it.
#[cfg(feature = "raster")]
#[test]
fn raster_sets_vertical_text_down_its_column() {
    use bmux_paint::raster::{NoIslands, RasterOptions, rasterize};
    for orientation in ["upright", "sideways"] {
        let (source, _) = Source::new(&format!(
            r#"<div><div style="margin-left:100px;writing-mode:vertical-rl;text-orientation:{orientation};font-size:16px;line-height:16px;height:150px;width:16px">HHHH</div></div>"#
        ));
        let tree = lay_out(&source);
        let list = build(&tree, &source);
        let options = RasterOptions {
            area: Some(bmux_layout::geom::Rect::new(0.0, 0.0, 320.0, 160.0)),
            ..RasterOptions::default()
        };
        let pixmap = rasterize(&list, &tree, &options, &NoIslands);
        let ink = |x: usize, y: usize| {
            bmux_raster::path::composite::unpremultiply(pixmap.pixel(x, y))[0] < 200
        };
        let inked: Vec<(usize, usize)> = (0..320)
            .flat_map(|x| (0..160).map(move |y| (x, y)))
            .filter(|&(x, y)| ink(x, y))
            .collect();
        assert!(!inked.is_empty(), "{orientation}");
        // Inside the 16px column at x 100..116, and spread down over more than two glyphs.
        assert!(
            inked.iter().all(|&(x, _)| (98..118).contains(&x)),
            "{orientation}: {:?}",
            inked
                .iter()
                .map(|p| p.0)
                .collect::<std::collections::BTreeSet<_>>()
        );
        let (top, bottom) = inked
            .iter()
            .fold((usize::MAX, 0), |(t, b), &(_, y)| (t.min(y), b.max(y)));
        assert!(bottom - top > 32, "{orientation}: rows {top}..{bottom}");
    }
}
