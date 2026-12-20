//! The `Dom` seam of the native backend (`bmux_dom` behind `bmux_html`).

#![cfg(feature = "native")]

use bmux_html::models::{NodeId, PagePolicy};
use bmux_html::{HtmlEngine, NodeKind, Page, SVG_NAMESPACE};

fn with_page<R: Send + 'static>(
    source: &str,
    job: impl FnOnce(&mut dyn Page) -> R + Send + 'static,
) -> R {
    let document = HtmlEngine::native()
        .load(source, None, PagePolicy::default())
        .unwrap();
    document
        .with_page(move |hosted| job(&mut *hosted.page.borrow_mut()))
        .unwrap()
}

#[test]
fn reads_a_parsed_page() {
    with_page(
        "<!DOCTYPE html><title>T</title><p id=a class=x>Hello <b>you</b></p>",
        |page| {
            let doc = page.document();
            assert_eq!(page.kind(doc), Some(NodeKind::Document));
            let p = page.element_by_id("a").unwrap();
            assert_eq!(page.tag_name(p).as_deref(), Some("p"));
            assert_eq!(page.attribute(p, "class").as_deref(), Some("x"));
            assert_eq!(page.attribute_names(p), vec!["id", "class"]);
            assert_eq!(page.text_content(p), "Hello you");
            assert_eq!(page.query_selector_all("p > b").unwrap().len(), 1);
            assert!(page.query_selector_all("p >").is_err());
            assert!(page.matches(p, "#a.x").unwrap());
            assert!(page.is_connected(p));
            assert_eq!(page.children(p).len(), 2);
            let text = page.children(p)[0];
            assert_eq!(page.kind(text), Some(NodeKind::Text));
            assert_eq!(page.parent(text), Some(p));
        },
    );
}

#[test]
fn mutates_through_the_seam() {
    with_page("<body><div id=root></div></body>", |page| {
        let root = page.element_by_id("root").unwrap();
        let span = page.create_element("SPAN");
        let text = page.create_text("hi");
        page.insert_before(span, text, None).unwrap();
        page.insert_before(root, span, None).unwrap();
        assert_eq!(page.tag_name(span).as_deref(), Some("span"));
        assert!(page.is_connected(span));
        page.set_attribute(span, "data-x", "1").unwrap();
        assert_eq!(page.query_selector_all("[data-x]").unwrap(), vec![span]);
        page.remove_attribute(span, "data-x").unwrap();
        page.set_text_content(span, "bye").unwrap();
        assert_eq!(page.text_content(root), "bye");
        page.set_inner_html(root, "<i>1</i><i>2</i>").unwrap();
        assert_eq!(page.query_selector_all_in(root, "i").unwrap().len(), 2);
        assert!(!page.is_connected(span));
        // Released detached nodes are freed and their ids never come back.
        page.release(span);
        assert_eq!(page.kind(span), None);
        let fresh = page.create_element("p");
        assert_ne!(fresh, span);
        assert!(page.insert_before(root, fresh, Some(span)).is_err());
        let svg = page.create_element_ns(SVG_NAMESPACE, "circle");
        assert_eq!(page.namespace(svg).as_deref(), Some(SVG_NAMESPACE));
        let comment = page.create_comment("c");
        assert_eq!(page.kind(comment), Some(NodeKind::Comment));
        assert_eq!(page.kind(NodeId(u64::MAX)), None);
        page.remove(root).unwrap();
        assert!(!page.is_connected(root));
    });
}

#[test]
fn utf8_sources_parse_as_utf8() {
    let text = with_page("<p id=a>café 中文 👍🏽</p>", |page| {
        let p = page.element_by_id("a").unwrap();
        page.text_content(p)
    });
    assert_eq!(text, "café 中文 👍🏽");
}
