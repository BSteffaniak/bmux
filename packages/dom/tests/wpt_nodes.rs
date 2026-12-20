//! A curated subset of web-platform-tests `dom/nodes/` translated to Rust.
//!
//! Each test names the WPT file it comes from; assertions follow the originals (BSD-3-Clause,
//! see `tests/WPT-LICENSE.md`). JavaScript-only aspects (IDL conversions, wrapper identity)
//! are left out.

mod support {
    pub mod wpt;
}

use bmux_dom::mutation::position::{
    CONTAINED_BY, CONTAINS, DISCONNECTED, FOLLOWING, IMPLEMENTATION_SPECIFIC, PRECEDING,
};
use bmux_dom::node::{HTML_NS, SVG_NS, XML_NS, XMLNS_NS};
use bmux_dom::{
    CollectionFilter, Dom, DomError, LiveCollection, MutationType, NodeOrText, NodeType,
    ObserverInit,
};
use support::wpt::{body, by_id, el, page, text};

// ----- Node-appendChild.html ------------------------------------------------------------

#[test]
fn append_child_to_leaf_nodes_throws() {
    let mut dom = page("<body>");
    let doc = dom.document();
    let leaves = [
        dom.create_text(doc, "Foo"),
        dom.create_comment(doc, "Foo"),
        dom.create_processing_instruction(doc, "foo", "bar")
            .unwrap(),
        dom.create_document_type(doc, "html", "", "").unwrap(),
    ];
    for leaf in leaves {
        let child = el(&mut dom, "div");
        assert_eq!(
            dom.append_child(leaf, child),
            Err(DomError::HierarchyRequest)
        );
    }
}

#[test]
fn append_child_adopts_an_orphan_from_another_document() {
    let mut dom = page("<body>");
    let other = dom.create_html_document(Some("x"));
    let s = dom.create_element(other, "a").unwrap();
    assert_eq!(dom.owner_document(s), Some(other));
    let b = body(&dom);
    assert_eq!(dom.append_child(b, s), Ok(s));
    assert_eq!(dom.owner_document(s), Some(dom.document()));
}

#[test]
fn append_child_moves_a_node_from_another_document() {
    let mut dom = page("<body>");
    let other = dom.create_html_document(Some("x"));
    let other_body = dom.body(other).unwrap();
    let s = dom.create_element(other, "a").unwrap();
    dom.append_child(other_body, s).unwrap();
    let b = body(&dom);
    dom.append_child(b, s).unwrap();
    assert_eq!(dom.parent(s), Some(b));
    assert!(!dom.has_child_nodes(other_body));
}

// ----- Node-insertBefore.html -------------------------------------------------------------

#[test]
fn insert_before_inclusive_ancestor_throws_before_not_found() {
    let mut dom = page("<body><div id=log></div>");
    let doc = dom.document();
    let b = body(&dom);
    let log = by_id(&dom, "log");
    let html = dom.document_element(doc).unwrap();
    assert_eq!(
        dom.insert_before(b, b, Some(log)),
        Err(DomError::HierarchyRequest)
    );
    assert_eq!(
        dom.insert_before(b, html, Some(log)),
        Err(DomError::HierarchyRequest)
    );
    let stranger = el(&mut dom, "x");
    assert_eq!(
        dom.insert_before(b, b, Some(stranger)),
        Err(DomError::HierarchyRequest)
    );
}

#[test]
fn insert_before_reference_child_of_other_parent_throws_not_found() {
    let mut dom = page("");
    let (a, b, c) = (
        el(&mut dom, "div"),
        el(&mut dom, "div"),
        el(&mut dom, "div"),
    );
    assert_eq!(dom.insert_before(a, b, Some(c)), Err(DomError::NotFound));
}

#[test]
fn insert_before_document_or_text_into_document_throws() {
    let mut dom = Dom::new();
    let doc = dom.create_html_document(Some("title"));
    let doc2 = dom.create_html_document(Some("title2"));
    let html = dom.document_element(doc).unwrap();
    assert_eq!(
        dom.insert_before(doc, doc2, Some(html)),
        Err(DomError::HierarchyRequest)
    );
    let t = dom.create_text(doc, "text");
    assert_eq!(
        dom.insert_before(doc, t, Some(html)),
        Err(DomError::HierarchyRequest)
    );
    let doctype = dom.create_document_type(doc, "html", "", "").unwrap();
    let div = dom.create_element(doc, "div").unwrap();
    assert_eq!(
        dom.insert_before(div, doctype, None),
        Err(DomError::HierarchyRequest)
    );
}

#[test]
fn insert_before_fragment_into_document_rules() {
    let mut dom = Dom::new();
    let doc = dom.create_html_document(Some("title"));
    let html = dom.document_element(doc).unwrap();
    // A fragment with two elements.
    let df = dom.create_document_fragment(doc);
    let (a, b) = (
        dom.create_element(doc, "a").unwrap(),
        dom.create_element(doc, "b").unwrap(),
    );
    dom.append_child(df, a).unwrap();
    dom.append_child(df, b).unwrap();
    assert_eq!(
        dom.insert_before(doc, df, None),
        Err(DomError::HierarchyRequest)
    );
    // A fragment with a text node.
    let df = dom.create_document_fragment(doc);
    let t = dom.create_text(doc, "text");
    dom.append_child(df, t).unwrap();
    assert_eq!(
        dom.insert_before(doc, df, None),
        Err(DomError::HierarchyRequest)
    );
    // A fragment with one element when the document already has one.
    let df = dom.create_document_fragment(doc);
    let a = dom.create_element(doc, "a").unwrap();
    dom.append_child(df, a).unwrap();
    assert_eq!(
        dom.insert_before(doc, df, Some(html)),
        Err(DomError::HierarchyRequest)
    );
    // An element before the doctype.
    dom.remove(html);
    let doctype = dom.doctype(doc).unwrap();
    let x = dom.create_element(doc, "x").unwrap();
    assert_eq!(
        dom.insert_before(doc, x, Some(doctype)),
        Err(DomError::HierarchyRequest)
    );
    // A comment is fine anywhere.
    let comment = dom.create_comment(doc, "c");
    assert!(dom.insert_before(doc, comment, Some(doctype)).is_ok());
}

