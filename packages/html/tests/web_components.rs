//! Lit, htmx and Alpine.js run unmodified against every enabled DOM backend: Lit walks its
//! templates with a `TreeWalker` and imports them, htmx parses responses with a `DOMParser` and
//! swaps the nodes in, Alpine clones templates and watches the tree with a `MutationObserver`.
//! Bundles are the exact npm releases in `tests/libraries/`.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::sync::Arc;
use std::time::Duration;

use bmux_html::models::{PagePolicy, Viewport};
use bmux_html::{AssetRequest, Document, HtmlEngine};

const LIBRARIES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/libraries");

fn libraries(request: &AssetRequest) -> Option<Vec<u8>> {
    let file = match request.relative_path.as_deref()? {
        "lit-html.js" => "lit-html-3.3.3.js",
        "lit-element.js" => "lit-element-4.2.2.js",
        "reactive-element.js" => "reactive-element-2.1.2.js",
        "css-tag.js" => "reactive-element-css-tag-2.1.2.js",
        "htmx.js" => "htmx-2.0.11.min.js",
        "alpine.js" => "alpine-3.17.6.min.js",
        "rows.html" => {
            let rows: String = (1..=3)
                .map(|n| format!("<tr><td>Row {n}</td></tr>"))
                .collect();
            return Some(rows.into_bytes());
        }
        "page.html" => {
            return Some(
                b"<!DOCTYPE html><html><head><title>Next page</title></head><body>\
                  <p id=pick>Picked <b>part</b></p><p>Left out</p>\
                  <div id=count hx-swap-oob=true>Out of band</div></body></html>"
                    .to_vec(),
            );
        }
        _ => return None,
    };
    std::fs::read(format!("{LIBRARIES}/{file}")).ok()
}

fn engines() -> Vec<HtmlEngine> {
    vec![
        #[cfg(feature = "native")]
        HtmlEngine::native(),
        #[cfg(feature = "simulator")]
        HtmlEngine::simulator(),
    ]
}

fn load(engine: HtmlEngine, source: &str) -> Document {
    let mut policy = PagePolicy::default();
    policy.limits.script_turn_ms = 300_000;
    let document = engine
        .with_resolver(Arc::new(libraries))
        .load(source, Some("https://pages.local/"), policy)
        .unwrap();
    let _ = document.layout(Viewport::new(80, 40));
    document
}

/// Lets time pass until `done` holds.
fn wait(document: &Document, clock: &mut u64, done: &str) {
    for _ in 0..3_000 {
        *clock += 1;
        document.tick(Duration::from_millis(*clock)).unwrap();
        if document.evaluate(done).unwrap() == "true" {
            return;
        }
    }
    panic!(
        "never: {done}\n{}\n{:?}",
        document.evaluate("document.body.innerHTML").unwrap(),
        document.take_console()
    );
}

fn eval(document: &Document, source: &str) -> String {
    document.evaluate(source).unwrap()
}

const LIT: &str = r#"<!doctype html><html><head>
<script type="importmap">{"imports": {"lit-html": "./lit-html.js", "lit-element": "./lit-element.js",
  "@lit/reactive-element": "./reactive-element.js"}}</script></head><body>
<div id="app"></div><my-counter label="Clicks" start="3"></my-counter>
<script type="module">
  import { html, render, nothing, svg } from "lit-html";
  import { LitElement, css } from "lit-element";
  const row = (item) => html`<li class=${"item " + item.kind} ?hidden=${item.hidden} .data=${item}>${item.name}<!-- note ${item.name} --></li>`;
  const view = (items, title) => html`<h1 title="A ${title} title">${title}</h1><ul>${items.map(row)}</ul>
    <button @click=${() => { window.clicked = title; }}>Go</button>${items.length > 2 ? html`<p>Many</p>` : nothing}
    <svg viewBox="0 0 10 10">${svg`<circle r=${items.length}></circle>`}</svg>`;
  // (Lit keeps its state at this element, and QuickJS forgets what nobody holds.)
  window.app = document.getElementById("app");
  window.show = (items, title) => render(view(items, title), app);
  class Counter extends LitElement {
    static properties = { label: {}, count: { type: Number, state: true }, start: { type: Number } };
    static styles = css`:host { display: block } b { color: red }`;
    constructor() { super(); this.count = 0; }
    willUpdate(changed) { if (changed.has("start")) this.count = this.start; }
    render() { return html`<b>${this.label}: ${this.count}</b><button @click=${() => this.count++}>+</button><slot></slot>`; }
  }
  customElements.define("my-counter", Counter);
  show([{ name: "one", kind: "a" }, { name: "two", kind: "b", hidden: true }], "First");
  window.ready = true;
</script></body></html>"#;

