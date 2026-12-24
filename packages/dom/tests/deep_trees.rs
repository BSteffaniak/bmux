//! Trees far deeper than any stack: scripts can build them, so no walk of the DOM may recurse
//! once per level. Every test runs on a thread with a small stack.

use bmux_dom::{AttachShadowInit, Dom, NodeId, SerializeOptions, ShadowRootMode};

/// Levels of the trees.
const DEPTH: usize = 100_000;

/// Levels for the range algorithms, which look at the ancestors of each level.
const RANGE_DEPTH: usize = 4_000;

/// Run `test` with a stack that a few thousand levels of recursion would overflow.
fn on_a_small_stack(test: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(test)
        .unwrap()
        .join()
        .unwrap();
}

/// `depth` nested elements around "text"; the outermost and the text.
fn nest(dom: &mut Dom, tag: &str, depth: usize) -> (NodeId, NodeId) {
    let document = dom.document();
    let text = dom.create_text(document, "text");
    let mut tree = text;
    for _ in 0..depth {
        let outer = dom.create_element(document, tag).unwrap();
        dom.append_child(outer, tree).unwrap();
        tree = outer;
    }
    (tree, text)
}

#[test]
fn clones_compares_serializes_and_frees() {
    on_a_small_stack(|| {
        let mut dom = Dom::new();
        let (tree, text) = nest(&mut dom, "i", DEPTH);
        let copy = dom.clone_node(tree, true).unwrap();
        assert!(dom.is_equal_node(tree, copy));
        let markup = format!("{}text{}", "<i>".repeat(DEPTH), "</i>".repeat(DEPTH));
        assert!(dom.outer_html(copy) == markup);
        dom.replace_data(text, 0, 4, "other").unwrap();
        assert!(!dom.is_equal_node(tree, copy));
        dom.normalize(tree);
        assert_eq!(dom.descendant_text_content(tree), "other");
        dom.free(tree).unwrap();
        assert!(!dom.is_alive(text) && dom.is_alive(copy));
    });
}

#[test]
fn connects_adopts_and_removes() {
    on_a_small_stack(|| {
        let mut dom = Dom::new();
        let document = dom.document();
        let (tree, text) = nest(&mut dom, "i", DEPTH);
        dom.append_child(document, tree).unwrap();
        assert!(dom.is_connected(text));
        let other = dom.create_document(true);
        dom.adopt_node(other, tree).unwrap();
        assert!(!dom.is_connected(text));
        assert_eq!(dom.node(text).owner, other);
    });
}

#[test]
fn looks_up_namespaces_from_the_bottom() {
    on_a_small_stack(|| {
        let mut dom = Dom::new();
        let document = dom.document();
        let (tree, text) = nest(&mut dom, "i", DEPTH);
        let xmlns = Some("http://www.w3.org/2000/xmlns/");
        dom.set_attribute_ns(tree, xmlns, "xmlns:p", "urn:p")
            .unwrap();
        assert_eq!(
            dom.lookup_namespace_uri(text, Some("p")).as_deref(),
            Some("urn:p")
        );
        assert_eq!(dom.lookup_prefix(text, Some("urn:p")).as_deref(), Some("p"));
        assert_eq!(dom.lookup_namespace_uri(document, Some("p")), None);
    });
}

#[test]
fn clones_nested_template_contents() {
    on_a_small_stack(|| {
        let mut dom = Dom::new();
        let document = dom.document();
        let mut tree = dom.create_text(document, "text");
        for _ in 0..DEPTH / 10 {
            let outer = dom.create_element(document, "template").unwrap();
            let contents = dom
                .node(outer)
                .element()
                .and_then(|e| e.template_contents)
                .unwrap();
            dom.append_child(contents, tree).unwrap();
            tree = outer;
        }
        let copy = dom.clone_node(tree, true).unwrap();
        assert!(dom.outer_html(tree) == dom.outer_html(copy));
        assert!(dom.outer_html(copy).contains("<template>text</template>"));
        let other = dom.create_document(true);
        dom.adopt_node(other, copy).unwrap();
        dom.free(copy).unwrap();
    });
}

#[test]
fn clones_nested_shadow_roots_and_flattens_their_slots() {
    on_a_small_stack(|| {
        let mut dom = Dom::new();
        let document = dom.document();
        let init = AttachShadowInit {
            mode: ShadowRootMode::Open,
            clonable: true,
            serializable: true,
            ..AttachShadowInit::default()
        };
        // Each host's shadow root holds the next host, whose child is a slot: the innermost
        // slot shows, through all the others, the text of the outermost host.
        let outermost = dom.create_element(document, "div").unwrap();
        let text = dom.create_text(document, "text");
        dom.append_child(outermost, text).unwrap();
        let mut host = outermost;
        let mut slot = None;
        for _ in 0..1_000 {
            let shadow = dom.attach_shadow(host, init).unwrap();
            let inner = dom.create_element(document, "div").unwrap();
            let inner_slot = dom.create_element(document, "slot").unwrap();
            dom.append_child(inner, inner_slot).unwrap();
            dom.append_child(shadow, inner).unwrap();
            host = inner;
            slot = Some(inner_slot);
        }
        assert!(dom.assigned_nodes(slot.unwrap(), true) == [text]);

        let copy = dom.clone_node(outermost, true).unwrap();
        let options = SerializeOptions {
            serializable_shadow_roots: true,
            ..SerializeOptions::default()
        };
        let markup = dom.get_html(outermost, options);
        assert_eq!(markup.matches("</template>").count(), 1_000);
        assert!(markup == dom.get_html(copy, options));
        dom.free(copy).unwrap();
    });
}

#[test]
fn clones_and_extracts_ranges() {
    on_a_small_stack(|| {
        let mut dom = Dom::new();
        let document = dom.document();
        let root = dom.create_element(document, "p").unwrap();
        let (first, start) = nest(&mut dom, "i", RANGE_DEPTH);
        let (last, end) = nest(&mut dom, "b", RANGE_DEPTH);
        dom.append_child(root, first).unwrap();
        dom.append_child(root, last).unwrap();
        let range = dom.create_range(document);
        dom.set_start(range, start, 1).unwrap();
        dom.set_end(range, end, 3).unwrap();
        let nested = |tag: &str, text: &str| {
            let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
            open.repeat(RANGE_DEPTH) + text + &close.repeat(RANGE_DEPTH)
        };
        let copy = dom.clone_contents(range).unwrap();
        assert!(dom.inner_html(copy) == nested("i", "ext") + &nested("b", "tex"));
        let moved = dom.extract_contents(range).unwrap();
        assert!(dom.inner_html(moved) == nested("i", "ext") + &nested("b", "tex"));
        assert!(dom.inner_html(root) == nested("i", "t") + &nested("b", "t"));
    });
}