#[test]
fn insert_before_doctype_rules() {
    let mut dom = Dom::new();
    let doc = dom.create_document(true);
    let html = dom.create_element(doc, "html").unwrap();
    dom.append_child(doc, html).unwrap();
    let doctype = dom.create_document_type(doc, "html", "", "").unwrap();
    // After the element: refused.
    assert_eq!(
        dom.insert_before(doc, doctype, None),
        Err(DomError::HierarchyRequest)
    );
    assert!(dom.insert_before(doc, doctype, Some(html)).is_ok());
    let second = dom.create_document_type(doc, "html", "", "").unwrap();
    assert_eq!(
        dom.insert_before(doc, second, Some(doctype)),
        Err(DomError::HierarchyRequest)
    );
}

// ----- Node-replaceChild.html -------------------------------------------------------------

#[test]
fn replace_child_errors() {
    let mut dom = page("<body>");
    let b = body(&dom);
    let a = el(&mut dom, "div");
    let stranger = el(&mut dom, "div");
    assert_eq!(dom.replace_child(b, a, stranger), Err(DomError::NotFound));
    dom.append_child(b, a).unwrap();
    assert_eq!(dom.replace_child(a, b, a), Err(DomError::HierarchyRequest));
    let doc = dom.document();
    let html = dom.document_element(doc).unwrap();
    let doctype = dom.doctype(doc);
    assert!(doctype.is_none());
    let t = text(&mut dom, "t");
    let comment = dom.create_comment(doc, "c");
    dom.insert_before(doc, comment, Some(html)).unwrap();
    assert_eq!(
        dom.replace_child(doc, t, comment),
        Err(DomError::HierarchyRequest)
    );
    // Replacing the comment with a second element is refused.
    let second = el(&mut dom, "x");
    assert_eq!(
        dom.replace_child(doc, second, comment),
        Err(DomError::HierarchyRequest)
    );
    // Replacing the document element itself with an element is allowed.
    assert_eq!(dom.replace_child(doc, second, html), Ok(html));
}

#[test]
fn replace_child_with_next_sibling_and_itself() {
    let mut dom = page("<body>");
    let b = body(&dom);
    let (x, y, z) = (el(&mut dom, "x"), el(&mut dom, "y"), el(&mut dom, "z"));
    dom.append_child(b, x).unwrap();
    dom.append_child(b, y).unwrap();
    dom.append_child(b, z).unwrap();
    dom.replace_child(b, y, x).unwrap();
    assert_eq!(dom.children(b).collect::<Vec<_>>(), vec![y, z]);
    dom.replace_child(b, y, y).unwrap();
    assert_eq!(dom.children(b).collect::<Vec<_>>(), vec![y, z]);
}

#[test]
fn replace_child_doctype_rules() {
    let mut dom = Dom::new();
    let doc = dom.create_html_document(None);
    let doctype = dom.doctype(doc).unwrap();
    let html = dom.document_element(doc).unwrap();
    let new_doctype = dom.create_document_type(doc, "x", "", "").unwrap();
    assert_eq!(dom.replace_child(doc, new_doctype, doctype), Ok(doctype));
    let another = dom.create_document_type(doc, "y", "", "").unwrap();
    assert_eq!(
        dom.replace_child(doc, another, html),
        Err(DomError::HierarchyRequest)
    );
}

// ----- Node-removeChild.html --------------------------------------------------------------

#[test]
fn remove_child_requires_a_child() {
    let mut dom = page("<body><p id=p>");
    let b = body(&dom);
    let p = by_id(&dom, "p");
    let s = el(&mut dom, "span");
    assert_eq!(dom.remove_child(b, s), Err(DomError::NotFound));
    assert_eq!(dom.remove_child(p, p), Err(DomError::NotFound));
    assert_eq!(dom.remove_child(b, p), Ok(p));
    assert_eq!(dom.parent(p), None);
}

// ----- Node-cloneNode.html ----------------------------------------------------------------

#[test]
fn clone_node_copies_names_attributes_and_data() {
    let mut dom = page("<body>");
    let doc = dom.document();
    let el_ = dom
        .create_element_ns(doc, Some(SVG_NS), "svg:circle")
        .unwrap();
    dom.set_attribute(el_, "r", "1").unwrap();
    dom.set_attribute_ns(el_, Some("urn:x"), "p:q", "v")
        .unwrap();
    let copy = dom.clone_node(el_, false).unwrap();
    assert_eq!(dom.namespace_uri(copy), Some(SVG_NS));
    assert_eq!(dom.prefix(copy), Some("svg"));
    assert_eq!(dom.local_name(copy), Some("circle"));
    assert_eq!(
        dom.get_attribute_ns(copy, Some("urn:x"), "q").as_deref(),
        Some("v")
    );
    assert!(dom.is_equal_node(el_, copy));
    let pi = dom.create_processing_instruction(doc, "t", "d").unwrap();
    let pi_copy = dom.clone_node(pi, true).unwrap();
    assert_eq!(dom.node_name(pi_copy), "t");
    assert_eq!(dom.data(pi_copy), Some("d"));
    let doctype = dom.create_document_type(doc, "html", "p", "s").unwrap();
    let dt_copy = dom.clone_node(doctype, false).unwrap();
    assert_eq!(dom.doctype_data(dt_copy).unwrap().public_id, "p");
}

#[test]
fn clone_document_and_fragment() {
    let mut dom = Dom::new();
    let doc = dom.create_html_document(Some("t"));
    let shallow = dom.clone_node(doc, false).unwrap();
    assert_eq!(dom.node_type(shallow), NodeType::Document);
    assert!(!dom.has_child_nodes(shallow));
    let deep = dom.clone_node(doc, true).unwrap();
    assert_eq!(dom.children(deep).count(), 2);
    let html = dom.document_element(deep).unwrap();
    assert_eq!(dom.owner_document(html), Some(deep));
    let frag = dom.create_document_fragment(doc);
    let t = dom.create_text(doc, "x");
    dom.append_child(frag, t).unwrap();
    let frag_copy = dom.clone_node(frag, true).unwrap();
    assert_eq!(dom.text_content(frag_copy).as_deref(), Some("x"));
}

