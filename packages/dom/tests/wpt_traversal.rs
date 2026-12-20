//! A curated subset of web-platform-tests `dom/traversal/` translated to Rust.
//!
//! Each test names the WPT file it comes from (BSD-3-Clause, see `tests/WPT-LICENSE.md`).

mod support {
    pub mod wpt;
}

use bmux_dom::traversal::show;
use bmux_dom::{Dom, FilterResult, NodeId, TreeWalker};
use support::wpt::{by_id, page};

/// The tree from TreeWalker-traversal-*.html:
/// `<div id=A><div id=B1><div id=C1></div></div><div id=B2></div><div id=B3></div></div>`.
fn fixture() -> (Dom, NodeId) {
    let dom = page(
        "<body><div id=A><div id=B1><div id=C1></div></div><div id=B2></div><div id=B3></div></div>",
    );
    let a = by_id(&dom, "A");
    (dom, a)
}

fn id(dom: &Dom, node: Option<NodeId>) -> Option<String> {
    node.map(|n| dom.element_id(n).to_string())
}

fn filter_on(
    target: &'static str,
    verdict: FilterResult,
) -> impl FnMut(&mut Dom, NodeId) -> FilterResult {
    move |dom: &mut Dom, n: NodeId| {
        if dom.element_id(n) == target {
            verdict
        } else {
            FilterResult::Accept
        }
    }
}

// ----- TreeWalker-traversal-skip.html ------------------------------------------------------

#[test]
fn tree_walker_skip_descends_into_skipped_nodes() {
    let (mut dom, a) = fixture();
    let mut f = filter_on("B1", FilterResult::Skip);
    let mut walker = TreeWalker::new(a, show::ELEMENT);
    assert_eq!(
        {
            let n = walker.next_node(&mut dom, Some(&mut f));
            id(&dom, n)
        }
        .as_deref(),
        Some("C1")
    );
    let mut walker = TreeWalker::new(a, show::ELEMENT);
    assert_eq!(
        {
            let n = walker.first_child(&mut dom, Some(&mut f));
            id(&dom, n)
        }
        .as_deref(),
        Some("C1")
    );
    // nextSibling from C1 climbs through the skipped B1.
    assert_eq!(
        {
            let n = walker.next_sibling(&mut dom, Some(&mut f));
            id(&dom, n)
        }
        .as_deref(),
        Some("B2")
    );
    // parentNode from C1 skips B1 and lands on A.
    walker.current = by_id(&dom, "C1");
    assert_eq!(
        {
            let n = walker.parent_node(&mut dom, Some(&mut f));
            id(&dom, n)
        }
        .as_deref(),
        Some("A")
    );
    walker.current = by_id(&dom, "B2");
    assert_eq!(
        {
            let n = walker.previous_sibling(&mut dom, Some(&mut f));
            id(&dom, n)
        }
        .as_deref(),
        Some("C1")
    );
    walker.current = by_id(&dom, "B2");
    assert_eq!(
        {
            let n = walker.previous_node(&mut dom, Some(&mut f));
            id(&dom, n)
        }
        .as_deref(),
        Some("C1")
    );
}

// ----- TreeWalker-traversal-reject.html ------------------------------------------------------

#[test]
fn tree_walker_reject_skips_subtrees() {
    let (mut dom, a) = fixture();
    let mut f = filter_on("B1", FilterResult::Reject);
    let mut walker = TreeWalker::new(a, show::ELEMENT);
    assert_eq!(
        {
            let n = walker.next_node(&mut dom, Some(&mut f));
            id(&dom, n)
        }
        .as_deref(),
        Some("B2")
    );
    let mut walker = TreeWalker::new(a, show::ELEMENT);
    assert_eq!(
        {
            let n = walker.first_child(&mut dom, Some(&mut f));
            id(&dom, n)
        }
        .as_deref(),
        Some("B2")
    );
    walker.current = by_id(&dom, "B2");
    assert_eq!(
        {
            let n = walker.previous_sibling(&mut dom, Some(&mut f));
            id(&dom, n)
        },
        None
    );
    walker.current = by_id(&dom, "B2");
    assert_eq!(
        {
            let n = walker.previous_node(&mut dom, Some(&mut f));
            id(&dom, n)
        }
        .as_deref(),
        Some("A")
    );
    // parentNode from C1: the rejected parent is passed over.
    walker.current = by_id(&dom, "C1");
    assert_eq!(
        {
            let n = walker.parent_node(&mut dom, Some(&mut f));
            id(&dom, n)
        }
        .as_deref(),
        Some("A")
    );
}

// ----- TreeWalker-currentNode.html / TreeWalker-walking-outside-a-tree.html ----------------

#[test]
fn tree_walker_current_node_outside_root() {
    let (mut dom, a) = fixture();
    let b2 = by_id(&dom, "B2");
    let mut walker = TreeWalker::new(b2, show::ALL);
    // currentNode may be set outside the root; traversal continues from there.
    walker.current = by_id(&dom, "C1");
    assert_eq!(walker.parent_node(&mut dom, None), Some(by_id(&dom, "B1")));
    assert_eq!(walker.next_sibling(&mut dom, None), Some(b2));
    // From the root, there is no parent within the walker.
    walker.current = b2;
    assert_eq!(walker.parent_node(&mut dom, None), None);
    let _ = a;
}

