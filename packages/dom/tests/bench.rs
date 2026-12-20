//! Throughput of building, querying, mutating and serializing a large document.
//!
//! `cargo test --release -p bmux_dom --test bench -- --ignored --nocapture`

use std::fmt::Write as _;
use std::time::Instant;

use bmux_dom::{ConservativeHints, Dom};
use bmux_html_parser::ParseOpts;

fn document(bytes: usize) -> String {
    let mut html = String::from("<!DOCTYPE html><html><head><title>Bench</title></head><body>");
    let mut i = 0;
    while html.len() < bytes {
        let _ = write!(
            html,
            "<article class=\"post p{}\" id=\"a{i}\"><h2>Title {i}</h2><p>Some <b>bold</b> and \
             <a href=\"/x/{i}\">a link</a> &amp; text.</p><ul><li>one<li>two<li>three</ul>\
             <table><tr><td>1<td>2</table></article>",
            i % 7
        );
        i += 1;
    }
    html.push_str("</body></html>");
    html
}

#[test]
#[ignore = "benchmark"]
fn bench_build_query_mutate_serialize() {
    let html = document(8 << 20);
    let mb = html.len() as f64 / f64::from(1 << 20);
    let start = Instant::now();
    let reference = bmux_html_parser::parse_document(
        bmux_html_parser::Dom::new(),
        html.as_bytes(),
        ParseOpts::default(),
    );
    let secs = start.elapsed().as_secs_f64();
    println!(
        "reference: the parser's own arena: {mb:.1} MiB in {secs:.3}s ({:.1} MiB/s), {} nodes",
        mb / secs,
        reference.len()
    );
    drop(reference);
    let start = Instant::now();
    let mut dom = Dom::parse_html(html.as_bytes(), ParseOpts::default());
    let parse = start.elapsed().as_secs_f64();
    println!(
        "parse into bmux_dom: {mb:.1} MiB in {parse:.3}s ({:.1} MiB/s), {} nodes",
        mb / parse,
        dom.live_nodes()
    );
    let doc = dom.document();
    let start = Instant::now();
    let found = dom
        .query_selector_all(doc, "article.p3 > p a[href]")
        .unwrap();
    println!(
        "querySelectorAll: {} matches in {:.3}s",
        found.len(),
        start.elapsed().as_secs_f64()
    );
    let start = Instant::now();
    let mut hits = 0;
    for i in (0..20_000).step_by(7) {
        hits += usize::from(dom.get_element_by_id(doc, &format!("a{i}")).is_some());
    }
    println!(
        "getElementById x{hits}: {:.4}s",
        start.elapsed().as_secs_f64()
    );
    let start = Instant::now();
    for &a in found.iter().take(5_000) {
        dom.set_attribute(a, "class", "visited").unwrap();
        dom.set_text_content(a, "changed");
    }
    let hints = dom.flush_invalidations(&ConservativeHints);
    println!(
        "5000 attribute + text mutations and invalidation flush ({} hints): {:.3}s",
        hints.len(),
        start.elapsed().as_secs_f64()
    );
    let start = Instant::now();
    let out = dom.inner_html(doc);
    let secs = start.elapsed().as_secs_f64();
    println!(
        "serialize: {:.1} MiB in {secs:.3}s ({:.1} MiB/s)",
        out.len() as f64 / f64::from(1 << 20),
        out.len() as f64 / f64::from(1 << 20) / secs
    );
    let body = dom.body(doc).unwrap();
    let start = Instant::now();
    dom.set_text_content(body, "");
    println!("clear body: {:.3}s", start.elapsed().as_secs_f64());
}
