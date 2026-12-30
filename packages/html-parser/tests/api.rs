//! Behaviour of the public API: streaming, encodings, script pauses, fragments and
//! serialization.

use bmux_html_parser::encoding::{Confidence, Encoding};
use bmux_html_parser::serialize::{SerializeOpts, serialize_children, serialize_node_outer};
use bmux_html_parser::{
    Dom, MAX_DEPTH, NodeData, ParseOpts, ParseStatus, Parser, QualName, QuirksMode, TokenizerOpts,
    TreeBuilderOpts, parse_document, parse_document_str, parse_fragment,
};

fn inner(dom: &Dom) -> String {
    serialize_children(dom, dom.root(), SerializeOpts::default())
}

fn finish(parser: &mut Parser<Dom>, mut status: ParseStatus<bmux_html_parser::NodeId>) {
    loop {
        status = match status {
            ParseStatus::Script(_) => parser.resume(),
            ParseStatus::NeedInput => parser.finish(),
            ParseStatus::Done => return,
        };
    }
}

const PAGE: &str = "<!DOCTYPE html><html lang=en><head><meta charset=utf-8><title>T &amp; t</title>\
<style>p > a { color: red }</style></head><body><h1 id=top>Caf\u{e9} \u{1F600}</h1>\
<table><tr><td>1<td>2</table><p>One<p>Two <b>bold <i>both</b> italic</i>\
<svg viewbox='0 0 1 1'><foreignObject><div>x</div></foreignObject></svg>\
<math><mi>x</mi></math><template><tr><td>t</template><!-- c --><textarea>\nraw</textarea>";

#[test]
fn byte_at_a_time_matches_whole_document() {
    let whole = parse_document(Dom::new(), PAGE.as_bytes(), ParseOpts::default());
    let mut parser = Parser::new(Dom::new(), ParseOpts::default());
    let mut status = ParseStatus::NeedInput;
    for byte in PAGE.as_bytes() {
        status = parser.feed(std::slice::from_ref(byte));
    }
    finish(&mut parser, status);
    assert_eq!(parser.encoding(), Encoding::Utf8);
    let pieces = parser.into_sink();
    assert_eq!(
        whole.test_dump(whole.root()),
        pieces.test_dump(pieces.root())
    );
    assert!(inner(&whole).contains("Caf\u{e9} \u{1F600}"));
}

#[test]
fn utf16_with_bom() {
    let mut bytes = vec![0xFF, 0xFE];
    for unit in "<p>\u{3053}\u{1F600}</p>".encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let mut parser = Parser::new(Dom::new(), ParseOpts::default());
    let status = parser.feed(&bytes);
    finish(&mut parser, status);
    assert_eq!(parser.encoding(), Encoding::Utf16le);
    assert_eq!(parser.confidence(), Confidence::Certain);
    assert!(inner(&parser.into_sink()).contains("<p>\u{3053}\u{1F600}</p>"));
}

#[test]
fn prescan_and_transport_encodings() {
    let doc = b"<meta charset=iso-8859-2><p>\xA1</p>";
    let dom = parse_document(Dom::new(), doc, ParseOpts::default());
    assert!(inner(&dom).contains("<p>\u{104}</p>"));
    let opts = ParseOpts {
        transport_encoding: Some(Encoding::Windows1252),
        ..ParseOpts::default()
    };
    let dom = parse_document(Dom::new(), doc, opts);
    assert!(inner(&dom).contains("<p>\u{A1}</p>"));
}

#[test]
fn late_meta_switches_decoder_when_only_ascii_was_seen() {
    let mut doc = format!("<!-- {} -->", "x".repeat(2000)).into_bytes();
    doc.extend_from_slice(b"<meta charset=koi8-r><p>\xC1</p>");
    let mut parser = Parser::new(Dom::new(), ParseOpts::default());
    let status = parser.feed(&doc);
    finish(&mut parser, status);
    assert_eq!(parser.encoding(), Encoding::Koi8R);
    assert_eq!(parser.reparse_required(), None);
    assert!(inner(&parser.into_sink()).contains("<p>\u{430}</p>"));

    // Non-ASCII already decoded: the document has to be reparsed.
    let mut doc = format!("<!-- \u{e9} {} -->", "x".repeat(2000)).into_bytes();
    doc.extend_from_slice(b"<meta charset=koi8-r>");
    let mut parser = Parser::new(Dom::new(), ParseOpts::default());
    let status = parser.feed(&doc);
    finish(&mut parser, status);
    assert_eq!(parser.reparse_required(), Some(Encoding::Koi8R));
}

