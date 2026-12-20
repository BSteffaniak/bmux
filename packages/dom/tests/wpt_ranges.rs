//! A curated subset of web-platform-tests `dom/ranges/` and `selection/` translated to Rust.
//!
//! Each test names the WPT file it comes from (BSD-3-Clause, see `tests/WPT-LICENSE.md`).

mod support {
    pub mod wpt;
}

use bmux_dom::range::BoundaryHow;
use bmux_dom::{BoundaryPoint, DomError};
use support::wpt::{body, by_id, el, page, text};

fn bp(node: bmux_dom::NodeId, offset: usize) -> BoundaryPoint {
    BoundaryPoint::new(node, offset)
}

// ----- Range-constructor.html / Range-set.html --------------------------------------------

#[test]
fn new_range_is_collapsed_at_document_start() {
    let mut dom = page("<body>");
    let doc = dom.document();
    let r = dom.create_range(doc);
    assert_eq!(dom.range_start(r).unwrap(), bp(doc, 0));
    assert_eq!(dom.range_end(r).unwrap(), bp(doc, 0));
    assert!(dom.range_collapsed(r));
    assert_eq!(dom.common_ancestor_container(r).unwrap(), doc);
}

#[test]
fn set_start_and_end_rules() {
    let mut dom = page("<body><p id=p>abc</p><p id=q>def</p>");
    let doc = dom.document();
    let (p, q) = (by_id(&dom, "p"), by_id(&dom, "q"));
    let t = dom.first_child(p).unwrap();
    let r = dom.create_range(doc);
    assert_eq!(dom.set_start(r, t, 4), Err(DomError::IndexSize));
    assert_eq!(dom.set_end(r, p, 2), Err(DomError::IndexSize));
    dom.set_end(r, q, 1).unwrap();
    dom.set_start(r, t, 1).unwrap();
    assert!(!dom.range_collapsed(r));
    // A start after the end moves the end too.
    dom.set_start(r, q, 1).unwrap();
    assert_eq!(dom.range_end(r).unwrap(), bp(q, 1));
    // An end before the start moves the start too.
    dom.set_end(r, t, 0).unwrap();
    assert_eq!(dom.range_start(r).unwrap(), bp(t, 0));
    // A boundary in another tree collapses the range there.
    let detached = el(&mut dom, "div");
    dom.set_start(r, detached, 0).unwrap();
    assert_eq!(dom.range_end(r).unwrap(), bp(detached, 0));
    assert_eq!(dom.range_root(r).unwrap(), detached);
    let lone = el(&mut dom, "x");
    assert_eq!(
        dom.set_start_before(r, lone),
        Err(DomError::InvalidNodeType)
    );
    assert_eq!(dom.set_end_after(r, lone), Err(DomError::InvalidNodeType));
    dom.set_start_before(r, q).unwrap();
    dom.set_end_after(r, q).unwrap();
    let b = body(&dom);
    assert_eq!(dom.range_start(r).unwrap(), bp(b, 1));
    assert_eq!(dom.range_end(r).unwrap(), bp(b, 2));
}

// ----- Range-selectNode.html / Range-collapse.html ----------------------------------------

#[test]
fn select_node_and_contents() {
    let mut dom = page("<body><p id=p>abc</p>");
    let doc = dom.document();
    let p = by_id(&dom, "p");
    let r = dom.create_range(doc);
    dom.select_node(r, p).unwrap();
    let b = body(&dom);
    assert_eq!(dom.range_start(r).unwrap(), bp(b, 0));
    assert_eq!(dom.range_end(r).unwrap(), bp(b, 1));
    let t = dom.first_child(p).unwrap();
    dom.select_node_contents(r, t).unwrap();
    assert_eq!(dom.range_end(r).unwrap(), bp(t, 3));
    assert_eq!(dom.select_node(r, doc), Err(DomError::InvalidNodeType));
    let doctype = dom.create_document_type(doc, "html", "", "").unwrap();
    assert_eq!(
        dom.select_node_contents(r, doctype),
        Err(DomError::InvalidNodeType)
    );
    dom.select_node_contents(r, p).unwrap();
    dom.collapse_range(r, false);
    assert_eq!(dom.range_start(r).unwrap(), bp(p, 1));
    dom.select_node_contents(r, p).unwrap();
    dom.collapse_range(r, true);
    assert_eq!(dom.range_end(r).unwrap(), bp(p, 0));
}

// ----- Range-compareBoundaryPoints.html / Range-comparePoint.html ---------------------------

