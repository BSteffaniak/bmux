//! Shared helpers for layout tests.

#![allow(dead_code)]

use bmux_layout::geom::{AvailableSpace, Rect, Size};
use bmux_layout::input::NodeKey;
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::tree::FragmentTree;
use bmux_layout::{LayoutTree, markup};

/// A laid-out markup document.
pub struct Doc {
    pub layout: LayoutTree,
    pub tree: FragmentTree,
    pub nodes: Vec<NodeKey>,
}

impl Doc {
    /// The border box of the n-th element (document order).
    pub fn rect(&self, n: usize) -> Rect {
        self.tree
            .bounding_client_rect(self.nodes[n])
            .unwrap_or_else(|| panic!("element {n} has no fragments"))
    }

    /// `(x, y, width, height)` of the n-th element.
    pub fn xywh(&self, n: usize) -> (f32, f32, f32, f32) {
        let r = self.rect(n);
        (r.x, r.y, r.width, r.height)
    }

    /// The client rects of the n-th element.
    pub fn rects(&self, n: usize) -> Vec<Rect> {
        self.tree.client_rects(self.nodes[n])
    }
}

/// Lays out markup in a viewport of `width` x 600 with Ahem-like metrics (1em advance).
pub fn layout(markup_text: &str, width: f32) -> Doc {
    layout_with(
        markup_text,
        Size::new(
            AvailableSpace::Definite(width),
            AvailableSpace::Definite(600.0),
        ),
    )
}

/// Lays out markup in a viewport.
pub fn layout_with(markup_text: &str, viewport: Size<AvailableSpace>) -> Doc {
    let (source, nodes) = markup::parse(markup_text);
    let mut layout = LayoutTree::new(&source);
    let tree = layout.layout(viewport, &MonospaceMeasurer::ahem());
    Doc {
        layout,
        tree,
        nodes,
    }
}

/// Asserts `(x, y, w, h)` within 0.01px.
#[track_caller]
pub fn assert_xywh(actual: (f32, f32, f32, f32), expected: (f32, f32, f32, f32)) {
    let close = |a: f32, b: f32| (a - b).abs() < 0.01;
    assert!(
        close(actual.0, expected.0)
            && close(actual.1, expected.1)
            && close(actual.2, expected.2)
            && close(actual.3, expected.3),
        "expected {expected:?}, got {actual:?}"
    );
}
