//! A `bmux_dom` document styled by `bmux_css` (user-agent sheet, an author sheet and `style`
//! attributes) flowing into layout through the `LayoutSource` boundary.

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_css::media::Device;
use bmux_css::properties::ComputedValues;
use bmux_css::stylesheet::{Origin, ParseOptions, Stylesheet};
use bmux_css::stylist::Stylist;
use bmux_dom::{Dom, NodeId, NodeType};
use bmux_html_parser::ParseOpts;
use bmux_layout::LayoutTree;
use bmux_layout::geom::{AvailableSpace, Size};
use bmux_layout::input::{
    ElementData, ElementKind, LayoutSource, NodeData, NodeKey, ReplacedContent,
};
use bmux_layout::text::MonospaceMeasurer;

/// A DOM plus computed styles, exposed to layout.
struct DomSource {
    dom: Dom,
    root: NodeId,
    styles: BTreeMap<u64, ComputedValues>,
}

impl DomSource {
    fn new(html: &str, css: &str) -> Self {
        let dom = Dom::parse_html(html.as_bytes(), ParseOpts::default());
        let root = dom
            .document_element(dom.document())
            .expect("document element");
        let mut stylist = Stylist::new(Device::with_viewport(400.0, 300.0));
        let sheet = Stylesheet::parse(
            css,
            Origin::Author,
            &mut ParseOptions {
                import_resolver: None,
            },
        );
        stylist.add_stylesheet(Arc::new(sheet));
        let mut source = Self {
            dom,
            root,
            styles: BTreeMap::new(),
        };
        source.style_subtree(&stylist, root, None, None);
        source
    }

    fn style_subtree(
        &mut self,
        stylist: &Stylist,
        node: NodeId,
        parent: Option<&ComputedValues>,
        root: Option<&ComputedValues>,
    ) {
        let element = self.dom.element_ref(node).expect("element");
        let style = stylist.compute_style(&element, parent, root);
        let children: Vec<NodeId> = self
            .dom
            .children(node)
            .filter(|&c| self.dom.node_type(c) == NodeType::Element)
            .collect();
        let root_style = root.cloned().unwrap_or_else(|| style.clone());
        for child in children {
            self.style_subtree(stylist, child, Some(&style), Some(&root_style));
        }
        self.styles.insert(node.to_bits(), style);
    }

    fn id(key: NodeKey) -> NodeId {
        NodeId::from_bits(key.0).expect("valid node id")
    }
}

impl LayoutSource for DomSource {
    fn root(&self) -> Option<NodeKey> {
        Some(NodeKey(self.root.to_bits()))
    }

    fn node(&self, key: NodeKey) -> NodeData<'_> {
        let id = Self::id(key);
        if let Some(style) = self.styles.get(&key.0) {
            let mut data = ElementData::new(style);
            match self.dom.local_name(id) {
                Some("img") => {
                    let size = |name| {
                        self.dom
                            .get_attribute(id, name)
                            .and_then(|v| v.parse::<f32>().ok())
                    };
                    data.kind = ElementKind::Replaced(ReplacedContent {
                        natural_width: size("width"),
                        natural_height: size("height"),
                        natural_ratio: None,
                        text_baseline: false,
                    });
                }
                Some("br") => data.kind = ElementKind::LineBreak,
                _ => {}
            }
            NodeData::Element(data)
        } else {
            NodeData::Text(self.dom.node(id).character_data().unwrap_or(""))
        }
    }

    fn children(&self, key: NodeKey, out: &mut Vec<NodeKey>) {
        for child in self.dom.children(Self::id(key)) {
            match self.dom.node_type(child) {
                NodeType::Element | NodeType::Text => out.push(NodeKey(child.to_bits())),
                _ => {}
            }
        }
    }
}

#[test]
fn styled_dom_lays_out() {
    let html = r#"<!doctype html><html><head><title>t</title></head><body>
        <div id="flex"><div class="item">one</div><div class="item" style="flex-grow:3">two</div></div>
        <p>para<br>graph <img width="20" height="10"></p>
        <ul><li>first</li></ul>
    </body></html>"#;
    let css = "html, body { margin: 0; font-size: 10px; line-height: 10px }
        #flex { display: flex; width: 200px }
        .item { flex: 1 1 0 }
        p { margin: 5px 0 }";
    let source = DomSource::new(html, css);
    let mut layout = LayoutTree::new(&source);
    let tree = layout.layout(
        Size::new(
            AvailableSpace::Definite(400.0),
            AvailableSpace::Definite(300.0),
        ),
        &MonospaceMeasurer::ahem(),
    );
    // head is display: none (user-agent sheet); body fills the viewport width.
    let find = |pred: &dyn Fn(NodeId) -> bool| -> NodeId {
        fn walk(dom: &Dom, node: NodeId, pred: &dyn Fn(NodeId) -> bool) -> Option<NodeId> {
            if pred(node) {
                return Some(node);
            }
            dom.children(node).find_map(|c| walk(dom, c, pred))
        }
        walk(&source.dom, source.root, pred).expect("node")
    };
    let dom = &source.dom;
    let items: Vec<NodeId> = {
        let flex = find(&|n| dom.get_attribute(n, "id").as_deref() == Some("flex"));
        dom.children(flex)
            .filter(|&c| dom.node_type(c) == NodeType::Element)
            .collect()
    };
    let a = tree
        .bounding_client_rect(NodeKey(items[0].to_bits()))
        .unwrap();
    let b = tree
        .bounding_client_rect(NodeKey(items[1].to_bits()))
        .unwrap();
    assert!(
        (a.width - 50.0).abs() < 0.01 && (b.width - 150.0).abs() < 0.01,
        "{a:?} {b:?}"
    );
    let p = find(&|n| dom.local_name(n) == Some("p"));
    let p_rect = tree.bounding_client_rect(NodeKey(p.to_bits())).unwrap();
    // Two lines: "para" then "graph" + the image (10px tall on the baseline).
    assert!((p_rect.y - 15.0).abs() < 0.01, "{p_rect:?}");
    assert!(p_rect.height >= 20.0, "{p_rect:?}");
    let head = find(&|n| dom.local_name(n) == Some("head"));
    assert!(tree.bounding_client_rect(NodeKey(head.to_bits())).is_none());
    let li = find(&|n| dom.local_name(n) == Some("li"));
    assert!(tree.bounding_client_rect(NodeKey(li.to_bits())).is_some());
}