#[test]
fn clone_copies_form_state_and_template_contents() {
    let mut dom = page("<body><input id=i><template id=t><b>x</b></template>");
    let input = by_id(&dom, "i");
    dom.set_control_value(input, "typed");
    let copy = dom.clone_node(input, false).unwrap();
    assert_eq!(dom.control_value(copy), "typed");
    let template = by_id(&dom, "t");
    let copy = dom.clone_node(template, true).unwrap();
    assert_eq!(dom.inner_html(copy), "<b>x</b>");
    let shallow = dom.clone_node(template, false).unwrap();
    assert_eq!(dom.inner_html(shallow), "");
}

// ----- Node-normalize.html ----------------------------------------------------------------

#[test]
fn normalize_merges_and_drops_empty_text() {
    let mut dom = page("");
    let doc = dom.document();
    let df = dom.create_document_fragment(doc);
    let (t1, t2, t3, t4) = (
        dom.create_text(doc, "1"),
        dom.create_text(doc, "2"),
        dom.create_text(doc, "3"),
        dom.create_text(doc, "4"),
    );
    dom.append_child(df, t1).unwrap();
    dom.append_child(df, t2).unwrap();
    assert_eq!(dom.children(df).count(), 2);
    assert_eq!(dom.text_content(df).as_deref(), Some("12"));
    let e = dom.create_element(doc, "x").unwrap();
    dom.append_child(df, e).unwrap();
    dom.append_child(e, t3).unwrap();
    dom.append_child(e, t4).unwrap();
    dom.normalize(df);
    assert_eq!(dom.children(df).count(), 2);
    assert_eq!(dom.data(t1), Some("12"));
    assert_eq!(dom.children(e).count(), 1);
    assert_eq!(dom.data(t3), Some("34"));
    assert_eq!(dom.parent(t2), None);
    assert_eq!(dom.parent(t4), None);
}

#[test]
fn normalize_empty_text_nodes_separated_by_non_empty() {
    let mut dom = page("");
    let doc = dom.document();
    let div = dom.create_element(doc, "div").unwrap();
    let t1 = dom.create_text(doc, "");
    let t2 = dom.create_text(doc, "a");
    let t3 = dom.create_text(doc, "");
    dom.append_child(div, t1).unwrap();
    dom.append_child(div, t2).unwrap();
    dom.append_child(div, t3).unwrap();
    dom.normalize(div);
    assert_eq!(dom.children(div).collect::<Vec<_>>(), vec![t2]);
    let only_empty = dom.create_element(doc, "div").unwrap();
    let e1 = dom.create_text(doc, "");
    let e2 = dom.create_text(doc, "");
    dom.append_child(only_empty, e1).unwrap();
    dom.append_child(only_empty, e2).unwrap();
    dom.normalize(only_empty);
    assert!(!dom.has_child_nodes(only_empty));
}

// ----- Node-textContent.html / Node-nodeValue.html ----------------------------------------

#[test]
fn text_content_rules() {
    let mut dom = page("<body>");
    let doc = dom.document();
    let el_ = dom.create_element(doc, "div").unwrap();
    let c = dom.create_comment(doc, "comment");
    let pi = dom.create_processing_instruction(doc, "x", "pi").unwrap();
    let t = dom.create_text(doc, "text");
    let inner = dom.create_element(doc, "b").unwrap();
    let t2 = dom.create_text(doc, "!");
    dom.append_child(inner, t2).unwrap();
    for n in [c, pi, t, inner] {
        dom.append_child(el_, n).unwrap();
    }
    // Comments and processing instructions do not contribute.
    assert_eq!(dom.text_content(el_).as_deref(), Some("text!"));
    assert_eq!(dom.text_content(doc), None);
    let doctype = dom.create_document_type(doc, "html", "", "").unwrap();
    assert_eq!(dom.text_content(doctype), None);
    dom.set_text_content(doctype, "x");
    assert_eq!(dom.text_content(doctype), None);
    assert_eq!(dom.text_content(c).as_deref(), Some("comment"));
    dom.set_text_content(el_, "");
    assert!(!dom.has_child_nodes(el_));
    dom.set_text_content(el_, "new");
    let only = dom.first_child(el_).unwrap();
    assert_eq!(dom.node_type(only), NodeType::Text);
    let b = body(&dom);
    dom.set_text_content(doc, "ignored");
    assert!(dom.is_connected(b));
}

#[test]
fn node_value_rules() {
    let mut dom = page("<body>");
    let doc = dom.document();
    let t = dom.create_text(doc, "A");
    assert_eq!(dom.node_value(t).as_deref(), Some("A"));
    dom.set_node_value(t, "B");
    assert_eq!(dom.data(t), Some("B"));
    let e = dom.create_element(doc, "div").unwrap();
    assert_eq!(dom.node_value(e), None);
    dom.set_node_value(e, "x");
    assert!(!dom.has_child_nodes(e));
    assert_eq!(dom.node_value(doc), None);
}

// ----- Node-compareDocumentPosition.html / Node-contains.html -----------------------------

#[test]
fn compare_document_position_across_trees() {
    let mut dom = page("<body><div id=a><span id=b></span></div><p id=c></p>");
    let (a, b, c) = (by_id(&dom, "a"), by_id(&dom, "b"), by_id(&dom, "c"));
    assert_eq!(dom.compare_document_position(a, a), 0);
    assert_eq!(
        dom.compare_document_position(a, b),
        CONTAINED_BY | FOLLOWING
    );
    assert_eq!(dom.compare_document_position(b, a), CONTAINS | PRECEDING);
    assert_eq!(dom.compare_document_position(b, c), FOLLOWING);
    assert_eq!(dom.compare_document_position(c, b), PRECEDING);
    let detached = el(&mut dom, "x");
    let ab = dom.compare_document_position(a, detached);
    let ba = dom.compare_document_position(detached, a);
    for value in [ab, ba] {
        assert_eq!(
            value & (DISCONNECTED | IMPLEMENTATION_SPECIFIC),
            DISCONNECTED | IMPLEMENTATION_SPECIFIC
        );
        assert_eq!(value & (CONTAINS | CONTAINED_BY), 0);
        assert!(
            value & (PRECEDING | FOLLOWING) == PRECEDING
                || value & (PRECEDING | FOLLOWING) == FOLLOWING
        );
    }
    assert_ne!(ab & PRECEDING, ba & PRECEDING, "consistent ordering");
}

