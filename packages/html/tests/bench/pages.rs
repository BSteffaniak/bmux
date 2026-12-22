//! Pages and helpers the layout benchmarks share (`bench_pages`, `bench_layout`).

use bmux_html::models::{PagePolicy, ScriptPolicy};
use bmux_html::{Document, HtmlEngine};

/// A saved copy of <https://bmux.dev/docs>.
pub const DOCS: &str = include_str!("../fixtures/bmuxdev/docs.html");

/// Scripts off: the benchmarks measure layout and paint.
pub fn policy() -> PagePolicy {
    PagePolicy {
        script: ScriptPolicy::Off,
        ..PagePolicy::default()
    }
}

/// The bmux.dev docs layout (a full-height flex column with a scrolling sidebar and
/// content column) with `sections` content sections.
pub fn synthetic_docs(sections: usize) -> String {
    let mut html = String::from(
        r#"<!DOCTYPE html><html style="height:100%"><head><title>Docs</title></head>
<body style="height:100%;overflow:auto;margin:0">
<div style="display:flex;flex-direction:column;overflow-y:auto;width:100%;height:100%">
<header style="display:flex;padding:12px;gap:8px"><a href="/">bmux</a><a href="/docs">Docs</a></header>
<main style="display:flex;min-height:0;flex-grow:1">
<aside style="overflow-y:auto;width:200px;min-width:200px">"#,
    );
    for index in 0..sections / 4 {
        html.push_str(&format!(
            "<a href=\"/docs/{index}\" style=\"display:block;padding:4px\">Page {index}</a>"
        ));
    }
    html.push_str(
        r#"</aside><div style="overflow-y:auto;min-height:0;flex-grow:1;padding:24px"><div id="docs-body">"#,
    );
    for index in 0..sections {
        html.push_str(&format!(
            "<h2 id=\"s{index}\">Section {index}</h2>\
             <div style=\"margin-bottom:16px\">Paragraph {index} with <a href=\"#s{index}\">a link</a>, \
             <code>inline code</code> and <strong>some strong text</strong> that wraps over \
             several lines at narrow widths because it keeps going for a while.</div>\
             <div style=\"display:grid;grid-template-columns:auto 1fr;gap:8px\">\
             <span>Key {index}</span><span>Value {index}</span></div>\
             <ul><li>One</li><li>Two <em>three</em></li></ul>"
        ));
    }
    html.push_str("</div></div></main></div></body></html>");
    html
}

pub fn load(source: &str) -> Document {
    HtmlEngine::native()
        .load(source, None, policy())
        .expect("load")
}

/// [`root_scrolled`] with each section in a `content-visibility: auto` element.
pub fn content_visible(sections: usize) -> String {
    root_scrolled(sections)
        .replace(
            "<h2 ",
            "<section style=\"content-visibility:auto;contain-intrinsic-size:auto 12em\"><h2 ",
        )
        .replace("</ul>", "</ul></section>")
}

/// The synthetic docs page's sections in a page the root scrolls.
pub fn root_scrolled(sections: usize) -> String {
    let mut html = String::from("<!DOCTYPE html><html><head><title>Long</title></head><body>");
    for index in 0..sections {
        html.push_str(&format!(
            "<h2 id=\"s{index}\">Section {index}</h2>\
             <div style=\"margin-bottom:16px\">Paragraph {index} with <a href=\"#s{index}\">a link</a>, \
             <code>inline code</code> and <strong>some strong text</strong> that wraps over \
             several lines at narrow widths because it keeps going for a while.</div>\
             <div style=\"display:grid;grid-template-columns:auto 1fr;gap:8px\">\
             <span>Key {index}</span><span>Value {index}</span></div>\
             <ul><li>One</li><li>Two <em>three</em></li></ul>"
        ));
    }
    html.push_str("</body></html>");
    html
}
