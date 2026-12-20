//! Inline SVG from a `bmux_dom` document renders like the same markup parsed standalone.

use bmux_dom::Dom;
use bmux_html_parser::ParseOpts;
use bmux_svg::{Options, Pixmap, Transform, Tree, render};

#[test]
fn inline_svg_from_dom_matches_standalone() {
    let markup = r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 10 10"><style>.a { fill: #00f }</style><rect class="a" width="5" height="10"/><use href="#r" x="5"/><defs><rect id="r" width="5" height="10" fill="red"/></defs></svg>"##;
    let html = format!("<!doctype html><body>{markup}</body>");
    let dom = Dom::parse_html(html.as_bytes(), ParseOpts::default());
    let svg = dom.query_selector(dom.document(), "svg").unwrap().unwrap();
    let options = Options::default();
    let from_dom = Tree::from_dom(&dom, svg, &options).unwrap();
    let standalone = Tree::from_str(markup, &options).unwrap();
    assert_eq!(from_dom.size(), standalone.size());
    let mut a = Pixmap::new(20, 20);
    let mut b = Pixmap::new(20, 20);
    render(&from_dom, Transform::IDENTITY, &mut a);
    render(&standalone, Transform::IDENTITY, &mut b);
    assert_eq!(a, b);
    assert_eq!(a.pixel(2, 10), [0, 0, 255, 255]);
    assert_eq!(a.pixel(15, 10), [255, 0, 0, 255]);
}