#[test]
fn contains_rules() {
    let dom = page("<body><div id=a><span id=b></span></div>");
    let (a, b) = (by_id(&dom, "a"), by_id(&dom, "b"));
    let doc = dom.document();
    assert!(dom.contains(a, Some(a)));
    assert!(dom.contains(a, Some(b)));
    assert!(dom.contains(doc, Some(b)));
    assert!(!dom.contains(b, Some(a)));
    assert!(!dom.contains(a, None));
}

// ----- Node-isEqualNode.html ----------------------------------------------------------------

#[test]
fn is_equal_node_rules() {
    let mut dom = page("");
    let doc = dom.document();
    let d1 = dom.create_document_type(doc, "a", "b", "c").unwrap();
    let d2 = dom.create_document_type(doc, "a", "b", "c").unwrap();
    let d3 = dom.create_document_type(doc, "a", "b", "x").unwrap();
    assert!(dom.is_equal_node(d1, d2));
    assert!(!dom.is_equal_node(d1, d3));
    let e1 = dom.create_element(doc, "e").unwrap();
    let e2 = dom.create_element(doc, "e").unwrap();
    dom.set_attribute(e1, "a", "1").unwrap();
    dom.set_attribute(e1, "b", "2").unwrap();
    dom.set_attribute(e2, "b", "2").unwrap();
    dom.set_attribute(e2, "a", "1").unwrap();
    assert!(dom.is_equal_node(e1, e2), "attribute order does not matter");
    let e3 = dom.create_element_ns(doc, Some(HTML_NS), "p:e").unwrap();
    assert!(!dom.is_equal_node(e1, e3));
    let t1 = dom.create_text(doc, "x");
    let c1 = dom.create_comment(doc, "x");
    assert!(!dom.is_equal_node(t1, c1));
    let child = dom.create_text(doc, "c");
    dom.append_child(e1, child).unwrap();
    assert!(!dom.is_equal_node(e1, e2));
}

// ----- Node-lookupNamespaceURI.html -------------------------------------------------------

#[test]
fn lookup_namespace_uri_and_prefix() {
    let mut dom = Dom::new();
    let doc = dom.create_document(false);
    let root = dom
        .create_element_ns(doc, Some("fooNamespace"), "prefix:elem")
        .unwrap();
    dom.append_child(doc, root).unwrap();
    dom.set_attribute_ns(root, Some(XMLNS_NS), "xmlns:bar", "barURI")
        .unwrap();
    dom.set_attribute_ns(root, Some(XMLNS_NS), "xmlns", "bazURI")
        .unwrap();
    let child = dom.create_element_ns(doc, None, "child").unwrap();
    dom.append_child(root, child).unwrap();
    assert_eq!(
        dom.lookup_namespace_uri(root, Some("prefix")).as_deref(),
        Some("fooNamespace")
    );
    assert_eq!(
        dom.lookup_namespace_uri(child, Some("bar")).as_deref(),
        Some("barURI")
    );
    assert_eq!(
        dom.lookup_namespace_uri(child, None).as_deref(),
        Some("bazURI")
    );
    assert_eq!(
        dom.lookup_namespace_uri(child, Some("xml")).as_deref(),
        Some(XML_NS)
    );
    assert_eq!(
        dom.lookup_namespace_uri(child, Some("xmlns")).as_deref(),
        Some(XMLNS_NS)
    );
    assert_eq!(dom.lookup_namespace_uri(child, Some("nope")), None);
    assert_eq!(
        dom.lookup_prefix(child, Some("barURI")).as_deref(),
        Some("bar")
    );
    assert_eq!(
        dom.lookup_prefix(root, Some("fooNamespace")).as_deref(),
        Some("prefix")
    );
    assert_eq!(dom.lookup_prefix(child, None), None);
    assert!(dom.is_default_namespace(child, Some("bazURI")));
    assert!(!dom.is_default_namespace(child, None));
    // Empty xmlns declarations reset the default namespace.
    dom.set_attribute_ns(child, Some(XMLNS_NS), "xmlns", "")
        .unwrap();
    assert_eq!(dom.lookup_namespace_uri(child, None), None);
    let frag = dom.create_document_fragment(doc);
    assert_eq!(dom.lookup_namespace_uri(frag, Some("bar")), None);
}

// ----- Document-createElement.html / Document-createElementNS.html ------------------------

#[test]
fn create_element_name_validation() {
    let mut dom = page("");
    let doc = dom.document();
    for invalid in [
        "", "1foo", "-foo", ".foo", "foo bar", "foo>", "foo/", "foo\u{0}",
    ] {
        assert_eq!(
            dom.create_element(doc, invalid),
            Err(DomError::InvalidCharacter),
            "{invalid:?}"
        );
    }
    for valid in [
        "foo",
        "f1",
        "fo-o",
        "f:oo",
        "foo:",
        "_foo",
        ":foo",
        "\u{e0}",
        "a\u{10000}",
    ] {
        assert!(dom.create_element(doc, valid).is_ok(), "{valid:?}");
    }
    let el_ = dom.create_element(doc, "FOO").unwrap();
    assert_eq!(dom.local_name(el_), Some("foo"));
    assert_eq!(dom.tag_name(el_).as_deref(), Some("FOO"));
    assert_eq!(dom.namespace_uri(el_), Some(HTML_NS));
}

