//! Shadow DOM on the native backend: a custom element attaching a shadow root from script,
//! slots laid out in the flat tree, and shadow-scoped styles (`<style>` in the shadow
//! tree, adopted sheets, `:host`, `:host()`, `:host-context()`, `::slotted()`, `::part()`).

#![cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]

use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use bmux_html::HtmlEngine;
use bmux_html::models::{LayoutSnapshot, PagePolicy, ResourceLimits, Rgba, TextRun, Viewport};

const CARD: &str = r#"<!DOCTYPE html>
<html><head><style>
  /* Document rules do not reach into the shadow tree... */
  .title { color: rgb(255, 0, 0); }
  span { text-decoration: line-through; }
  /* ...but ::part() does, and wins over the shadow tree's own rules. */
  x-card::part(label) { color: rgb(0, 0, 255); }
  x-card { display: block; }
</style></head>
<body class="dark">
<x-card id="card" class="featured">
  <span slot="heading">Slotted heading</span>
  <em>Default slot text</em>
</x-card>
<x-card id="plain"><span slot="heading">Plain heading</span></x-card>
<p id="after">After the cards</p>
<script>
  const sheet = new CSSStyleSheet();
  sheet.replaceSync(".body { font-weight: bold } :host(.featured) .title { font-style: italic }");
  class XCard extends HTMLElement {
    constructor() {
      super();
      const root = this.attachShadow({ mode: "open" });
      root.innerHTML = `
        <style>
          :host { display: block; border: 1px solid rgb(0, 128, 0); }
          :host-context(.dark) .title { text-decoration: underline; }
          .title { color: rgb(0, 128, 0); }
          ::slotted(span) { color: rgb(200, 100, 0); }
          .missing { color: rgb(1, 1, 1); }
        </style>
        <div class="title">Card title</div>
        <div class="heading"><slot name="heading">No heading</slot></div>
        <div class="body"><slot>No body</slot></div>
        <div class="label" part="label">Card label</div>
        <div class="fallback"><slot name="absent">Fallback content</slot></div>`;
      root.adoptedStyleSheets = [sheet];
    }
  }
  customElements.define("x-card", XCard);
  window.shadowReport = [
    document.getElementById("card").shadowRoot instanceof ShadowRoot,
    document.getElementById("card").shadowRoot.host.id,
    document.getElementById("card").shadowRoot.querySelectorAll("slot").length,
    document.querySelector(".title") === null,
  ].join(",");
</script>
</body></html>"#;

fn run<'a>(snapshot: &'a LayoutSnapshot, text: &str) -> &'a TextRun {
    snapshot
        .runs
        .iter()
        .find(|run| run.text.contains(text))
        .unwrap_or_else(|| {
            let texts: Vec<&str> = snapshot.runs.iter().map(|run| run.text.as_str()).collect();
            panic!("no run with {text:?} in {texts:?}")
        })
}

fn rows(snapshot: &LayoutSnapshot) -> BTreeMap<u32, String> {
    let mut rows: BTreeMap<u32, String> = BTreeMap::new();
    for run in &snapshot.runs {
        rows.entry(run.origin.row).or_default().push_str(&run.text);
    }
    rows
}