#[test]
fn compare_boundary_points_modes_and_errors() {
    let mut dom = page("<body><p id=a>1</p><p id=b>2</p>");
    let doc = dom.document();
    let (a, b) = (by_id(&dom, "a"), by_id(&dom, "b"));
    let r1 = dom.create_range(doc);
    dom.select_node(r1, a).unwrap();
    let r2 = dom.create_range(doc);
    dom.select_node_contents(r2, b).unwrap();
    assert_eq!(
        dom.compare_boundary_points(r1, BoundaryHow::StartToStart, r2),
        Ok(-1)
    );
    assert_eq!(
        dom.compare_boundary_points(r1, BoundaryHow::StartToEnd, r2),
        Ok(-1)
    );
    assert_eq!(
        dom.compare_boundary_points(r1, BoundaryHow::EndToEnd, r2),
        Ok(-1)
    );
    assert_eq!(
        dom.compare_boundary_points(r2, BoundaryHow::EndToStart, r1),
        Ok(1)
    );
    assert_eq!(
        dom.compare_boundary_points(r1, BoundaryHow::StartToStart, r1),
        Ok(0)
    );
    assert_eq!(BoundaryHow::from_u16(4), Err(DomError::NotSupported));
    assert_eq!(BoundaryHow::from_u16(u16::MAX), Err(DomError::NotSupported));
    let lone = el(&mut dom, "x");
    let r3 = dom.create_range(doc);
    dom.select_node_contents(r3, lone).unwrap();
    assert_eq!(
        dom.compare_boundary_points(r1, BoundaryHow::StartToStart, r3),
        Err(DomError::WrongDocument)
    );
}

#[test]
fn compare_point_is_point_in_range_intersects_node() {
    let mut dom = page("<body><p id=a>hello</p><p id=b>world</p>");
    let doc = dom.document();
    let (a, b) = (by_id(&dom, "a"), by_id(&dom, "b"));
    let ta = dom.first_child(a).unwrap();
    let r = dom.create_range(doc);
    dom.set_start(r, ta, 1).unwrap();
    dom.set_end(r, ta, 3).unwrap();
    assert_eq!(dom.compare_point(r, ta, 0), Ok(-1));
    assert_eq!(dom.compare_point(r, ta, 1), Ok(0));
    assert_eq!(dom.compare_point(r, ta, 3), Ok(0));
    assert_eq!(dom.compare_point(r, ta, 4), Ok(1));
    assert_eq!(dom.compare_point(r, ta, 9), Err(DomError::IndexSize));
    assert!(dom.is_point_in_range(r, ta, 2).unwrap());
    assert!(!dom.is_point_in_range(r, b, 0).unwrap());
    let lone = el(&mut dom, "x");
    assert!(!dom.is_point_in_range(r, lone, 0).unwrap());
    assert_eq!(dom.compare_point(r, lone, 0), Err(DomError::WrongDocument));
    let doctype = dom.create_document_type(doc, "html", "", "").unwrap();
    let dt_range = dom.create_range(doc);
    assert!(
        !dom.is_point_in_range(dt_range, doctype, 0).unwrap(),
        "other root first"
    );
    assert!(dom.intersects_node(r, ta).unwrap());
    assert!(dom.intersects_node(r, a).unwrap());
    assert!(!dom.intersects_node(r, b).unwrap());
    assert!(
        dom.intersects_node(r, doc).unwrap(),
        "parentless nodes in the root intersect"
    );
    assert!(!dom.intersects_node(r, lone).unwrap());
}

// ----- Range-stringifier.html ---------------------------------------------------------------

#[test]
fn range_to_string() {
    let mut dom = page("<body><p id=a>one<b>two</b></p><!--c--><p id=b>three</p>");
    let doc = dom.document();
    let (a, b) = (by_id(&dom, "a"), by_id(&dom, "b"));
    let ta = dom.first_child(a).unwrap();
    let tb = dom.first_child(b).unwrap();
    let r = dom.create_range(doc);
    dom.set_start(r, ta, 1).unwrap();
    dom.set_end(r, tb, 2).unwrap();
    assert_eq!(
        dom.range_to_string(r).unwrap(),
        "netwoth",
        "comments do not contribute"
    );
    dom.set_start(r, tb, 1).unwrap();
    assert_eq!(dom.range_to_string(r).unwrap(), "h");
}

// ----- Range-cloneContents.html / Range-extractContents.html / Range-deleteContents.html -----