#[test]
fn create_element_ns_validate_and_extract() {
    let mut dom = page("");
    let doc = dom.document();
    let cases: &[(Option<&str>, &str, Option<DomError>)] = &[
        (None, "foo", None),
        (None, "f:oo", Some(DomError::Namespace)),
        (Some(""), "f:oo", Some(DomError::Namespace)),
        (Some("urn:x"), "f:oo", None),
        (Some("urn:x"), ":foo", Some(DomError::InvalidCharacter)),
        (Some("urn:x"), "foo:", Some(DomError::InvalidCharacter)),
        (Some("urn:x"), "xml:foo", Some(DomError::Namespace)),
        (Some(XML_NS), "xml:foo", None),
        (Some("urn:x"), "xmlns", Some(DomError::Namespace)),
        (Some(XMLNS_NS), "xmlns", None),
        (Some(XMLNS_NS), "xmlns:foo", None),
        (Some(XMLNS_NS), "foo", Some(DomError::Namespace)),
        (Some("urn:x"), "a b", Some(DomError::InvalidCharacter)),
    ];
    for &(ns, name, expected) in cases {
        let result = dom.create_element_ns(doc, ns, name);
        match expected {
            None => assert!(result.is_ok(), "{ns:?} {name}: {result:?}"),
            Some(err) => assert_eq!(result, Err(err), "{ns:?} {name}"),
        }
    }
    let e = dom
        .create_element_ns(doc, Some("urn:x"), "p:local")
        .unwrap();
    assert_eq!(dom.prefix(e), Some("p"));
    assert_eq!(dom.local_name(e), Some("local"));
    assert_eq!(dom.tag_name(e).as_deref(), Some("p:local"));
}

// ----- DOMImplementation-createHTMLDocument.html --------------------------------------------

#[test]
fn create_html_document_structure() {
    let mut dom = Dom::new();
    let doc = dom.create_html_document(Some("Hi"));
    let doctype = dom.doctype(doc).unwrap();
    assert_eq!(dom.doctype_data(doctype).unwrap().name, "html");
    let html = dom.document_element(doc).unwrap();
    assert_eq!(dom.child_element_count(html), 2);
    let head = dom.head(doc).unwrap();
    assert_eq!(dom.inner_html(head), "<title>Hi</title>");
    let untitled = dom.create_html_document(None);
    let head = dom.head(untitled).unwrap();
    assert!(!dom.has_child_nodes(head));
    assert!(!dom.document_data(doc).unwrap().has_browsing_context);
}

// ----- attributes.html ----------------------------------------------------------------------

#[test]
fn attributes_case_and_order() {
    let mut dom = page("<body>");
    let e = el(&mut dom, "div");
    dom.set_attribute(e, "ALIGN", "left").unwrap();
    assert_eq!(dom.attribute_names(e), vec!["align"]);
    assert_eq!(dom.get_attribute(e, "Align").as_deref(), Some("left"));
    dom.set_attribute(e, "b", "1").unwrap();
    dom.set_attribute(e, "align", "right").unwrap();
    assert_eq!(
        dom.attribute_names(e),
        vec!["align", "b"],
        "setAttribute keeps order"
    );
    // Non-HTML elements keep case.
    let doc = dom.document();
    let svg = dom.create_element_ns(doc, Some(SVG_NS), "svg").unwrap();
    dom.set_attribute(svg, "viewBox", "0 0 1 1").unwrap();
    assert_eq!(dom.get_attribute(svg, "viewbox"), None);
    assert_eq!(
        dom.get_attribute(svg, "viewBox").as_deref(),
        Some("0 0 1 1")
    );
}

#[test]
fn remove_attribute_removes_first_matching_qualified_name() {
    let mut dom = page("<body>");
    let e = el(&mut dom, "div");
    dom.set_attribute_ns(e, Some("urn:a"), "x:attr", "1")
        .unwrap();
    dom.set_attribute_ns(e, Some("urn:b"), "x:attr", "2")
        .unwrap();
    assert_eq!(dom.get_attribute(e, "x:attr").as_deref(), Some("1"));
    assert!(dom.remove_attribute(e, "x:attr"));
    assert_eq!(dom.get_attribute(e, "x:attr").as_deref(), Some("2"));
    assert_eq!(dom.get_attribute_ns(e, Some("urn:a"), "attr"), None);
}

#[test]
fn set_attribute_ns_replaces_by_namespace_and_local_name() {
    let mut dom = page("<body>");
    let e = el(&mut dom, "div");
    dom.set_attribute_ns(e, Some("urn:a"), "x:attr", "1")
        .unwrap();
    dom.set_attribute_ns(e, Some("urn:a"), "y:attr", "2")
        .unwrap();
    assert_eq!(dom.attributes(e).len(), 1);
    assert_eq!(dom.attribute_names(e), vec!["x:attr"], "the prefix is kept");
    assert_eq!(
        dom.get_attribute_ns(e, Some("urn:a"), "attr").as_deref(),
        Some("2")
    );
    assert!(dom.has_attribute_ns(e, Some("urn:a"), "attr"));
    assert!(!dom.has_attribute_ns(e, None, "attr"));
}

#[test]
fn toggle_attribute_rules() {
    let mut dom = page("<body>");
    let e = el(&mut dom, "div");
    assert_eq!(dom.toggle_attribute(e, "HIDDEN", None), Ok(true));
    assert!(dom.has_attribute(e, "hidden"));
    assert_eq!(dom.get_attribute(e, "hidden").as_deref(), Some(""));
    assert_eq!(dom.toggle_attribute(e, "hidden", Some(true)), Ok(true));
    assert_eq!(dom.toggle_attribute(e, "hidden", None), Ok(false));
    assert_eq!(
        dom.toggle_attribute(e, "a=b", None),
        Err(DomError::InvalidCharacter)
    );
}

// ----- Element-classlist.html -------------------------------------------------------------