#[test]
fn script_pause_and_document_write() {
    let opts = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: true,
            ..TreeBuilderOpts::default()
        },
        ..ParseOpts::default()
    };
    let mut parser = Parser::new(Dom::new(), opts);
    let status = parser.feed_str("<body><script>document.write('<b>hi</b>')</script>after");
    let ParseStatus::Script(script) = status else {
        panic!("expected a script pause, got {status:?}");
    };
    assert!(matches!(
        &parser.sink().node(script).data,
        NodeData::Element { name, .. } if name.is_html("script")
    ));
    parser.document_write("<b>hi</b>");
    let status = parser.resume();
    finish(&mut parser, status);
    let html = inner(&parser.into_sink());
    assert!(
        html.ends_with("document.write('<b>hi</b>')</script><b>hi</b>after</body></html>"),
        "{html}"
    );
}

#[test]
fn noscript_depends_on_scripting() {
    let off = parse_document_str(
        Dom::new(),
        "<body><noscript><p>x</p></noscript>",
        ParseOpts::default(),
    );
    assert!(inner(&off).contains("<noscript><p>x</p></noscript>"));
    let opts = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: true,
            ..TreeBuilderOpts::default()
        },
        ..ParseOpts::default()
    };
    let on = parse_document_str(Dom::new(), "<noscript><p>x</p></noscript>", opts);
    let text = serialize_children(
        &on,
        on.root(),
        SerializeOpts {
            scripting_enabled: true,
        },
    );
    assert!(text.contains("<noscript><p>x</p></noscript>"), "{text}");
    assert!(on.test_dump(on.root()).contains("\"<p>x</p>\""));
}

#[test]
fn fragments_and_inner_html() {
    let (dom, root) = parse_fragment(
        Dom::new(),
        &QualName::html("tr"),
        &[],
        "<td>a<td>b</table>c",
        ParseOpts::default(),
    );
    assert_eq!(
        serialize_children(&dom, root, SerializeOpts::default()),
        "<td>a</td><td>bc</td>"
    );
    let (dom, root) = parse_fragment(
        Dom::new(),
        &QualName::html("textarea"),
        &[],
        "<b>&amp;</b>",
        ParseOpts::default(),
    );
    assert_eq!(
        serialize_children(&dom, root, SerializeOpts::default()),
        "&lt;b&gt;&amp;&lt;/b&gt;"
    );
}

#[test]
fn serialization_escapes_and_void_elements() {
    let dom = parse_document_str(
        Dom::new(),
        "<p title='a\"b<c&amp;\u{a0}'>x &lt; y\u{a0}</p><br><img src=a><script>a<b && c</script>\
         <template><i>t</i></template><svg><path xlink:href=#a /></svg><?pi data?>",
        ParseOpts::default(),
    );
    let html = inner(&dom);
    assert!(
        html.contains("<p title=\"a&quot;b&lt;c&amp;&nbsp;\">x &lt; y&nbsp;</p>"),
        "{html}"
    );
    assert!(html.contains("<br><img src=\"a\">"), "{html}");
    assert!(html.contains("<script>a<b && c</script>"), "{html}");
    assert!(html.contains("<template><i>t</i></template>"), "{html}");
    assert!(html.contains("<path xlink:href=\"#a\"></path>"), "{html}");
    assert!(html.contains("<?pi data?>"), "{html}");
    let body = dom.children(dom.root()).last().unwrap();
    assert!(serialize_node_outer(&dom, body, SerializeOpts::default()).starts_with("<html>"));
}

#[test]
fn round_trip_is_stable() {
    let first = parse_document_str(Dom::new(), PAGE, ParseOpts::default());
    let once = inner(&first);
    let second = parse_document_str(Dom::new(), &once, ParseOpts::default());
    assert_eq!(once, inner(&second));
}

#[test]
fn quirks_modes() {
    let quirks = parse_document_str(Dom::new(), "<p>x", ParseOpts::default());
    assert_eq!(quirks.quirks_mode, QuirksMode::Quirks);
    let limited = parse_document_str(
        Dom::new(),
        "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\" \"x\">",
        ParseOpts::default(),
    );
    assert_eq!(limited.quirks_mode, QuirksMode::LimitedQuirks);
    let standards = parse_document_str(Dom::new(), "<!doctype html>", ParseOpts::default());
    assert_eq!(standards.quirks_mode, QuirksMode::NoQuirks);
}

#[test]
fn parse_errors_carry_positions() {
    let opts = ParseOpts {
        tokenizer: TokenizerOpts {
            exact_errors: true,
            ..TokenizerOpts::default()
        },
        ..ParseOpts::default()
    };
    let dom = parse_document_str(
        Dom::new().collect_errors(true),
        "<!doctype html>\n<p a=1 a=2>&notit;",
        opts,
    );
    let codes: Vec<String> = dom
        .errors
        .iter()
        .map(|e| format!("{}@{}", e.code, e.position))
        .collect();
    assert!(
        codes.contains(&"duplicate-attribute@2:9".to_string()),
        "{codes:?}"
    );
    assert!(
        codes.contains(&"missing-semicolon-after-character-reference@2:16".to_string()),
        "{codes:?}"
    );
}