#[test]
fn custom_element_with_slots_and_adopted_styles_renders() {
    let document = HtmlEngine::native()
        .load(CARD, None, PagePolicy::default())
        .unwrap();
    assert_eq!(
        document.evaluate("window.shadowReport").unwrap(),
        "true,card,3,true"
    );
    let snapshot = document.layout(Viewport::new(60, 30));
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);

    // The shadow tree renders, with its own rules and not the document's `.title`.
    let title = run(&snapshot, "Card title");
    assert_eq!(title.style.color, Some(Rgba::new(0, 128, 0, 255)));
    // `:host(.featured)` (adopted sheet) and `:host-context(.dark)` reach into the tree.
    assert!(title.style.italic, "{title:?}");
    assert!(title.style.underline, "{title:?}");

    // Slotted light content takes the slot's place, styled by `::slotted()` (which loses to
    // the document's own rules for the same element only where they conflict).
    let heading = run(&snapshot, "Slotted heading");
    assert_eq!(heading.style.color, Some(Rgba::new(200, 100, 0, 255)));
    assert!(
        heading.style.strikethrough,
        "document rules still style light children"
    );
    // The default slot takes the unnamed children; the adopted sheet bolds its container.
    let body = run(&snapshot, "Default slot text");
    assert!(body.style.bold, "{body:?}");
    assert!(body.style.italic, "<em> keeps its own style");
    // Slot fallback content shows when nothing is assigned, and not otherwise.
    assert!(
        snapshot
            .runs
            .iter()
            .any(|r| r.text.contains("Fallback content"))
    );
    assert!(!snapshot.runs.iter().any(|r| r.text.contains("No heading")));
    // (Only the second card, with nothing for its default slot, shows the body fallback.)
    assert_eq!(
        snapshot
            .runs
            .iter()
            .filter(|r| r.text.contains("No body"))
            .count(),
        1
    );
    // `::part()` from the document wins over the shadow tree's rule.
    let label = run(&snapshot, "Card label");
    assert_eq!(label.style.color, Some(Rgba::new(0, 0, 255, 255)));

    // The second card has no `.featured`: no italic title. Nothing (not even white space)
    // goes to its default slot, which shows its fallback.
    let titles: Vec<&TextRun> = snapshot
        .runs
        .iter()
        .filter(|r| r.text.contains("Card title"))
        .collect();
    assert_eq!(titles.len(), 2);
    assert!(!titles[1].style.italic);
    assert!(snapshot.runs.iter().any(|r| r.text.contains("No body")));

    // `:host` gives each card a border box, and the shadow content is laid out in order.
    assert!(
        snapshot
            .boxes
            .iter()
            .filter(|b| b.style.borders.top.color == Some(Rgba::new(0, 128, 0, 255)))
            .count()
            >= 2
    );
    let rows = rows(&snapshot);
    let row_of = |text: &str| {
        rows.iter()
            .find(|(_, line)| line.contains(text))
            .map(|(row, _)| *row)
            .unwrap_or_else(|| panic!("{text} not painted: {rows:?}"))
    };
    assert!(row_of("Card title") < row_of("Slotted heading"));
    assert!(row_of("Slotted heading") < row_of("Default slot text"));
    assert!(row_of("Default slot text") < row_of("Card label"));
    assert!(row_of("Plain heading") < row_of("After the cards"));
}

#[test]
fn adopted_sheets_restyle_when_replaced() {
    let document = HtmlEngine::native()
        .load(CARD, None, PagePolicy::default())
        .unwrap();
    let viewport = Viewport::new(60, 30);
    let _ = document.layout(viewport);
    document
        .evaluate("sheet.replaceSync('.body { text-decoration: overline }')")
        .unwrap();
    let snapshot = document.layout(viewport);
    let body = run(&snapshot, "Default slot text");
    assert!(!body.style.bold);
    assert!(body.style.overline, "{body:?}");
}

/// Sequential focus order is tabindex then flat-tree order, never geometry: a button
/// floated right but first in the tree comes first, shadow content (with slotted nodes
/// where their slot is) follows its host, positive tabindex leads, and negative tabindex
/// is not sequentially focusable.
#[test]
fn focus_order_follows_tabindex_then_the_flat_tree() {
    let source = r##"<!DOCTYPE html><html><body>
<div style="display:flex;flex-direction:column-reverse">
  <button id="a">A</button>
  <x-host id="host"><input id="slotted" slot="s"></x-host>
  <a id="link" href="#x">link</a>
</div>
<button id="neg" tabindex="-1">Neg</button>
<button id="pos2" tabindex="2">P2</button>
<button id="pos1" tabindex="1">P1</button>
<script>
  const root = document.getElementById("host").attachShadow({ mode: "open" });
  root.innerHTML = '<button id="inner1">I1</button><slot name="s"></slot><button id="inner2">I2</button>';
</script>
</body></html>"##;
    let document = HtmlEngine::native()
        .load(source, None, PagePolicy::default())
        .unwrap();
    let snapshot = document.layout(Viewport::new(60, 20));
    let nodes: Vec<_> = snapshot.focusables.iter().map(|f| f.node).collect();
    let named: Vec<String> = document
        .with_page(move |hosted| {
            let page = hosted.page.borrow();
            nodes
                .iter()
                .map(|&node| page.attribute(node, "id").unwrap_or_default())
                .collect()
        })
        .unwrap();
    assert_eq!(
        named,
        ["pos1", "pos2", "a", "inner1", "slotted", "inner2", "link"]
    );
}

#[test]
fn templates_in_a_shadow_tree_have_contents() {
    let engine = HtmlEngine::native();
    let document = engine
        .load(
            "<body><div id=host></div><script>
            const root = document.getElementById('host').attachShadow({ mode: 'open' });
            root.innerHTML = '<template><i>a</i></template><p>b</p>';
            window.root = root;
            </script></body>",
            None,
            PagePolicy::default(),
        )
        .unwrap();
    for (script, expected) in [
        ("root.firstChild.content.firstChild.outerHTML", "<i>a</i>"),
        ("root.innerHTML", "<template><i>a</i></template><p>b</p>"),
        (
            "root.lastChild.outerHTML = '<template>c</template>d'; root.innerHTML",
            "<template><i>a</i></template><template>c</template>d",
        ),
        (
            "root.append(root.firstChild.content.cloneNode(true)); root.lastChild.outerHTML",
            "<i>a</i>",
        ),
    ] {
        assert_eq!(document.evaluate(script).unwrap(), expected, "{script}");
    }
}