#[test]
fn class_list_behaviour() {
    let mut dom = page("<body>");
    let e = el(&mut dom, "div");
    assert!(dom.token_list(e, "class").is_empty());
    dom.token_list_remove(e, "class", &["a"]).unwrap();
    assert!(
        !dom.has_attribute(e, "class"),
        "remove on absent attribute does not create it"
    );
    dom.token_list_add(e, "class", &["a", "b", "a"]).unwrap();
    assert_eq!(dom.get_attribute(e, "class").as_deref(), Some("a b"));
    dom.set_attribute(e, "class", "  x\ty  x ").unwrap();
    assert_eq!(dom.token_list(e, "class"), vec!["x", "y"]);
    dom.token_list_add(e, "class", &[]).unwrap();
    assert_eq!(
        dom.get_attribute(e, "class").as_deref(),
        Some("x y"),
        "add() serializes"
    );
    assert_eq!(dom.token_list_toggle(e, "class", "x", Some(true)), Ok(true));
    assert_eq!(
        dom.token_list_toggle(e, "class", "z", Some(false)),
        Ok(false)
    );
    assert_eq!(dom.token_list_replace(e, "class", "y", "x"), Ok(true));
    assert_eq!(dom.get_attribute(e, "class").as_deref(), Some("x"));
    assert_eq!(dom.token_list_add(e, "class", &[""]), Err(DomError::Syntax));
    assert_eq!(
        dom.token_list_remove(e, "class", &["a b"]),
        Err(DomError::InvalidCharacter)
    );
    assert_eq!(
        dom.token_list_replace(e, "class", "", "a"),
        Err(DomError::Syntax)
    );
    assert_eq!(
        dom.token_list_replace(e, "class", "a", " "),
        Err(DomError::InvalidCharacter)
    );
    dom.token_list_remove(e, "class", &["x"]).unwrap();
    assert_eq!(
        dom.get_attribute(e, "class").as_deref(),
        Some(""),
        "the attribute stays"
    );
}

// ----- Element-matches.html / Element-closest.html ----------------------------------------

#[test]
fn matches_and_closest() {
    let dom = page("<body><div id=a class=x><p id=b><span id=c></span></p></div>");
    let (a, b, c) = (by_id(&dom, "a"), by_id(&dom, "b"), by_id(&dom, "c"));
    assert!(dom.matches(c, "div span").unwrap());
    assert!(dom.matches(c, ":scope").unwrap());
    assert!(!dom.matches(c, "p > p span").unwrap());
    assert_eq!(dom.matches(c, ""), Err(DomError::Syntax));
    assert_eq!(dom.matches(c, ":not-a-pseudo-class"), Err(DomError::Syntax));
    assert_eq!(dom.matches(c, "div,"), Err(DomError::Syntax));
    assert_eq!(dom.closest(c, ".x").unwrap(), Some(a));
    assert_eq!(dom.closest(c, "p").unwrap(), Some(b));
    assert_eq!(dom.closest(c, "span").unwrap(), Some(c));
    assert_eq!(dom.closest(c, "article").unwrap(), None);
    assert_eq!(dom.closest(c, ":scope > span").unwrap(), None);
    assert_eq!(dom.closest(c, "div:has(span)").unwrap(), Some(a));
}

#[test]
fn query_selector_scoping() {
    let dom = page("<body><div id=a><div id=b><p id=c></p></div></div>");
    let (a, b, c) = (by_id(&dom, "a"), by_id(&dom, "b"), by_id(&dom, "c"));
    // Selectors match against the whole tree, not just the subtree.
    assert_eq!(dom.query_selector(b, "div p").unwrap(), Some(c));
    assert_eq!(dom.query_selector(b, "body div p").unwrap(), Some(c));
    assert_eq!(dom.query_selector_all(a, ":scope > div").unwrap(), vec![b]);
    assert_eq!(dom.query_selector_all(a, ":scope div").unwrap(), vec![b]);
    assert!(
        dom.query_selector(a, "#a").unwrap().is_none(),
        "the root itself is excluded"
    );
}

// ----- Document-getElementById.html -------------------------------------------------------

#[test]
fn get_element_by_id_behaviour() {
    let mut dom = page("<body><div id=x></div><div id=x></div>");
    let doc = dom.document();
    let first = dom.query_selector(doc, "div").unwrap().unwrap();
    assert_eq!(dom.get_element_by_id(doc, "x"), Some(first));
    assert_eq!(dom.get_element_by_id(doc, ""), None);
    let b = body(&dom);
    let fresh = el(&mut dom, "span");
    dom.set_attribute(fresh, "id", "x").unwrap();
    assert_eq!(
        dom.get_element_by_id(doc, "x"),
        Some(first),
        "detached elements are not found"
    );
    dom.insert_before(b, fresh, Some(first)).unwrap();
    assert_eq!(
        dom.get_element_by_id(doc, "x"),
        Some(fresh),
        "tree order wins"
    );
    dom.set_attribute(fresh, "id", "y").unwrap();
    assert_eq!(dom.get_element_by_id(doc, "x"), Some(first));
    assert_eq!(dom.get_element_by_id(doc, "y"), Some(fresh));
    dom.remove_attribute(fresh, "id");
    assert_eq!(dom.get_element_by_id(doc, "y"), None);
    // Elements in an inserted subtree are found.
    let wrapper = el(&mut dom, "div");
    let inner = el(&mut dom, "i");
    dom.set_attribute(inner, "id", "deep").unwrap();
    dom.append_child(wrapper, inner).unwrap();
    dom.append_child(b, wrapper).unwrap();
    assert_eq!(dom.get_element_by_id(doc, "deep"), Some(inner));
    // Case-sensitive.
    assert_eq!(dom.get_element_by_id(doc, "DEEP"), None);
}

// ----- getElementsByClassName-*.html --------------------------------------------------------

#[test]
fn get_elements_by_class_name_is_live() {
    let mut dom = page("<body><p class='a b'></p><p class='b'></p>");
    let doc = dom.document();
    let mut collection = LiveCollection::new(doc, CollectionFilter::ClassNames(vec!["b".into()]));
    assert_eq!(collection.len(&dom), 2);
    let p = dom.query_selector(doc, "p").unwrap().unwrap();
    dom.set_attribute(p, "class", "a").unwrap();
    assert_eq!(collection.len(&dom), 1);
    assert_eq!(dom.get_elements_by_class_name(doc, "a  b"), Vec::new());
    assert_eq!(dom.get_elements_by_class_name(doc, "a"), vec![p]);
    // Quirks mode matches ASCII case-insensitively.
    let quirky = page("<p class=Foo>");
    let doc = quirky.document();
    assert_eq!(quirky.get_elements_by_class_name(doc, "foo").len(), 1);
    let standards = page("<!DOCTYPE html><p class=Foo>");
    let doc = standards.document();
    assert_eq!(standards.get_elements_by_class_name(doc, "foo").len(), 0);
}

