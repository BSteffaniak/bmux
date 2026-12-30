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
    load_at(engine, source, "https://page.test/")
}

fn load_at(engine: &HtmlEngine, source: &str, url: &str) -> Document {
    let mut policy = PagePolicy::default();
    policy.limits.script_turn_ms = 300_000;
    engine.load(source, Some(url), policy).unwrap()
}

/// Runs the web platform tests, which fail as `known`. With `has_body`, those that name no `body`
/// get one.
fn web_platform_tests(engine: &HtmlEngine, has_body: bool, known: &[&str], least: usize) {
    let mut reports = Vec::new();
    for file in wpt::documents(wpt::DOCUMENTS) {
        let report = "(line) => (window.out ??= []).push(line)";
        let mut source = wpt::document(&file, report, "() => { window.over = true; }");
        if has_body && !source.contains("<body") {
            source.insert_str(0, "<!DOCTYPE html><html><head></head><body>");
        }
        let mut variants = wpt::variants(&file);
        if variants.is_empty() {
            variants.push(String::new());
        }
        for variant in variants {
            let document = load_at(engine, &source, &format!("https://page.test/{variant}"));
            for ms in 1..12_000 {
                if document.evaluate("window.over").unwrap() == "true" {
                    break;
                }
                document.tick(Duration::from_millis(ms)).unwrap();
            }
            let report = document.evaluate("(window.out ?? []).join('\\n')").unwrap();
            reports.push((format!("{file}{variant}"), report));
        }
    }
    wpt::check(&reports, known, least);
}

/// What fails on every backend.
const KNOWN: [&str; 13] = [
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
    "FAIL dom/ranges/Range-attribute-nodes.html: ",
    "FAIL dom/ranges/StaticRange-constructor.html: Throw on DocumentType or Attr container: ",
    "FAIL domxpath/absolute-location-path-attribute-context.html: / selects nothing when ",
    "FAIL domxpath/xpathevaluatorbase-creatensresolver.html: createNSResolver() should return ",
    "FAIL domxpath/xpathevaluatorbase-creatensresolver.html: createNSResolver() resultant ",
    // Results do not note that the tree changed.
    "FAIL domxpath/result-iterateNext.html: Calling iterateNext after ",
];

/// What fails on the simulator as well. Its parser is a simple one: it has no document type, leaves
/// out the white space before the head, does not know `noembed` or line ends in attributes, and
/// keeps all names in small letters.
#[cfg(feature = "simulator")]
const KNOWN_ON_THE_SIMULATOR: [&str; 31] = [
    "FAIL dom/traversal/TreeWalker-currentNode.html: \
     Test that we handle setting the currentNode to arbitrary nodes not under the root element.",
    "FAIL dom/traversal/NodeIterator-removal.html: ",
    "FAIL dom/traversal/NodeIterator.html: document.createNodeIterator(doctype, ",
    "FAIL dom/traversal/TreeWalker.html: ",
    "FAIL dom/ranges/Range-cloneRange.html: ",
    "FAIL dom/ranges/Range-collapse.html: ",
    "FAIL dom/ranges/Range-commonAncestorContainer.html: ",
    "FAIL dom/ranges/Range-compareBoundaryPoints.html: ",
    "FAIL dom/ranges/Range-comparePoint.html: ",
    "FAIL dom/ranges/Range-intersectsNode.html: ",
    "FAIL dom/ranges/Range-isPointInRange.html: ",
    "FAIL dom/ranges/Range-mutations-appendChild.html: ",
    "FAIL dom/ranges/Range-mutations-insertBefore.html: ",
    "FAIL dom/ranges/Range-mutations-replaceChild.html: ",
    "FAIL dom/ranges/Range-set.html: ",
    "FAIL domparsing/DOMParser-parseFromString-html.html: \
     DOMParser should handle the content of <noembed> as raw text",
    "FAIL domparsing/createContextualFragment.html: ",
    "FAIL domparsing/domparser-spurious-attributes.html: ",
    "FAIL domparsing/innerhtml-08.html: \
     innerHTML on html element with trailing comment (no explicit head)",
    "FAIL domparsing/innerhtml-empty-document-element.html: ",
    "FAIL domxpath/text-html-attributes.html: ",
    // It has no shadow trees.
    "FAIL dom/ranges/Range-cloneContents-around-shadow.html: ",
    "FAIL dom/ranges/Range-cloneContents-in-ShadowRoot.html: ",
    "FAIL dom/ranges/Range-deleteContents-around-shadow.html: ",
    "FAIL dom/ranges/Range-deleteContents-in-ShadowRoot.html: ",
    "FAIL dom/ranges/Range-extractContents-around-shadow.html: ",
    "FAIL dom/ranges/Range-extractContents-in-ShadowRoot.html: ",
    "FAIL dom/ranges/Range-in-shadow-after-the-shadow-removed.html: ",
    "FAIL dom/ranges/Range-intersectsNode-shadow.html: ",
    "FAIL domxpath/absolute-location-path-attribute-context.html: / selects the same node ",
    "FAIL domxpath/xpath-shadow-dom.html: ",
];