/// Rules that name what an element is in, but not the element, are followed when that name goes.
#[test]
fn elements_follow_the_names_that_what_they_are_in_had() {
    let document = HtmlEngine::native()
        .load(
            r#"<style>
              .list > * { padding-top: 1px } .wide * { padding-left: 2px }
              .mark + * { margin-top: 3px } #one > :first-child > :first-child { margin-left: 4px }
              [open] > :not(b) { color: rgb(5, 5, 5) } :is(i, u):nth-child(2n) > * { color: red }
            </style>
            <div id="top" class="wide"><div id="one" class="list mark" open><p><b>1</b></p></div><p>2</p></div>
            <script>
              const told = () => [...document.querySelectorAll("p, b")].map((element) => {
                const style = getComputedStyle(element);
                return [style.paddingTop, style.paddingLeft, style.marginTop, style.marginLeft, style.color].join(" ");
              }).join("|");
              window.before = told();
              const one = document.getElementById("one");
              one.className = "";
              window.classes = told();
              one.removeAttribute("open");
              document.getElementById("top").className = "";
              one.id = "";
              window.after = told();
            </script>"#,
            None,
            PagePolicy::default(),
        )
        .unwrap();
    let told = |name| document.evaluate(name).unwrap();
    let (black, dark) = ("rgb(0, 0, 0)", "rgb(5, 5, 5)");
    assert_eq!(
        told("before"),
        format!("1px 2px 16px 0px {dark}|0px 2px 0px 4px {dark}|0px 2px 3px 0px {black}")
    );
    assert_eq!(
        told("classes"),
        format!("0px 2px 16px 0px {dark}|0px 2px 0px 4px {dark}|0px 2px 16px 0px {black}")
    );
    assert_eq!(
        told("after"),
        format!("0px 0px 16px 0px {black}|0px 0px 0px 0px {black}|0px 0px 16px 0px {black}")
    );
}