#[test]
fn fuzz_entry_point_survives_garbage() {
    let inputs: &[&[u8]] = &[
        b"",
        b"\xFF\xFE\x00",
        b"<table><tr><td><svg><desc><table><td></svg></table><a><b><a>",
        b"<template><template><frameset></template>",
        b"<math><annotation-xml encoding=text/html><svg><![CDATA[\x00]]>",
        b"<select><option><optgroup><hr><select><input><keygen>",
    ];
    for input in inputs {
        let _ = bmux_html_parser::fuzz_parse(input);
    }
}

/// How deep `dom` nests, and how many nodes it holds.
fn depth_and_count(dom: &Dom) -> (usize, usize) {
    let mut stack = vec![(dom.root(), 0)];
    let (mut deepest, mut count) = (0, 0);
    while let Some((node, depth)) = stack.pop() {
        deepest = deepest.max(depth);
        count += 1;
        stack.extend(dom.children(node).map(|child| (child, depth + 1)));
    }
    (deepest, count)
}

#[test]
fn nesting_stops_at_the_deepest_level() {
    // Quick for every kind of element: no start tag looks at the whole stack.
    for tag in [
        "div",
        "b",
        "span",
        "svg><g",
        "section><p><button",
        "template><div",
    ] {
        let markup = format!("<{tag}>text").repeat(100_000);
        let dom = parse_document(Dom::new(), markup.as_bytes(), ParseOpts::default());
        let (deepest, count) = depth_and_count(&dom);
        assert!(deepest <= MAX_DEPTH + 3, "{tag}: {deepest} levels");
        assert!(
            tag.contains("template") || count > 200_000,
            "{tag}: {count} nodes"
        );
    }
}

#[test]
fn what_follows_a_deep_element_is_beside_it() {
    let deep = 2_000;
    let markup = format!(
        "<main>{}inside{}</main><p>after",
        "<div>".repeat(deep),
        "</div>".repeat(deep)
    );
    let dom = parse_document(Dom::new(), markup.as_bytes(), ParseOpts::default());
    let html = serialize_children(&dom, dom.root(), SerializeOpts::default());
    assert!(html.contains("<div>inside</div>"));
    assert!(html.ends_with("</div></main><p>after</p></body></html>"));
}

#[test]
fn the_first_of_many_attributes_with_a_name_counts() {
    let mut tag = "<p".to_string();
    for i in 0..100 {
        tag += &format!(" a{i}=1");
    }
    // Repeats of early and of late ones, then a new one and its repeat.
    tag += " a3=2 A50=2 a99=2 b=1 b=2></p><i a3=1></i>";
    let dom = parse_document_str(Dom::new(), &tag, ParseOpts::default());
    let html = inner(&dom);
    assert_eq!(html.matches("=\"1\"").count(), 102);
    assert_eq!(html.matches("=\"2\"").count(), 0);
}

#[test]
fn a_script_knows_the_line_it_ends_on() {
    let opts = || {
        let mut opts = ParseOpts::default();
        opts.tree_builder.scripting_enabled = true;
        opts
    };
    let page = "<p>1\n<script>\n3</script>\n<script>4</script>\n\n<p>\n<script>7\n8</script>\n";
    for page in [page.to_string(), page.replace('\n', "\r\n")] {
        let mut parser = Parser::new(Dom::new(), opts());
        assert!(matches!(parser.feed_str(&page), ParseStatus::Script(_)));
        // What nobody asks for is counted with the next one.
        parser.document_write("\n\n<script>\n</script>\n\n");
        assert!(matches!(parser.resume(), ParseStatus::Script(_)));
        assert_eq!(parser.line(), None);
        parser.document_write("\n<script>\n</script>\n");
        assert!(matches!(parser.resume(), ParseStatus::Script(_)));
        assert_eq!(parser.line(), None);
        assert!(matches!(parser.resume(), ParseStatus::Script(_)));
        assert_eq!(parser.line(), Some(4));
        assert_eq!(parser.line(), Some(4));
        assert!(matches!(parser.resume(), ParseStatus::Script(_)));
        assert_eq!(parser.line(), Some(8));
    }
    // In parts, the tokenizer drops what it is done with now and then.
    let text = "text\r\n".repeat(5_000);
    let page = format!("{text}<script></script>{text}<p>\n<script>\n</script>");
    for size in [1, 7, 5_000, 100_000] {
        let mut parser = Parser::new(Dom::new(), opts());
        let mut lines = Vec::new();
        for piece in page.as_bytes().chunks(size) {
            let mut status = parser.feed_str(std::str::from_utf8(piece).unwrap());
            while matches!(status, ParseStatus::Script(_)) {
                lines.push(parser.line());
                parser.document_write("\n\n");
                status = parser.resume();
            }
        }
        assert_eq!(lines, [Some(5_001), Some(10_003)], "in pieces of {size}");
    }
}
