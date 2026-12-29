//! Traversal, ranges and parsing of documents in pages: the web platform tests, on both
//! backends.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

#[path = "../../web-scripts/tests/wpt/mod.rs"]
mod wpt;

use std::time::Duration;

use bmux_html::models::PagePolicy;
use bmux_html::{Document, HtmlEngine};

fn load(engine: &HtmlEngine, source: &str) -> Document {
    let mut policy = PagePolicy::default();
    policy.limits.script_turn_ms = 300_000;
    engine
        .load(source, Some("https://page.test/"), policy)
        .unwrap()
}

/// Runs the web platform tests, which fail as `known`.
fn web_platform_tests(engine: &HtmlEngine, known: &[&str], least: usize) {
    let reports: Vec<_> = wpt::documents(wpt::DOCUMENTS)
        .into_iter()
        .map(|file| {
            let report = "(line) => (window.out ??= []).push(line)";
            let document = load(
                engine,
                &wpt::document(&file, report, "() => { window.over = true; }"),
            );
            for ms in 1..12_000 {
                if document.evaluate("window.over").unwrap() == "true" {
                    break;
                }
                document.tick(Duration::from_millis(ms)).unwrap();
            }
            let report = document.evaluate("(window.out ?? []).join('\\n')").unwrap();
            (file, report)
        })
        .collect();
    wpt::check(&reports, known, least);
}

/// What fails on every backend.
const KNOWN: [&str; 7] = [
    // A frame is not a named property of the window, and its nodes are not nodes of the page.
    "FAIL dom/traversal/TreeWalker-acceptNode-filter-cross-realm.html: ",
    "FAIL dom/traversal/TreeWalker-realm.html: ",
    // `document.styleSheets` is empty.
    "FAIL domparsing/DOMParser-parseFromString-stylesheets.html: ",
    // The declarations of a `style` attribute are given as written.
    "FAIL domparsing/style_attribute_html.html: Parsing of ",
    // We keep the prefix, as the test of XLink wants.
    "FAIL domparsing/XMLSerializer-serializeToString.html: Check if the prefix of an attribute is \
     NOT preserved in a case where neither its prefix nor its namespace URI is not already used.",
    // Another test wants a needless `xmlns=\"\"` to be left out.
    "FAIL domparsing/XMLSerializer-serializeToString.html: Check if a prefix bound to an empty \
     namespace URI (\"no namespace\") serialize",
    // There are no `Attr` nodes.
    "FAIL domparsing/XMLSerializer-serializeToString.html: Attribute nodes are serialized",
];

/// What fails on the simulator as well, whose parser is a simple one: it keeps the white space
/// before the head, makes no `body`, and does not know `noembed` or line ends in attributes.
#[cfg(feature = "simulator")]
const KNOWN_ON_THE_SIMULATOR: [&str; 10] = [
    "FAIL dom/traversal/TreeWalker-currentNode.html: \
     Test that we handle setting the currentNode to arbitrary nodes not under the root element.",
    "FAIL dom/traversal/NodeIterator-removal.html: (the file)",
    "FAIL dom/traversal/NodeIterator.html: (the file)",
    "FAIL dom/traversal/TreeWalker.html: ",
    "FAIL domparsing/DOMParser-parseFromString-html.html: \
     DOMParser should handle the content of <noembed> as raw text",
    "FAIL domparsing/domparser-spurious-attributes.html: ",
    "FAIL domparsing/innerhtml-08.html: \
     innerHTML on html element with trailing comment (no explicit head)",
    "FAIL domparsing/innerhtml-empty-document-element.html: ",
    "FAIL domparsing/insert-adjacent-parent-errors.html: ",
    "FAIL domparsing/insert-adjacent.html: ",
];

#[test]
#[cfg(feature = "native")]
fn web_platform_tests_pass() {
    web_platform_tests(&HtmlEngine::native(), &KNOWN, 1810);
}

#[test]
#[cfg(feature = "simulator")]
fn web_platform_tests_pass_on_the_simulator() {
    let known = [&KNOWN[..], &KNOWN_ON_THE_SIMULATOR].concat();
    web_platform_tests(&HtmlEngine::simulator(), &known, 254);
}

fn engines() -> Vec<HtmlEngine> {
    vec![
        #[cfg(feature = "native")]
        HtmlEngine::native(),
        #[cfg(feature = "simulator")]
        HtmlEngine::simulator(),
    ]
}

/// Runs `script` in a page with some elements, on every backend.
fn each(script: &str, expected: &str) {
    for engine in engines() {
        let document = load(
            &engine,
            "<body><div id=a><b>1</b><i>2</i><u>3</u></div></body>",
        );
        let script = format!("(() => {{ {script} }})()");
        assert_eq!(document.evaluate(&script).unwrap(), expected);
    }
}

#[test]
fn filters_may_do_anything() {
    // Removes all it sees.
    each(
        "const a = document.getElementById('a'), seen = [];
         const filter = (node) => { seen.push(node.nodeName); node.remove(); a.textContent = ''; return 3; };
         const walker = document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, filter);
         const first = walker.nextNode();
         return [first, seen, walker.currentNode === a].join();",
        ",B,true",
    );
    // Adds a node for each it sees, up to a limit of its own.
    each(
        "const a = document.getElementById('a');
         let count = 0;
         const iterator = document.createNodeIterator(a, NodeFilter.SHOW_ELEMENT, () => {
           if (count++ < 2000) a.append(document.createElement('p'));
           return NodeFilter.FILTER_REJECT;
         });
         return [iterator.nextNode(), count, iterator.referenceNode === a].join();",
        ",2004,true",
    );
    // Uses the walker it filters for.
    each(
        "const walker = document.createTreeWalker(document.body, 1, () => walker.nextNode());
         try { walker.nextNode(); } catch (error) { return error.name; }",
        "InvalidStateError",
    );
}