#[test]
fn clone_extract_delete_contents() {
    let mut dom = page("<body><div id=d><p id=a>abc<i>def</i></p><p id=b>ghi</p></div>");
    let doc = dom.document();
    let (d, a, b) = (by_id(&dom, "d"), by_id(&dom, "a"), by_id(&dom, "b"));
    let ta = dom.first_child(a).unwrap();
    let tb = dom.first_child(b).unwrap();
    let r = dom.create_range(doc);
    dom.set_start(r, ta, 1).unwrap();
    dom.set_end(r, tb, 1).unwrap();
    let clone = dom.clone_contents(r).unwrap();
    assert_eq!(
        dom.inner_html(clone),
        "<p id=\"a\">bc<i>def</i></p><p id=\"b\">g</p>"
    );
    assert_eq!(
        dom.inner_html(d),
        "<p id=\"a\">abc<i>def</i></p><p id=\"b\">ghi</p>"
    );
    let extracted = dom.extract_contents(r).unwrap();
    assert_eq!(
        dom.inner_html(extracted),
        "<p id=\"a\">bc<i>def</i></p><p id=\"b\">g</p>"
    );
    assert_eq!(dom.inner_html(d), "<p id=\"a\">a</p><p id=\"b\">hi</p>");
    assert_eq!(dom.range_start(r).unwrap(), bp(d, 1));
    assert!(dom.range_collapsed(r));
    // A collapsed range clones nothing.
    let empty = dom.clone_contents(r).unwrap();
    assert!(!dom.has_child_nodes(empty));
    // Delete within one text node.
    let ta = dom.first_child(a).unwrap();
    dom.append_data(ta, "bcd");
    dom.set_start(r, ta, 1).unwrap();
    dom.set_end(r, ta, 3).unwrap();
    dom.delete_contents(r).unwrap();
    assert_eq!(dom.data(ta), Some("ad"));
    assert_eq!(dom.range_end(r).unwrap(), bp(ta, 1));
    // Selecting a document's contents including the doctype cannot be extracted.
    let page_doc = dom.document();
    let doctype = dom.create_document_type(page_doc, "html", "", "").unwrap();
    let html = dom.document_element(page_doc).unwrap();
    dom.insert_before(page_doc, doctype, Some(html)).unwrap();
    dom.select_node_contents(r, page_doc).unwrap();
    assert_eq!(dom.extract_contents(r), Err(DomError::HierarchyRequest));
    assert_eq!(dom.clone_contents(r), Err(DomError::HierarchyRequest));
}

// ----- Range-insertNode.html -----------------------------------------------------------------

#[test]
fn insert_node_rules() {
    let mut dom = page("<body><p id=p>abcd</p>");
    let doc = dom.document();
    let p = by_id(&dom, "p");
    let t = dom.first_child(p).unwrap();
    let r = dom.create_range(doc);
    dom.set_start(r, t, 2).unwrap();
    let b = el(&mut dom, "b");
    dom.range_insert_node(r, b).unwrap();
    assert_eq!(dom.inner_html(p), "ab<b></b>cd");
    // The collapsed range now spans the inserted node.
    assert_eq!(dom.range_start(r).unwrap(), bp(t, 2));
    assert_eq!(dom.range_end(r).unwrap(), bp(p, 2));
    let comment = dom.create_comment(doc, "c");
    dom.append_child(p, comment).unwrap();
    dom.set_start(r, comment, 0).unwrap();
    let x = el(&mut dom, "x");
    assert_eq!(dom.range_insert_node(r, x), Err(DomError::HierarchyRequest));
    let lone = text(&mut dom, "lone");
    dom.set_start(r, lone, 1).unwrap();
    assert_eq!(dom.range_insert_node(r, x), Err(DomError::HierarchyRequest));
    dom.set_start(r, p, 0).unwrap();
    assert_eq!(dom.range_insert_node(r, p), Err(DomError::HierarchyRequest));
    // Inserting a fragment counts its children.
    let frag = dom.create_document_fragment(doc);
    let (i1, i2) = (el(&mut dom, "i"), el(&mut dom, "i"));
    dom.append_child(frag, i1).unwrap();
    dom.append_child(frag, i2).unwrap();
    dom.set_start(r, p, 0).unwrap();
    dom.collapse_range(r, true);
    dom.range_insert_node(r, frag).unwrap();
    assert_eq!(dom.range_end(r).unwrap(), bp(p, 2));
}

// ----- Range-surroundContents.html ------------------------------------------------------------