#[test]
fn lit_renders_templates_and_elements() {
    for engine in engines() {
        let document = load(engine, LIT);
        let mut clock = 0;
        wait(&document, &mut clock, "window.ready === true");
        // (Without the comments that mark the places.)
        let text = "document.getElementById('app').innerHTML.replace(/<!--.*?-->/g, '').replace(/>\\s+</g, '><')";
        assert_eq!(
            // (The simulator keeps names in small letters.)
            eval(&document, text)
                .replace(" xmlns=\"http://www.w3.org/2000/svg\"", "")
                .replace(" viewbox=", " viewBox="),
            "<h1 title=\"A First title\">First</h1><ul><li class=\"item a\">one</li>\
             <li class=\"item b\" hidden=\"\">two</li></ul><button>Go</button>\
             <svg viewBox=\"0 0 10 10\"><circle r=\"2\"></circle></svg>"
        );
        assert_eq!(
            eval(&document, "document.querySelector('li').data.name"),
            "one"
        );
        assert_eq!(
            eval(&document, "document.querySelector('circle').namespaceURI"),
            "http://www.w3.org/2000/svg"
        );
        // The nodes stay when the values change.
        eval(&document, "window.first = document.querySelector('li')");
        eval(
            &document,
            "show([{ name: 'uno', kind: 'c' }, { name: 'dos' }, { name: 'tres' }], 'Second')",
        );
        assert_eq!(
            eval(
                &document,
                "first === document.querySelector('li') && first.textContent"
            ),
            "uno"
        );
        assert_eq!(
            eval(&document, "document.querySelectorAll('#app li').length"),
            "3"
        );
        assert_eq!(
            eval(&document, "document.querySelector('#app p').textContent"),
            "Many"
        );
        assert_eq!(
            eval(
                &document,
                "document.querySelector('#app button').click(); window.clicked"
            ),
            "Second"
        );

        // The simulator has no shadow trees: Lit's elements need them.
        if eval(
            &document,
            "(() => { try { return !!document.createElement('div').attachShadow({ mode: 'open' }); } catch { return false; } })()",
        ) != "true"
        {
            continue;
        }
        let shown =
            "document.querySelector('my-counter').shadowRoot?.querySelector('b')?.textContent";
        wait(&document, &mut clock, &format!("{shown} === 'Clicks: 3'"));
        eval(
            &document,
            "document.querySelector('my-counter').shadowRoot.querySelector('button').click()",
        );
        wait(&document, &mut clock, &format!("{shown} === 'Clicks: 4'"));
        eval(
            &document,
            "document.querySelector('my-counter').setAttribute('label', 'Taps')",
        );
        wait(&document, &mut clock, &format!("{shown} === 'Taps: 4'"));
    }
}

const HTMX: &str = r##"<!doctype html><html><head><title>First page</title>
<script src="htmx.js"></script></head><body>
<button id="load" hx-get="rows.html" hx-target="#rows" hx-swap="beforeend">Load</button>
<table><tbody id="rows"><tr><td>Row 0</td></tr></tbody></table>
<a id="next" hx-get="page.html" hx-select="#pick" hx-target="#place" hx-swap="innerHTML">Next</a>
<div id="place">Nothing</div><div id="count">0</div>
<script>
  window.events = [];
  for (const name of ["htmx:beforeRequest", "htmx:afterSwap", "htmx:afterSettle", "htmx:responseError", "htmx:swapError"])
    document.body.addEventListener(name, (event) => events.push(name.slice(5)));
</script></body></html>"##;

#[test]
fn htmx_swaps_in_responses() {
    for engine in engines() {
        let document = load(engine, HTMX);
        let mut clock = 0;
        wait(&document, &mut clock, "document.readyState === 'complete'");
        eval(&document, "document.getElementById('load').click()");
        wait(&document, &mut clock, "events.includes('afterSettle')");
        assert_eq!(
            eval(
                &document,
                "[...document.querySelectorAll('#rows td')].map((cell) => cell.textContent).join()"
            ),
            "Row 0,Row 1,Row 2,Row 3"
        );
        assert_eq!(
            eval(&document, "events.join()"),
            "beforeRequest,afterSwap,afterSettle"
        );
        eval(
            &document,
            "events.length = 0; document.getElementById('next').click()",
        );
        wait(&document, &mut clock, "events.includes('afterSettle')");
        assert_eq!(
            eval(
                &document,
                "document.getElementById('place').innerHTML.trim()"
            ),
            "<p id=\"pick\">Picked <b>part</b></p>"
        );
        assert_eq!(
            eval(&document, "document.getElementById('count').textContent"),
            "Out of band"
        );
        assert_eq!(eval(&document, "document.title"), "Next page");
    }
}