#[test]
fn tree_walker_what_to_show() {
    let mut dom = page("<body><p id=p>a<!--c-->b<i>c</i></p>");
    let p = by_id(&dom, "p");
    let mut walker = TreeWalker::new(p, show::TEXT);
    let mut texts = Vec::new();
    while let Some(n) = walker.next_node(&mut dom, None) {
        texts.push(dom.data(n).unwrap().to_string());
    }
    assert_eq!(texts, vec!["a", "b", "c"]);
    let mut walker = TreeWalker::new(p, show::COMMENT);
    assert_eq!(
        walker
            .first_child(&mut dom, None)
            .and_then(|n| dom.data(n).map(str::to_string))
            .as_deref(),
        Some("c")
    );
    let mut walker = TreeWalker::new(p, show::ELEMENT);
    assert_eq!(
        walker
            .last_child(&mut dom, None)
            .and_then(|n| dom.local_name(n).map(str::to_string))
            .as_deref(),
        Some("i")
    );
}

#[test]
fn tree_walker_filter_may_mutate() {
    let (mut dom, a) = fixture();
    let mut f = |dom: &mut Dom, n: NodeId| {
        if dom.element_id(n) == "B2" {
            dom.remove(n);
        }
        FilterResult::Accept
    };
    let mut walker = TreeWalker::new(a, show::ELEMENT);
    let mut seen = Vec::new();
    while let Some(n) = walker.next_node(&mut dom, Some(&mut f)) {
        seen.push(dom.element_id(n).to_string());
    }
    // B2 was accepted before it was detached; the walk then stops because B2 has no next
    // sibling or parent within the root.
    assert_eq!(seen, vec!["B1", "C1", "B2"]);
}

// ----- NodeIterator.html / NodeIterator-removal.html ----------------------------------------

#[test]
fn node_iterator_order_and_directions() {
    let (mut dom, a) = fixture();
    let it = dom.create_node_iterator(a, show::ELEMENT);
    let mut forward = Vec::new();
    while let Some(n) = dom.node_iterator_next(it, None) {
        forward.push(dom.element_id(n).to_string());
    }
    assert_eq!(forward, vec!["A", "B1", "C1", "B2", "B3"]);
    let mut backward = Vec::new();
    while let Some(n) = dom.node_iterator_previous(it, None) {
        backward.push(dom.element_id(n).to_string());
    }
    assert_eq!(backward, vec!["B3", "B2", "C1", "B1", "A"]);
    // Changing direction returns the same node once.
    let first = dom.node_iterator_next(it, None);
    assert_eq!(dom.node_iterator_previous(it, None), first);
}

#[test]
fn node_iterator_removal_steps() {
    // Removing the reference node with the pointer before it moves the reference forward.
    let (mut dom, a) = fixture();
    let it = dom.create_node_iterator(a, show::ELEMENT);
    dom.node_iterator_next(it, None); // A
    dom.node_iterator_next(it, None); // B1
    dom.node_iterator_previous(it, None); // B1, pointer before
    let b1 = by_id(&dom, "B1");
    dom.remove(b1);
    let (reference, before) = dom.node_iterator_reference(it).unwrap();
    assert_eq!(dom.element_id(reference), "B2");
    assert!(before);
    assert_eq!(
        {
            let n = dom.node_iterator_next(it, None);
            id(&dom, n)
        }
        .as_deref(),
        Some("B2")
    );
    // Removing the last node with the pointer before it flips the pointer and moves back.
    let b3 = by_id(&dom, "B3");
    dom.node_iterator_next(it, None); // B3
    dom.node_iterator_previous(it, None); // B3, pointer before
    dom.remove(b3);
    let (reference, before) = dom.node_iterator_reference(it).unwrap();
    assert_eq!(dom.element_id(reference), "B2");
    assert!(!before);
    // Removing a node with the pointer after it moves to the previous node in tree order.
    let (mut dom, a) = fixture();
    let it = dom.create_node_iterator(a, show::ALL);
    let c1 = by_id(&dom, "C1");
    while dom.node_iterator_next(it, None) != Some(c1) {}
    let b1 = by_id(&dom, "B1");
    dom.remove(b1);
    assert_eq!(dom.node_iterator_reference(it), Some((a, false)));
    // Removing the root does nothing to the iterator.
    let body = dom.parent(a).unwrap();
    let it2 = dom.create_node_iterator(a, show::ALL);
    dom.remove_child(body, a).unwrap();
    assert_eq!(dom.node_iterator_reference(it2), Some((a, true)));
}

#[test]
fn node_iterator_filters_and_release() {
    let (mut dom, a) = fixture();
    let it = dom.create_node_iterator(a, show::ELEMENT);
    let mut reject_b1 = filter_on("B1", FilterResult::Reject);
    let mut seen = Vec::new();
    while let Some(n) = dom.node_iterator_next(it, Some(&mut reject_b1)) {
        seen.push(dom.element_id(n).to_string());
    }
    // Iterators treat reject like skip: C1 is still visited.
    assert_eq!(seen, vec!["A", "C1", "B2", "B3"]);
    dom.release_node_iterator(it);
    assert_eq!(dom.node_iterator_reference(it), None);
    assert_eq!(dom.node_iterator_next(it, None), None);
}