#[test]
#[cfg(feature = "native")]
fn web_platform_tests_pass() {
    web_platform_tests(&HtmlEngine::native(), false, &KNOWN, 39_400);
}

#[test]
#[cfg(feature = "simulator")]
fn web_platform_tests_pass_on_the_simulator() {
    let known = [&KNOWN[..], &KNOWN_ON_THE_SIMULATOR].concat();
    web_platform_tests(&HtmlEngine::simulator(), true, &known, 37_400);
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
fn ranges_take_out_what_is_in_them() {
    each(
        "const a = document.getElementById('a'), range = document.createRange();
         a.innerHTML = '<p>one<b>two</b></p><hr><p><i>three</i>four</p>';
         range.setStart(a.querySelector('b').firstChild, 1);
         range.setEnd(a.querySelector('i').firstChild, 2);
         const text = range.toString(), copy = document.createElement('div');
         copy.append(range.cloneContents());
         const taken = document.createElement('div');
         taken.append(range.extractContents());
         const at = [range.collapsed, range.startContainer === a, range.startOffset].join();
         range.insertNode(document.createElement('u'));
         return [text, copy.innerHTML === taken.innerHTML, taken.innerHTML, at, a.innerHTML].join(';');",
        "woth;true;<p><b>wo</b></p><hr><p><i>th</i></p>;true,true,1;\
         <p>one<b>t</b></p><u></u><p><i>ree</i>four</p>",
    );
}

#[test]
fn ranges_follow_the_tree() {
    each(
        "const a = document.getElementById('a'), text = a.querySelector('i').firstChild;
         const inside = document.createRange(), over = new Range();
         inside.selectNodeContents(text);
         over.setStart(a, 1); over.setEnd(a, 3);
         a.firstChild.remove();
         const moved = [over.startOffset, over.endOffset].join();
         text.data = 'longer'; inside.setEnd(text, 6);
         text.splitText(2);
         const split = [inside.endContainer === text.nextSibling, inside.endOffset].join();
         a.textContent = '';
         return [moved, split, over.startContainer === a, over.endOffset, inside.collapsed].join(';');",
        "0,2;true,4;true;0;true",
    );
}

#[test]
fn many_ranges_and_deep_trees_are_no_problem() {
    each(
        "const a = document.getElementById('a');
         for (let n = 0; n < 5000; n++) document.createRange().selectNode(a.firstChild);
         a.firstChild.remove();
         let at = a;
         for (let n = 0; n < 3000; n++) at = at.appendChild(document.createElement('b'));
         at.append('deep');
         const range = document.createRange();
         range.setStart(at.firstChild, 2); range.setEnd(a, a.childNodes.length);
         const copy = range.cloneContents();
         let depth = 0;
         for (let node = copy.firstChild; node; node = node.firstChild) depth++;
         const taken = range.extractContents().textContent;
         return [depth, copy.textContent, taken, at.textContent, range.startContainer === a].join();",
        "3001,ep,ep,de,true",
    );
}

#[test]
fn xpath_finds_nodes_and_values() {
    let find = |cases: &[(&str, &str)]| {
        for (expression, expected) in cases {
            each(
                &format!(
                    "const a = document.getElementById('a');
                     a.innerHTML = '<p class=x lang=en-GB>1</p><p title=t>2<b hx-on:click=go>3</b></p><!--c--><p>x</p>';
                     const result = document.evaluate({expression:?}, a);
                     const type = result.resultType;
                     if (type < 4) return [, 'number', 'string', 'boolean'][type] + ' ' + result[[, 'numberValue', 'stringValue', 'booleanValue'][type]];
                     const out = [];
                     for (let node; node = result.iterateNext();) out.push(node.nodeName + '=' + (node.value ?? node.textContent));
                     return out.join();"
                ),
                expected,
            );
        }
    };
    find(&[
        ("p", "P=1,P=23,P=x"),
        ("P[2]/b", "B=3"),
        ("//p[last()]", "P=x"),
        ("//p[position() < 3][2]", "P=23"),
        (".//*[@*[starts-with(name(), 'hx-on:')]]", "B=3"),
        ("p//@*", "class=x,lang=en-GB,title=t,hx-on:click=go"),
        ("//b/ancestor::*[1]/@title | p[1]", "P=1,title=t"),
        ("p[3]/preceding-sibling::p[1]", "P=23"),
        ("//b/preceding::p", "P=1"),
        ("//b/following::node()", "#comment=c,P=x,#text=x"),
        ("comment()", "#comment=c"),
        ("p[lang('en')]", ""),
        ("id('a')/p[not(@*)]", "P=x"),
        ("p[. = 1 or b * 2 = 6]", "P=1,P=23"),
        ("count(p) * 2 - 1", "number 5"),
        ("sum(p[position() mod 2 = 0]) div 2", "number 11.5"),
        ("substring('12345', 1.5, 2.6)", "string 234"),
        (
            "translate(normalize-space('  b  a '), 'ab ', 'AB')",
            "string BA",
        ),
        (
            "concat(1 div 0, -(0), 10000000000 * 1000000000000)",
            "string Infinity010000000000000000000000",
        ),
        ("p = 'x' and p != 'x' and p > 22", "boolean true"),
        ("//p[1] < 1", "boolean false"),
    ]);
}

#[test]
fn wrong_xpath_is_an_error() {
    each(
        "const wrong = ['', 'p[', 'p]', '1 +', 'count(1)', 'foo()', '$x', '//', 'p | 1', 'a::b', '\\'', 'last(1)', '(p', 'p p', '(1)[1]',
           '('.repeat(100000), '1' + '+1'.repeat(5000) + '+'];
         const names = wrong.map((text) => { try { document.createExpression(text); return text; } catch (error) { return error.name; } });
         const prefix = (() => { try { document.evaluate('x:p', document); } catch (error) { return error.name; } })();
         const type = (() => { try { document.evaluate('1', document, null, 7); } catch (error) { return error.name; } })();
         return [names.filter((name) => name !== 'SyntaxError' && name !== 'RangeError').length, prefix, type].join();",
        "0,NamespaceError,TypeError",
    );
}

