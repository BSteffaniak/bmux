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
    engine
        .load(source, Some("https://page.test/"), PagePolicy::default())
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

/// A frame is not a named property of the window, and its nodes are not nodes of the page.
const FRAMES: [&str; 2] = [
    "FAIL dom/traversal/TreeWalker-acceptNode-filter-cross-realm.html: ",
    "FAIL dom/traversal/TreeWalker-realm.html: ",
];

#[test]
#[cfg(feature = "native")]
fn web_platform_tests_pass() {
    web_platform_tests(&HtmlEngine::native(), &FRAMES, 50);
}

#[test]
#[cfg(feature = "simulator")]
fn web_platform_tests_pass_on_the_simulator() {
    let mut known = FRAMES.to_vec();
    // Its parser keeps the white space before the head, which the test takes for a comment.
    known.push(
        "FAIL dom/traversal/TreeWalker-currentNode.html: \
         Test that we handle setting the currentNode to arbitrary nodes not under the root element.",
    );
    web_platform_tests(&HtmlEngine::simulator(), &known, 49);
}

/// Runs `script` in a page with some elements, on every backend.
fn each(script: &str, expected: &str) {
    let engines = [
        #[cfg(feature = "native")]
        HtmlEngine::native(),
        #[cfg(feature = "simulator")]
        HtmlEngine::simulator(),
    ];
    for engine in engines {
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
         for (let n = 0; n < 20000; n++) {
           const iterator = document.createNodeIterator(a, NodeFilter.SHOW_ELEMENT);
           iterator.nextNode(); iterator.nextNode();
           if (n % 1000 === 0) kept.push(iterator);
         }
         a.firstChild.remove();
         return kept.every((iterator) => iterator.referenceNode === a && iterator.nextNode().nodeName === 'I');",
        "true",
    );
}