#[test]
fn surround_contents_rules() {
    let mut dom = page("<body><p id=p>ab<b>cd</b>ef</p>");
    let doc = dom.document();
    let p = by_id(&dom, "p");
    let first = dom.first_child(p).unwrap();
    let bold = dom.child_at(p, 1).unwrap();
    let inner = dom.first_child(bold).unwrap();
    let r = dom.create_range(doc);
    dom.set_start(r, first, 1).unwrap();
    dom.set_end(r, inner, 1).unwrap();
    let span = el(&mut dom, "span");
    assert_eq!(dom.surround_contents(r, span), Err(DomError::InvalidState));
    dom.set_end(r, p, 2).unwrap();
    let frag = dom.create_document_fragment(doc);
    assert_eq!(
        dom.surround_contents(r, frag),
        Err(DomError::InvalidNodeType)
    );
    let child = text(&mut dom, "old");
    dom.append_child(span, child).unwrap();
    dom.surround_contents(r, span).unwrap();
    assert_eq!(dom.inner_html(p), "a<span>b<b>cd</b></span>ef");
    assert_eq!(dom.range_start(r).unwrap(), bp(p, 1));
    assert_eq!(dom.range_end(r).unwrap(), bp(p, 2));
}

// ----- Range-mutations-*.html ---------------------------------------------------------------

#[test]
fn range_mutations_character_data() {
    let mut dom = page("<body><p id=p>abcdef</p>");
    let doc = dom.document();
    let p = by_id(&dom, "p");
    let t = dom.first_child(p).unwrap();
    let r = dom.create_range(doc);
    dom.set_start(r, t, 2).unwrap();
    dom.set_end(r, t, 5).unwrap();
    // appendData beyond the end leaves the range alone.
    dom.append_data(t, "gh");
    assert_eq!(
        (
            dom.range_start(r).unwrap().offset,
            dom.range_end(r).unwrap().offset
        ),
        (2, 5)
    );
    // insertData before the start shifts both.
    dom.insert_data(t, 0, "XX").unwrap();
    assert_eq!(
        (
            dom.range_start(r).unwrap().offset,
            dom.range_end(r).unwrap().offset
        ),
        (4, 7)
    );
    // insertData at the start offset does not move the start.
    dom.insert_data(t, 4, "Y").unwrap();
    assert_eq!(
        (
            dom.range_start(r).unwrap().offset,
            dom.range_end(r).unwrap().offset
        ),
        (4, 8)
    );
    // deleteData over the start collapses it to the offset.
    dom.delete_data(t, 3, 3).unwrap();
    assert_eq!(
        (
            dom.range_start(r).unwrap().offset,
            dom.range_end(r).unwrap().offset
        ),
        (3, 5)
    );
    // Replacing all data collapses everything inside to 0... and beyond to the new length.
    dom.set_data(t, "z");
    assert_eq!(
        (
            dom.range_start(r).unwrap().offset,
            dom.range_end(r).unwrap().offset
        ),
        (0, 0)
    );
}

#[test]
fn range_mutations_split_text_and_normalize() {
    let mut dom = page("<body><p id=p>abcdef</p>");
    let doc = dom.document();
    let p = by_id(&dom, "p");
    let t = dom.first_child(p).unwrap();
    let r = dom.create_range(doc);
    dom.set_start(r, t, 1).unwrap();
    dom.set_end(r, t, 5).unwrap();
    let after = dom.create_range(doc);
    dom.set_start(after, p, 1).unwrap();
    let tail = dom.split_text(t, 3).unwrap();
    assert_eq!(dom.range_start(r).unwrap(), bp(t, 1));
    assert_eq!(dom.range_end(r).unwrap(), bp(tail, 2));
    assert_eq!(
        dom.range_start(after).unwrap(),
        bp(p, 2),
        "boundary after the split node moves"
    );
    dom.normalize(p);
    assert_eq!(dom.range_end(r).unwrap(), bp(t, 5));
    assert_eq!(dom.range_start(after).unwrap(), bp(p, 1));
}