#[test]
fn contextual_fragments_have_scripts_that_run() {
    each(
        "window.ran = 0;
         const a = document.getElementById('a'), range = document.createRange();
         range.selectNodeContents(a);
         const fragment = range.createContextualFragment('<script>ran++<' + '/script><td>cell</td>');
         const before = ran;
         a.replaceChildren(fragment);
         return [before, ran, a.textContent.slice(-4)].join();",
        "0,1,cell",
    );
}

/// Defines `x-item`, which notes what happens to it.
const ITEM: &str = "window.log = [];
    customElements.define('x-item', class extends HTMLElement {
      static observedAttributes = ['at'];
      constructor() { super(); log.push('made'); }
      connectedCallback() { log.push('in ' + this.id); this.querySelector('x-item'); }
      disconnectedCallback() { log.push('out ' + this.id); }
      attributeChangedCallback(name, old, value) { log.push(name + ' ' + value); }
    });
    const a = document.getElementById('a'), take = () => log.splice(0).join();";

#[test]
fn custom_elements_start_when_they_are_put_in() {
    let script = "
        a.innerHTML = '<x-item id=1 at=x><x-item id=2></x-item></x-item>';
        const parsed = take();
        a.firstChild.firstChild.remove();
        const removed = take();
        a.innerHTML = '';
        const emptied = take();
        const holder = document.createElement('div');
        holder.innerHTML = '<x-item id=3></x-item>';
        const apart = take();
        a.append(holder);
        const added = take();
        document.body.append(a.firstChild);
        const moved = take();
        const copy = holder.cloneNode(true);
        const cloned = take();
        a.append(copy);
        return [parsed, removed, emptied, apart, added, moved, cloned, take()].join(';');";
    each(
        &format!("{ITEM}{script}"),
        "made,at x,in 1,made,in 2;out 2;out 1;;made,in 3;out 3,in 3;made;in 3",
    );
}