#[test]
fn get_elements_by_tag_name_html_and_foreign() {
    let dom = page("<body><DIV></DIV><svg><foreignObject></foreignObject></svg>");
    let doc = dom.document();
    assert_eq!(dom.get_elements_by_tag_name(doc, "DIV").len(), 1);
    assert_eq!(dom.get_elements_by_tag_name(doc, "foreignObject").len(), 1);
    assert_eq!(dom.get_elements_by_tag_name(doc, "foreignobject").len(), 0);
    assert_eq!(
        dom.get_elements_by_tag_name_ns(doc, Some(SVG_NS), "*")
            .len(),
        2
    );
    assert_eq!(
        dom.get_elements_by_tag_name_ns(doc, Some("*"), "svg").len(),
        1
    );
}

// ----- CharacterData-*.html / Text-splitText.html -----------------------------------------

#[test]
fn character_data_methods() {
    let mut dom = page("");
    let t = text(&mut dom, "test");
    assert_eq!(dom.substring_data(t, 5, 0), Err(DomError::IndexSize));
    assert_eq!(dom.substring_data(t, 4, 0).unwrap(), "");
    assert_eq!(dom.substring_data(t, 1, usize::MAX).unwrap(), "est");
    dom.append_data(t, "ing");
    assert_eq!(dom.data(t), Some("testing"));
    dom.insert_data(t, 0, "X").unwrap();
    assert_eq!(dom.insert_data(t, 99, "X"), Err(DomError::IndexSize));
    dom.delete_data(t, 1, 4).unwrap();
    assert_eq!(dom.data(t), Some("Xing"));
    dom.delete_data(t, 2, usize::MAX).unwrap();
    assert_eq!(dom.data(t), Some("Xi"));
    dom.replace_data(t, 1, 1, "yz").unwrap();
    assert_eq!(dom.data(t), Some("Xyz"));
    // UTF-16 offsets: an astral character counts twice.
    let astral = text(&mut dom, "a\u{1F320}b");
    assert_eq!(dom.length(astral), 4);
    assert_eq!(dom.substring_data(astral, 3, 1).unwrap(), "b");
    assert_eq!(dom.substring_data(astral, 1, 2).unwrap(), "\u{1F320}");
}

#[test]
fn split_text_behaviour() {
    let mut dom = page("<body><p id=p>abcdef</p>");
    let p = by_id(&dom, "p");
    let t = dom.first_child(p).unwrap();
    assert_eq!(dom.split_text(t, 7), Err(DomError::IndexSize));
    let tail = dom.split_text(t, 3).unwrap();
    assert_eq!(dom.data(t), Some("abc"));
    assert_eq!(dom.data(tail), Some("def"));
    assert_eq!(dom.parent(tail), Some(p));
    let end = dom.split_text(tail, 3).unwrap();
    assert_eq!(dom.data(end), Some(""));
    let lone = text(&mut dom, "xy");
    let rest = dom.split_text(lone, 1).unwrap();
    assert_eq!(dom.parent(rest), None);
    let comment = dom.create_comment(dom.document(), "c");
    assert_eq!(dom.split_text(comment, 0), Err(DomError::InvalidNodeType));
}

// ----- ChildNode-*.html / ParentNode-*.html -----------------------------------------------

#[test]
fn child_node_before_after_with_context_in_arguments() {
    let mut dom = page("<body>");
    let b = body(&dom);
    let parent = el(&mut dom, "div");
    dom.append_child(b, parent).unwrap();
    let (x, child, y) = (el(&mut dom, "x"), el(&mut dom, "c"), el(&mut dom, "y"));
    for n in [x, child, y] {
        dom.append_child(parent, n).unwrap();
    }
    // before() with the context node itself among the arguments.
    dom.before(child, &[NodeOrText::Node(child), NodeOrText::Text("t")])
        .unwrap();
    assert_eq!(dom.inner_html(parent), "<x></x><c></c>t<y></y>");
    // after() with a following sibling among the arguments.
    dom.after(x, &[NodeOrText::Node(y), NodeOrText::Node(x)])
        .unwrap();
    assert_eq!(dom.inner_html(parent), "<y></y><x></x><c></c>t");
    // Without a parent nothing happens.
    let lone = el(&mut dom, "z");
    dom.before(lone, &[NodeOrText::Text("a")]).unwrap();
    dom.after(lone, &[NodeOrText::Text("a")]).unwrap();
    dom.replace_with(lone, &[NodeOrText::Text("a")]).unwrap();
    // replaceWith with itself keeps it.
    dom.replace_with(child, &[NodeOrText::Node(child)]).unwrap();
    assert_eq!(dom.parent(child), Some(parent));
    dom.replace_with(child, &[NodeOrText::Text("1"), NodeOrText::Text("2")])
        .unwrap();
    assert_eq!(dom.inner_html(parent), "<y></y><x></x>12t");
}

#[test]
fn parent_node_append_prepend_replace_children() {
    let mut dom = page("<body>");
    let p = el(&mut dom, "div");
    dom.append(p, &[NodeOrText::Text("b")]).unwrap();
    dom.prepend(p, &[NodeOrText::Text("a")]).unwrap();
    assert_eq!(dom.text_content(p).as_deref(), Some("ab"));
    let doc = dom.document();
    assert_eq!(
        dom.append(p, &[NodeOrText::Node(doc)]),
        Err(DomError::HierarchyRequest)
    );
    let x = el(&mut dom, "x");
    dom.replace_children(p, &[NodeOrText::Node(x)]).unwrap();
    assert_eq!(dom.children(p).collect::<Vec<_>>(), vec![x]);
    dom.replace_children(p, &[]).unwrap();
    assert!(!dom.has_child_nodes(p));
    // replaceChildren validates before removing anything.
    let y = el(&mut dom, "y");
    dom.append_child(p, y).unwrap();
    assert_eq!(
        dom.replace_children(p, &[NodeOrText::Node(p)]),
        Err(DomError::HierarchyRequest)
    );
    assert_eq!(dom.children(p).collect::<Vec<_>>(), vec![y]);
    // Strings on a document are refused (Text into Document).
    assert_eq!(
        dom.prepend(doc, &[NodeOrText::Text("x")]),
        Err(DomError::HierarchyRequest)
    );
}