#[test]
fn range_mutations_child_list() {
    let mut dom = page("<body><div id=d><a></a><b></b><i></i></div>");
    let doc = dom.document();
    let d = by_id(&dom, "d");
    let (a, b) = (dom.child_at(d, 0).unwrap(), dom.child_at(d, 1).unwrap());
    let r = dom.create_range(doc);
    dom.set_start(r, d, 1).unwrap();
    dom.set_end(r, d, 3).unwrap();
    // Inserting before the start shifts both.
    let x = el(&mut dom, "x");
    dom.insert_before(d, x, Some(a)).unwrap();
    assert_eq!(
        (
            dom.range_start(r).unwrap().offset,
            dom.range_end(r).unwrap().offset
        ),
        (2, 4)
    );
    // Removing a node inside the range shrinks the end.
    dom.remove(b);
    assert_eq!(
        (
            dom.range_start(r).unwrap().offset,
            dom.range_end(r).unwrap().offset
        ),
        (2, 3)
    );
    // Removing an ancestor of a boundary moves it to the removed node's position.
    let inner = dom.create_range(doc);
    let i = dom.child_at(d, 2).unwrap();
    dom.set_start(inner, i, 0).unwrap();
    dom.remove(d);
    let body = body(&dom);
    assert_eq!(dom.range_start(inner).unwrap(), bp(body, 0));
    // Appending to the range's container at the end does not extend it.
    let r2 = dom.create_range(doc);
    dom.select_node_contents(r2, d).unwrap();
    let y = el(&mut dom, "y");
    dom.append_child(d, y).unwrap();
    assert_eq!(dom.range_end(r2).unwrap(), bp(d, 3));
}

// ----- Selection API (selection/*.html) ------------------------------------------------------

#[test]
fn selection_collapse_extend_and_set_base_and_extent() {
    let mut dom = page("<body><p id=a>one</p><p id=b>two</p>");
    let doc = dom.document();
    let (a, b) = (by_id(&dom, "a"), by_id(&dom, "b"));
    let (ta, tb) = (dom.first_child(a).unwrap(), dom.first_child(b).unwrap());
    assert_eq!(
        dom.selection_collapse(doc, Some(ta), 9),
        Err(DomError::IndexSize)
    );
    dom.selection_collapse(doc, Some(ta), 1).unwrap();
    assert!(dom.selection_is_collapsed(doc));
    dom.selection_extend(doc, tb, 2).unwrap();
    assert_eq!(dom.selection_to_string(doc), "netw");
    dom.selection_set_base_and_extent(doc, bp(tb, 1), bp(ta, 2))
        .unwrap();
    assert_eq!(dom.selection_anchor(doc), Some(bp(tb, 1)));
    assert_eq!(dom.selection_focus(doc), Some(bp(ta, 2)));
    assert_eq!(dom.selection_to_string(doc), "et");
    let range = dom.selection_range_at(doc, 0).unwrap();
    assert_eq!(dom.range_start(range).unwrap(), bp(ta, 2));
    assert!(dom.selection_contains_node(doc, a, true));
    assert!(!dom.selection_contains_node(doc, a, false));
    dom.selection_delete_from_document(doc).unwrap();
    assert_eq!(
        dom.text_content(dom.body(doc).unwrap()).as_deref(),
        Some("onwo")
    );
    dom.selection_remove_all_ranges(doc);
    assert_eq!(dom.selection_range_count(doc), 0);
    assert_eq!(
        dom.selection_extend(doc, ta, 0),
        Err(DomError::InvalidState)
    );
}

#[test]
fn selection_add_range_ignores_second_and_foreign_ranges() {
    let mut dom = page("<body><p id=a>one</p>");
    let doc = dom.document();
    let a = by_id(&dom, "a");
    let r1 = dom.create_range(doc);
    dom.select_node(r1, a).unwrap();
    dom.selection_add_range(doc, r1);
    assert_eq!(dom.selection_range_count(doc), 1);
    let r2 = dom.create_range(doc);
    dom.selection_add_range(doc, r2);
    assert_eq!(dom.selection_range_at(doc, 0), Ok(r1));
    let lone = el(&mut dom, "x");
    let r3 = dom.create_range(doc);
    dom.select_node_contents(r3, lone).unwrap();
    dom.selection_remove_all_ranges(doc);
    dom.selection_add_range(doc, r3);
    assert_eq!(dom.selection_range_count(doc), 0);
    assert_eq!(dom.selection_remove_range(doc, r1), Err(DomError::NotFound));
    // The selection's range is live.
    dom.selection_add_range(doc, r1);
    let b = body(&dom);
    let first = el(&mut dom, "hr");
    dom.insert_before(b, first, Some(a)).unwrap();
    // A boundary at the insertion offset itself stays; the end shifts.
    assert_eq!(dom.range_start(r1).unwrap(), bp(b, 0));
    assert_eq!(dom.range_end(r1).unwrap(), bp(b, 2));
}