const ALPINE: &str = r#"<!doctype html><html><body>
<div id="app" x-data="{ open: false, name: '', items: ['a', 'b'] }">
  <button id="toggle" @click="open = !open">Toggle</button>
  <template x-if="open"><p id="shown">Open with <b x-text="items.length"></b></p></template>
  <ul><template x-for="(item, index) in items" :key="item"><li :data-index="index" x-text="item.toUpperCase()"></li></template></ul>
  <button id="add" @click="items.push('c')">Add</button>
  <button id="turn" @click="items = [...items].reverse()">Turn</button>
  <span id="hidden" x-show="items.length > 2">More</span>
</div>
<div id="later"></div>
<script src="alpine.js"></script></body></html>"#;

#[test]
fn alpine_follows_its_data() {
    for engine in engines() {
        let document = load(engine, ALPINE);
        let mut clock = 0;
        let items = "[...document.querySelectorAll('li')].map((item) => item.dataset.index + item.textContent).join()";
        wait(&document, &mut clock, &format!("{items} === '0A,1B'"));
        assert_eq!(eval(&document, "document.getElementById('shown')"), "null");
        assert_eq!(
            eval(&document, "document.getElementById('hidden').style.display"),
            "none"
        );
        eval(&document, "document.getElementById('toggle').click()");
        wait(
            &document,
            &mut clock,
            "document.getElementById('shown')?.textContent === 'Open with 2'",
        );
        eval(
            &document,
            "window.first = document.querySelector('li'); document.getElementById('add').click()",
        );
        wait(&document, &mut clock, &format!("{items} === '0A,1B,2C'"));
        wait(
            &document,
            &mut clock,
            "document.getElementById('shown').textContent === 'Open with 3'",
        );
        assert_eq!(
            eval(&document, "document.getElementById('hidden').style.display"),
            ""
        );
        eval(&document, "document.getElementById('turn').click()");
        wait(&document, &mut clock, &format!("{items} === '0C,1B,2A'"));
        // The elements move, they are not made again.
        assert_eq!(
            eval(&document, "first === document.querySelectorAll('li')[2]"),
            "true"
        );
        eval(&document, "document.getElementById('toggle').click()");
        wait(
            &document,
            &mut clock,
            "document.getElementById('shown') === null",
        );
        // What is added later starts, too.
        eval(
            &document,
            "document.getElementById('later').innerHTML = '<i x-data=\"{ n: 7 }\" x-text=\"n * 6\"></i>'",
        );
        wait(
            &document,
            &mut clock,
            "document.querySelector('#later i').textContent === '42'",
        );
    }
}

#[cfg(feature = "native")]
#[test]
fn custom_elements_hear_of_coming_and_going_in_tree_order() {
    let document = load(
        HtmlEngine::native(),
        "<!DOCTYPE html><div id=at></div><script>
          const log = [];
          const define = (name, inside) => customElements.define(name, class extends HTMLElement {
            constructor() {
              super();
              if (inside) this.attachShadow({ mode: 'open' }).innerHTML = inside;
            }
            connectedCallback() { log.push('+' + (this.id || this.localName)); }
            disconnectedCallback() { log.push('-' + (this.id || this.localName)); }
          });
          define('x-in');
          define('x-out', '<p><x-in></x-in></p>');
        </script>",
    );
    // (An unknown name with a hyphen, and one in another namespace, are left alone.)
    let log = eval(
        &document,
        "const at = document.getElementById('at'), tree = document.createElement('section');
         tree.innerHTML = '<x-out id=a><b><x-in id=b></x-in></b></x-out><x-none></x-none>'
           + '<svg><x-in></x-in></svg><x-in id=c></x-in>';
         at.append(tree); const came = log.splice(0).join(' ');
         tree.remove(); came + ' | ' + log.splice(0).join(' ')",
    );
    // (The shadow tree is filled in the constructor, before its host hears of it.)
    assert_eq!(log, "+x-in +a +b +c | -a -x-in -b -c");
    let contains = eval(
        &document,
        "const a = tree.querySelector('#a'), b = tree.querySelector('#b');
         [tree.contains(b), tree.contains(tree), b.contains(tree), at.contains(b),
          tree.contains(null), a.contains(a.shadowRoot.firstChild)].join()",
    );
    assert_eq!(contains, "true,true,false,false,false,false");
}