#[test]
fn custom_elements_may_move_while_they_start() {
    each(
        "const a = document.getElementById('a');
         let count = 0;
         customElements.define('x-jump', class extends HTMLElement {
           connectedCallback() { if (count++ < 100) document.body.append(this); }
         });
         customElements.define('x-gone', class extends HTMLElement {
           connectedCallback() { count += 1000; a.textContent = ''; }
         });
         a.innerHTML = '<x-jump></x-jump>';
         const jumps = count;
         a.innerHTML = '<x-gone></x-gone><x-gone></x-gone>';
         return [jumps, count, a.childNodes.length, document.body.lastChild.nodeName].join();",
        "101,1101,0,X-JUMP",
    );
}

#[test]
#[cfg(feature = "native")]
fn markup_may_declare_shadow_roots() {
    let document = load(&HtmlEngine::native(), "<body><div id=a></div></body>");
    let script = "
        const markup = '<div><template shadowrootmode=open><x-item id=s></x-item><slot></slot></template>light</div>';
        a.innerHTML = markup;
        const plain = [a.firstChild.shadowRoot, take()].join();
        a.setHTMLUnsafe(markup);
        const host = a.firstChild;
        const declared = [host.shadowRoot.mode, host.shadowRoot === host.shadowRoot, host.shadowRoot.host === host,
          host.childNodes.length, take()].join();
        host.remove();
        const parsed = Document.parseHTMLUnsafe(markup);
        const removed = take();
        a.setHTMLUnsafe(markup.replace('open', 'closed'));
        return [plain, declared, removed, parsed.querySelector('div').shadowRoot.firstChild.id, take(), a.firstChild.shadowRoot].join(';');";
    assert_eq!(
        document
            .evaluate(&format!("(() => {{ {ITEM}{script} }})()"))
            .unwrap(),
        ",;open,true,true,1,made,in s;out s;s;made,in s;"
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

/// (`QuickJS` cannot tell unknown globals from such names.)
#[cfg(feature = "bmux_js")]
#[test]
fn elements_are_globals_by_their_names() {
    const PAGE: &str =
        "<body><p id=out></p><form name=f id=g></form><img name=pic><a name=link></a>
        <i id=two></i><img name=two><b id=toString></b><b id=location></b><p id=own></p>
        <p id=later></p><p id=lexical></p><p id=late></p>
        <script>
          out.textContent = 'x';
          var own = 1;
          let lexical = 2;
          function later() {}
          late = 3;
        </script></body>";
    for engine in engines() {
        let document = load(&engine, PAGE);
        let run = |script: &str| document.evaluate(script).unwrap();
        let cases = [
            ("out.textContent + typeof out + ('out' in window)", "xobjecttrue"),
            ("out === document.getElementById('out') && window.out === out", "true"),
            ("[f === g, f.localName, pic.localName, typeof link].join()", "true,form,img,undefined"),
            ("two.length + Array.from(two, (node) => node.localName).join()", "2i,img"),
            ("[own, lexical, typeof later, late].join()", "1,2,function,3"),
            ("[typeof toString, location === window.location, location.href !== undefined].join()", "function,true,true"),
            ("Object.hasOwn(window, 'out') + ',' + Object.hasOwn(window, 'late') + ',' + ('nothing' in window)", "false,true,false"),
            ("Object.keys(window).includes('out')", "false"),
            ("try { nothing } catch (e) { e.name }", "ReferenceError"),
            ("typeof nothing + window.nothing + window[Symbol('out')]", "undefinedundefinedundefined"),
            ("(() => { 'use strict'; try { nothing = 1 } catch (e) { return e.name } })()", "ReferenceError"),
            ("(() => { 'use strict'; pic = 1; return pic })()", "1"),
            // Names follow the tree, and only the page's own document counts.
            ("(() => { out.id = 'moved'; return typeof out + moved.textContent })()", "undefinedx"),
            ("(() => { moved.remove(); return typeof moved })()", "undefined"),
            ("(() => { const img = new Image(); img.name = 'fresh'; const before = typeof fresh;
                document.body.append(img); const there = fresh === img; img.name = 'other';
                return [before, there, typeof fresh, other === img].join() })()", "undefined,true,undefined,true"),
            ("(() => { new DOMParser().parseFromString('<p id=inert>', 'text/html'); return typeof inert })()", "undefined"),
            ("(() => { const t = document.createElement('template'); t.innerHTML = '<p id=inside>';
                document.body.append(t); return typeof inside })()", "undefined"),
        ];
        for (script, expected) in cases {
            assert_eq!(run(script), expected, "{script}");
        }
    }
}