/// Whatever comes and goes of stylesheets and shadow trees, in whichever order, elements have
/// the styles of a document that was styled once when all of it was there.
fn styles_do_not_depend_on_when_things_came(seeds: RangeInclusive<u32>) {
    const PAGE: &str = r#"<!DOCTYPE html><html><head><style>
      p { color: rgb(1, 1, 1) } .on p { padding-top: 2px } i { color: rgb(9, 9, 9) }
      </style></head><body><div id="main"></div><script>
      const sheets = [
        "p { color: rgb(2, 2, 2) } .a { margin-top: 3px }",
        ".on .a { color: rgb(3, 3, 3) } i + p { padding-top: 5px }",
        "x-box::part(label) { color: rgb(4, 4, 4) } .b { margin-top: 7px }",
        "@layer one { .a { padding-left: 4px } } p:first-child { padding-left: 6px }",
        "div:has(.b) { padding-top: 8px } .a ~ .b { margin-left: 2px }",
        ".b .on p { margin-top: 1px } .on ~ .b i { color: rgb(8, 8, 8) } [part] p { padding-left: 2px } div:first-child i { margin-top: 4px }",
        "p:not(.on .a) { margin-left: 3px } .a > :is(i, .b) { padding-top: 4px } i:is(.b > *) { padding-left: 5px } .b + * > p { margin-left: 1px }",
        ".a > * { margin-top: 6px } .on .b :not(i) { padding-left: 7px } .b + * { color: rgb(2, 9, 2) } .on div:last-child > * { margin-left: 5px }",
        "i:empty + p { margin-left: 8px } div:empty { margin-top: 9px } i:not(:empty) ~ div p { padding-left: 1px }",
      ];
      const inner = [
        ":host { padding-top: 1px } p { color: rgb(5, 5, 5) }",
        ":host(.on) p { color: rgb(6, 6, 6) } ::slotted(.a) { margin-left: 4px }",
        ".on p { padding-top: 9px } i + p { margin-left: 6px } p.b { color: rgb(7, 7, 7) }",
        "div:has(.a) { padding-left: 3px } p:last-child { margin-top: 5px }",
      ];
      const parts = inner.map((text) => {
        const sheet = new CSSStyleSheet();
        sheet.replaceSync(text);
        return sheet;
      });
      const main = document.getElementById("main");
      let seed, hosts;
      const next = (below) => {
        seed = (Math.imul(seed, 1103515245) + 12345) >>> 0;
        return (seed >>> 16) % below;
      };
      const every = () => {
        const found = [];
        const add = (root) => {
          for (const element of root.querySelectorAll("*")) {
            found.push(element);
            if (element.shadowRoot) add(element.shadowRoot);
          }
        };
        add(document.body);
        return found.filter((element) => element.localName !== "script");
      };
      const fill = (parent) => {
        const child = document.createElement(["p", "i", "div"][next(3)]);
        child.className = ["", "a", "b", "on"][next(4)];
        if (next(3) === 0) child.setAttribute("part", "label");
        const at = next(parent.childNodes.length + 1);
        parent.insertBefore(child, parent.childNodes[at] ?? null);
      };
      const step = () => {
        const all = every();
        const one = all[next(all.length)];
        const kind = next(8);
        switch (hosts || kind < 2 || kind > 4 ? kind : 5) {
          case 0: {
            const style = document.createElement("style");
            style.textContent = sheets[next(sheets.length)];
            const at = next(3) ? null : document.head.children[next(document.head.children.length)];
            document.head.insertBefore(style, at);
            break;
          }
          case 1:
            if (document.head.children.length > 3) {
              document.head.children[1 + next(document.head.children.length - 1)].remove();
            }
            break;
          case 2:
          case 3: {
            const host = document.createElement("x-box");
            const root = host.attachShadow({ mode: "open" });
            root.innerHTML = "<div><p part=label></p><i></i><p class=a></p><slot></slot></div>";
            root.adoptedStyleSheets = parts.filter(() => next(2));
            host.append(document.createElement("p"));
            main.append(host);
            break;
          }
          case 4: {
            const hosts = document.querySelectorAll("x-box");
            if (hosts.length) {
              const host = hosts[next(hosts.length)];
              if (next(3) === 0) host.remove();
              else host.shadowRoot.adoptedStyleSheets = parts.filter(() => next(2));
            }
            break;
          }
          case 5:
            one.classList.toggle(["a", "b", "on"][next(3)]);
            break;
          case 6:
            if (one !== main && all.length > 40) one.remove();
            else document.body.classList.toggle("on");
            break;
          default:
            if (one.localName === "i") one.textContent = next(2) ? "text" : "";
            else if (one.localName !== "slot") fill(one.shadowRoot?.firstChild ?? one);
        }
      };
      const styles = () => every().map((element) => {
        const style = getComputedStyle(element);
        return [element.localName, element.className, style.color, style.paddingTop,
          style.paddingLeft, style.marginTop, style.marginLeft].join(" ");
      }).join("\n");
      window.play = (from, steps, looks, hasHosts) => {
        [seed, hosts] = [from, hasHosts];
        for (let i = 0; i < steps; i++) {
          step();
          if (looks) styles();
        }
        return styles();
      };
      </script></body></html>"#;
    // (The time passes for it also while others have the processor.)
    let policy = PagePolicy {
        limits: ResourceLimits {
            script_turn_ms: 300_000,
            ..ResourceLimits::default()
        },
        ..PagePolicy::default()
    };
    for seed in seeds {
        let hosts = seed % 2 == 0;
        for steps in [4, 8, 15, 30, 60] {
            let [often, once] = [true, false].map(|looks| {
                let document = HtmlEngine::native()
                    .load(PAGE, None, policy.clone())
                    .unwrap();
                let _ = document.layout(Viewport::new(60, 30));
                document
                    .evaluate(&format!("play({seed}, {steps}, {looks}, {hosts})"))
                    .unwrap()
            });
            for (often, once) in often.lines().zip(once.lines()) {
                assert_eq!(often, once, "seed {seed}, {steps} steps");
            }
            assert_eq!(often.lines().count(), once.lines().count());
            assert!(steps < 60 || once.contains("x-box") == hosts, "{once}");
        }
    }
}

// (In parts, which run at the same time: all of it takes a minute.)
macro_rules! styles_do_not_depend_on_when {
    ($($name:ident = $seeds:expr;)*) => {$(
        #[test]
        fn $name() {
            styles_do_not_depend_on_when_things_came($seeds);
        }
    )*};
}

styles_do_not_depend_on_when! {
    styles_do_not_depend_on_when_shadow_trees_and_sheets_came_1 = 1..=8;
    styles_do_not_depend_on_when_shadow_trees_and_sheets_came_2 = 9..=16;
    styles_do_not_depend_on_when_shadow_trees_and_sheets_came_3 = 17..=24;
    styles_do_not_depend_on_when_shadow_trees_and_sheets_came_4 = 25..=32;
    styles_do_not_depend_on_when_shadow_trees_and_sheets_came_5 = 33..=40;
}