// ----- MutationObserver-*.html ------------------------------------------------------------

fn observe(dom: &mut Dom, target: bmux_dom::NodeId, init: ObserverInit) -> bmux_dom::ObserverId {
    let mo = dom.create_mutation_observer();
    dom.observe(mo, target, &init).unwrap();
    mo
}

#[test]
fn mutation_observer_child_list_records() {
    let mut dom = page("<body><div id=n><span id=a></span><span id=b></span></div>");
    let n = by_id(&dom, "n");
    let (a, b) = (by_id(&dom, "a"), by_id(&dom, "b"));
    let mo = observe(
        &mut dom,
        n,
        ObserverInit {
            child_list: true,
            ..ObserverInit::default()
        },
    );
    dom.set_text_content(n, "text");
    let records = dom.take_records(mo);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, MutationType::ChildList);
    assert_eq!(records[0].removed_nodes, vec![a, b]);
    assert_eq!(records[0].added_nodes.len(), 1);
    assert_eq!(records[0].previous_sibling, None);
    assert_eq!(records[0].next_sibling, None);
    // appendChild of a fragment: one record on the fragment (observed? no) and one on n.
    let doc = dom.document();
    let frag = dom.create_document_fragment(doc);
    let (x, y) = (el(&mut dom, "x"), el(&mut dom, "y"));
    dom.append_child(frag, x).unwrap();
    dom.append_child(frag, y).unwrap();
    let t = dom.first_child(n).unwrap();
    dom.append_child(n, frag).unwrap();
    let records = dom.take_records(mo);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].added_nodes, vec![x, y]);
    assert_eq!(records[0].previous_sibling, Some(t));
    // Moving a child within the same parent: a removal then an addition.
    dom.insert_before(n, y, Some(t)).unwrap();
    let records = dom.take_records(mo);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].removed_nodes, vec![y]);
    assert_eq!(records[1].added_nodes, vec![y]);
    assert_eq!(records[1].next_sibling, Some(t));
}

#[test]
fn mutation_observer_attributes_and_old_values() {
    let mut dom = page("<body><div id=n class=a></div>");
    let n = by_id(&dom, "n");
    let mo = observe(
        &mut dom,
        n,
        ObserverInit {
            attributes: Some(true),
            attribute_old_value: Some(true),
            ..ObserverInit::default()
        },
    );
    dom.set_attribute(n, "class", "b").unwrap();
    dom.set_attribute_ns(n, Some("urn:x"), "p:z", "1").unwrap();
    dom.remove_attribute(n, "class");
    dom.token_list_add(n, "class", &["c"]).unwrap();
    let records = dom.take_records(mo);
    assert_eq!(records.len(), 4);
    assert_eq!(records[0].attribute_name.as_deref(), Some("class"));
    assert_eq!(records[0].old_value.as_deref(), Some("a"));
    assert_eq!(records[1].attribute_namespace.as_deref(), Some("urn:x"));
    assert_eq!(records[1].attribute_name.as_deref(), Some("z"));
    assert_eq!(records[1].old_value, None);
    assert_eq!(records[2].old_value.as_deref(), Some("b"));
    assert_eq!(records[3].old_value, None);
}

#[test]
fn mutation_observer_character_data_subtree() {
    let mut dom = page("<body><div id=n><p>text</p></div>");
    let n = by_id(&dom, "n");
    let mo = observe(
        &mut dom,
        n,
        ObserverInit {
            character_data_old_value: Some(true),
            subtree: true,
            ..ObserverInit::default()
        },
    );
    let p = dom.first_child(n).unwrap();
    let t = dom.first_child(p).unwrap();
    dom.append_data(t, "!");
    dom.replace_data(t, 0, 1, "T").unwrap();
    let records = dom.take_records(mo);
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|r| r.kind == MutationType::CharacterData && r.target == t)
    );
    assert_eq!(records[0].old_value.as_deref(), Some("text"));
    assert_eq!(records[1].old_value.as_deref(), Some("text!"));
}

#[test]
fn mutation_observer_reobserve_replaces_options_and_multiple_observers() {
    let mut dom = page("<body><div id=n></div>");
    let n = by_id(&dom, "n");
    let mo = observe(
        &mut dom,
        n,
        ObserverInit {
            attributes: Some(true),
            ..ObserverInit::default()
        },
    );
    dom.observe(
        mo,
        n,
        &ObserverInit {
            child_list: true,
            ..ObserverInit::default()
        },
    )
    .unwrap();
    dom.set_attribute(n, "x", "1").unwrap();
    assert!(dom.take_records(mo).is_empty(), "options were replaced");
    let mo2 = observe(
        &mut dom,
        n,
        ObserverInit {
            attributes: Some(true),
            attribute_old_value: Some(true),
            ..ObserverInit::default()
        },
    );
    dom.set_attribute(n, "x", "2").unwrap();
    assert_eq!(dom.take_records(mo2)[0].old_value.as_deref(), Some("1"));
    assert!(dom.take_records(mo).is_empty());
    let notification = dom.notify_mutation_observers();
    assert!(notification.callbacks.is_empty());
}

#[test]
fn mutation_observer_inner_outer_transient() {
    // MutationObserver-inner-outer.html: a removed subtree keeps reporting until the next
    // notification.
    let mut dom = page("<body><div id=n><p id=p><span id=s></span></p></div>");
    let (n, p, s) = (by_id(&dom, "n"), by_id(&dom, "p"), by_id(&dom, "s"));
    let mo = observe(
        &mut dom,
        n,
        ObserverInit {
            child_list: true,
            subtree: true,
            ..ObserverInit::default()
        },
    );
    dom.remove(p);
    dom.remove(s);
    let notification = dom.notify_mutation_observers();
    let records = &notification.callbacks[0].1;
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].target, p);
    let x = el(&mut dom, "x");
    dom.append_child(p, x).unwrap();
    assert!(dom.take_records(mo).is_empty());
}