#[test]
fn observers_hear_what_they_asked_for() {
    for engine in engines() {
        let document = load(
            engine,
            "<!DOCTYPE html><div id=top><p id=in>text</p></div><p id=out></p>",
        );
        let heard = eval(
            &document,
            "const [top_, in_, out] = ['top', 'in', 'out'].map((id) => document.getElementById(id));
             const show = (o) => o.takeRecords().map((r) =>
               `${r.type[1]}:${r.target.id || r.target.nodeName}:${r.attributeName}:${r.oldValue}`).join(' ');
             const all = [];
             const change = () => { in_.title = 'new' + all.length; in_.setAttribute('lang', 'en'); top_.title = 'x';
               out.title = 'y'; in_.firstChild.data = 'more' + all.length; in_.append(document.createElement('b')); };
             const observers = [
               [[top_, { attributes: true }]],
               [[top_, { attributes: true, subtree: true, attributeFilter: ['title'] }]],
               [[top_, { attributes: true, subtree: true }], [in_, { attributeOldValue: true }]],
               [[top_, { characterDataOldValue: true, childList: true, subtree: true }]],
             ].map((asked) => { const o = new MutationObserver(() => {});
               for (const [node, options] of asked) o.observe(node, options); return o; });
             change(); all.push(observers.map(show).join(' / '));
             observers[0].disconnect(); observers[2].disconnect(); observers[3].observe(top_, { childList: true });
             observers[2].observe(out, { attributes: true });
             change(); all.push(observers.map(show).join(' / '));
             for (const o of observers) o.disconnect();
             change(); all.push(observers.map(show).join(' / '));
             all.join('\\n')",
        );
        assert_eq!(
            heard,
            "t:top:title:null \
             / t:in:title:null t:top:title:null \
             / t:in:title:null t:in:lang:null t:top:title:null \
             / h:#text:null:text h:in:null:null\n \
             / t:in:title:null t:top:title:null \
             / t:out:title:null \
             / \n /  /  / "
        );
    }
}

#[test]
fn elements_have_the_properties_of_their_attributes() {
    for engine in engines() {
        let document = load(engine, "<!DOCTYPE html><p id=at></p>");
        let missing = eval(
            &document,
            r#"
            const names = {
              div: "title lang dir hidden accessKey draggable spellcheck autocapitalize enterKeyHint inputMode contentEditable tabIndex nonce translate autofocus role ariaLabel ariaHidden ariaExpanded",
              a: "referrerPolicy ping", img: "fetchPriority referrerPolicy useMap isMap loading decoding",
              input: "maxLength minLength size src alt formAction formMethod formNoValidate formTarget width height autofocus inputMode",
              button: "formAction formMethod autofocus", form: "encoding enctype autocomplete acceptCharset rel", script: "referrerPolicy fetchPriority",
              link: "crossOrigin integrity hreflang imageSrcset imageSizes referrerPolicy fetchPriority", iframe: "allow allowFullscreen width height loading",
              video: "src controls autoplay loop muted defaultMuted preload poster width height playsInline crossOrigin volume", textarea: "maxLength minLength autocomplete",
              select: "size autocomplete", td: "colSpan rowSpan headers abbr", th: "scope", ol: "start reversed type", li: "value", details: "name", dialog: "returnValue open",
              progress: "value max", meter: "value min max low high optimum", source: "width height", style: "media type", output: "name value", object: "data type name width height",
              track: "kind src srclang label default", col: "span", optgroup: "label disabled", fieldset: "name disabled", area: "alt coords shape href target rel",
              data: "value", embed: "src type width height", map: "name", audio: "src loop",
            };
            Object.entries(names).flatMap(([tag, all]) => { const el = document.createElement(tag);
              return all.split(" ").filter((name) => !(name in el)).map((name) => tag + "." + name); }).join(" ")"#,
        );
        assert_eq!(missing, "");
        let values = eval(
            &document,
            r#"
            const make = (tag, set) => Object.assign(document.createElement(tag), set || {});
            const thrown = (f) => { try { f(); return "none"; } catch (e) { return e.name; } };
            const td = make("td", { colSpan: 3 }), input = make("input"), li = make("li", { value: -2 });
            const bar = make("progress", { max: 4, value: 9 }), video = make("video", { src: "a.mp4", muted: true });
            const p = make("p", { ariaLabel: "x", role: "note" }), label = p.outerHTML;
            p.ariaLabel = null;
            [td.outerHTML, td.rowSpan, input.maxLength, input.size, li.value, make("ol").start,
             thrown(() => { input.maxLength = -5; }), bar.value, bar.position, make("progress").position,
             video.src, video.getAttribute("src"), video.muted, video.hasAttribute("muted"), video.canPlayType("video/mp4"),
             label, p.outerHTML, p.ariaLabel, make("div", { lang: "de", draggable: true, contentEditable: "true" }).outerHTML,
             thrown(() => { p.contentEditable = "maybe"; }), make("img").draggable, make("div").draggable].join("\n")"#,
        );
        assert_eq!(
            values,
            "<td colspan=\"3\"></td>\n1\n-1\n20\n-2\n1\nIndexSizeError\n4\n1\n-1\n\
             https://pages.local/a.mp4\na.mp4\ntrue\nfalse\n\n\
             <p aria-label=\"x\" role=\"note\"></p>\n<p role=\"note\"></p>\n\n\
             <div lang=\"de\" draggable=\"true\" contenteditable=\"true\"></div>\n\
             SyntaxError\ntrue\nfalse"
        );
    }
}
