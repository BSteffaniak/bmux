//! Shadow DOM on the native backend: a custom element attaching a shadow root from script,
//! slots laid out in the flat tree, and shadow-scoped styles (`<style>` in the shadow
//! tree, adopted sheets, `:host`, `:host()`, `:host-context()`, `::slotted()`, `::part()`).

#![cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]

use std::collections::BTreeMap;

use bmux_html::HtmlEngine;
use bmux_html::models::{LayoutSnapshot, PagePolicy, Rgba, TextRun, Viewport};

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