#[test]
fn many_iterators_stay_right() {
    each(
        "const a = document.getElementById('a'), kept = [];
         for (let n = 0; n < 5000; n++) {
           const iterator = document.createNodeIterator(a, NodeFilter.SHOW_ELEMENT);
           iterator.nextNode(); iterator.nextNode();
           if (n % 1000 === 0) kept.push(iterator);
         }
         a.firstChild.remove();
         return kept.every((iterator) => iterator.referenceNode === a && iterator.nextNode().nodeName === 'I');",
        "true",
    );
}

#[test]
fn parsed_documents_do_nothing() {
    each(
        "window.ran = 0; window.made = 0;
         customElements.define('x-item', class extends HTMLElement { constructor() { super(); made++; } });
         const parsed = new DOMParser().parseFromString(
           '<title>Other</title><script>ran++</script><img src=x.png onerror=\"ran++\"><x-item id=item></x-item>', 'text/html');
         parsed.body.append(parsed.createElement('script'));
         parsed.querySelector('script').textContent = 'ran++';
         const item = parsed.getElementById('item');
         const before = [ran, made, parsed.title, parsed.defaultView, item.ownerDocument === parsed,
           item.isConnected, document.title === 'Other', document.getElementById('item')].join();
         document.body.append(item);
         return [before, made, item.ownerDocument === document, item.isConnected, parsed.getElementById('item')].join(';');",
        "0,0,Other,,true,true,false,;1;true;true;",
    );
}

#[test]
fn contents_of_templates_are_in_another_document() {
    each(
        "const a = document.getElementById('a');
         a.innerHTML = '<template><p>One</p><template><b>Two</b></template></template>';
         const { content } = a.firstChild, inner = content.lastChild.content;
         const { ownerDocument } = content;
         const copy = document.importNode(content, true);
         return [ownerDocument !== document, ownerDocument === content.firstChild.ownerDocument,
           ownerDocument === inner.ownerDocument, ownerDocument.defaultView, copy.ownerDocument === document,
           copy.firstChild.ownerDocument === document, copy.lastChild.content.firstChild.textContent].join();",
        "true,true,true,,true,true,Two",
    );
}

#[test]
fn hostile_xml_is_an_error_or_a_tree() {
    each(
        "const parse = (text) => new DOMParser().parseFromString(text, 'text/xml');
         const isError = (text) => parse(text).getElementsByTagName('parsererror').length > 0;
         const deep = parse('<a>'.repeat(5000) + '</a>'.repeat(5000));
         let depth = 0;
         for (let at = deep.documentElement; at; at = at.firstChild) depth++;
         const text = new XMLSerializer().serializeToString(deep);
         const wrong = ['', '<', '<a', '<a b', '<a b=', '<a b=\"', '<a><!--', '<a><![CDATA[', '<a><?p', '<!DOCTYPE', '<!DOCTYPE a [',
           '<a>&lol;</a>', '<a>&#0;</a>', '<a>&#xFFFFFFFFFF;</a>', '<a b=\"1\" b=\"2\"/>', '<a/><b/>', '<a>\\0</a>'];
         const bomb = parse('<!DOCTYPE l [<!ENTITY a \"ha\"><!ENTITY b \"&a;&a;\">]><l>&b;</l>');
         const with_x = (value, uses) => parse(`<!DOCTYPE l [<!ENTITY x '${value}'>]><l>${'&x;'.repeat(uses)}</l>`);
         const long = with_x('x'.repeat(100000), 200), few = with_x('&#60;x>x', 1);
         return [depth === 5000 && isError('<a>'.repeat(5000)), text.length === 34997,
           wrong.filter((text) => !isError(text)).join('|'), bomb.documentElement.nodeName, long.documentElement.nodeName, few.documentElement.textContent].join();",
        "true,true,,parsererror,parsererror,<x>x",
    );
}

#[test]
fn parsed_documents_are_released() {
    for engine in engines() {
        let document = load(&engine, "<body></body>");
        let nodes = || {
            document
                .evaluate(
                    "for (let i = 0; i < 20; i++) {
                       const parsed = new DOMParser().parseFromString('<p>text</p>'.repeat(1000), 'text/html');
                       window.kept ??= parsed.body.lastChild;
                       window.count = parsed.body.childNodes.length;
                     }
                     count",
                )
                .map(|count| assert_eq!(count, "1000"))
                .unwrap();
            document
                .with_page(|hosted| hosted.page.borrow().memory_bytes())
                .unwrap()
        };
        nodes();
        let before = nodes();
        for _ in 0..4 {
            nodes();
        }
        assert!(nodes() <= before + before / 10);
        // The node that is kept keeps its document.
        let script = "[kept.textContent, kept.ownerDocument.body.childNodes.length].join()";
        assert_eq!(document.evaluate(script).unwrap(), "text,1000");
    }
}

#[test]
fn a_tag_may_have_many_attributes() {
    for engine in engines() {
        let document = load(&engine, "<body></body>");
        for (kind, root) in [
            ("text/xml", "documentElement"),
            ("text/html", "body.firstChild"),
        ] {
            let count = document.evaluate(&format!(
                "(() => {{ let tag = '<p';
                   for (let i = 0; i < 2000; i++) tag += ` a${{i}}=\"${{i}}\"`;
                   const parsed = new DOMParser().parseFromString(tag + '></p>', '{kind}');
                   return parsed.{root}.getAttributeNames().length; }})()"
            ));
            assert_eq!(count.unwrap(), "2000");
        }
    }
}
