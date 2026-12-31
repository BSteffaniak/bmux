//! Pages whose trees nest far deeper than any stack: nothing that walks a tree may overflow
//! the page thread's stack (that ends the process, with every other page in it), however the
//! tree came about, and closing such a page must not either.
//!
//! Each page runs in its own child process. `BMUX_DEEP_ONLY` runs one page by name.

#![cfg(all(any(feature = "bmux_js", feature = "quickjs"), feature = "native"))]

use std::time::{Duration, Instant};

use bmux_html::models::{CellPixels, CellPoint, LayoutSnapshot, PagePolicy, PixelSize, Viewport};
use bmux_html::{HtmlEngine, PrintSetup};

/// Levels of most trees.
const DEPTH: usize = 20_000;

/// What the pages' scripts share: `nest(root, make, n)` puts `n` new elements inside each
/// other below `root` and returns the innermost.
const HELPERS: &str = r#"
const $ = id => document.getElementById(id);
const el = (tag, css) => () => { const e = document.createElement(tag); if (css) e.style.cssText = css; return e };
const NS = 'http://www.w3.org/2000/svg';
const nest = (root, make, n) => { for (let i = 0; i < n; i++) { const e = make(i); root.appendChild(e); root = e } return root };
// Built from the inside, detached.
const wrap = (tree, make, n) => { for (let i = 0; i < n; i++) { const e = make(i); e.appendChild(tree); tree = e } return tree };
const log = text => { $('log').textContent += ' ' + text };
"#;

/// Pages: a name, the depth (`N`) and the markup after the helpers.
const PAGES: &[(&str, usize, &str)] = &[
    ("parser", DEPTH, "PARSED<div>"),
    ("parser-inline", 6_000, "PARSED<b>"),
    (
        "parser-mixed",
        6_000,
        "PARSED<div style='display:flex'><span><table><td>",
    ),
    ("parser-svg", 2_000, "PARSED<svg><g>"),
    (
        "one-script",
        DEPTH,
        "<script>nest($('host'), el('div'), N).textContent = 'deep'</script>",
    ),
    (
        "inline-boxes",
        DEPTH,
        "<script>nest($('host'), el('span'), N).textContent = 'deep'</script>",
    ),
    (
        "styled",
        DEPTH,
        "<script>nest($('host'), i => el('div', '--p' + i % 7 + ':' + i + ';margin:0;' + ['display:flex', 'display:grid', 'display:inline-block', 'float:left', 'position:relative', 'display:table-cell', 'column-count:2'][i % 7])(), N).textContent = 'deep'</script>",
    ),
    (
        "several-scripts",
        DEPTH,
        "<script>let d = $('host')</script>SCRIPTS<script>d.textContent = 'deep'</script>",
    ),
    (
        "over-time",
        DEPTH,
        "<script>let d = $('host'); let n = 0; const more = () => { d = nest(d, el('div'), N / 20); d.getBoundingClientRect(); if (++n < 20) setTimeout(more); else d.textContent = 'deep' }; more()</script>",
    ),
    (
        "inner-html",
        DEPTH,
        "<script>$('host').innerHTML = '<div>'.repeat(N) + 'deep'</script>",
    ),
    (
        "inner-html-again",
        DEPTH,
        "<script>let d = $('host'); for (let i = 0; i < N / 400; i++) { d.innerHTML = '<div>'.repeat(400); while (d.firstElementChild) d = d.firstElementChild } d.textContent = 'deep'</script>",
    ),
    (
        "clone",
        DEPTH,
        "<script>const t = wrap(document.createTextNode('deep'), el('div'), N); const c = t.cloneNode(true); log(c.isEqualNode(t)); $('host').append(c); $('host').append(document.importNode(t, true)); log(c.outerHTML.length > N)</script>",
    ),
    (
        "svg",
        DEPTH,
        "<script>const s = document.createElementNS(NS, 'svg'); $('host').append(s); nest(s, () => document.createElementNS(NS, 'g'), N).append(document.createElementNS(NS, 'rect')); $('host').append('deep')</script>",
    ),
    (
        "foreign-object",
        DEPTH,
        "<script>const s = document.createElementNS(NS, 'svg'); const f = document.createElementNS(NS, 'foreignObject'); s.append(f); nest(f, el('p'), N).append('inside'); $('host').append(s, 'deep')</script>",
    ),
    (
        "shadow",
        2_000,
        "<script>let h = $('host'); for (let i = 0; i < N; i++) { const r = h.attachShadow({ mode: 'open', serializable: true, clonable: true }); h = el('div')(); r.append(h) } h.textContent = 'deep'; log($('host').cloneNode(true).getHTML?.({ serializableShadowRoots: true }).length > N)</script>",
    ),
    (
        "styles-beside-shadow",
        DEPTH,
        "<script>const h = el('p')(); h.attachShadow({ mode: 'open' }).append(el('slot')()); $('host').before(h); const d = nest($('host'), el('div'), N); d.textContent = 'deep'; let n = 0; for (let e = d; e; e = e.parentElement) n += getComputedStyle(e).color !== ''; log(n > N)</script>",
    ),
    (
        "slots",
        1_000,
        "<script>let h = $('host'); h.append('deep'); for (let i = 0; i < N; i++) { const r = h.attachShadow({ mode: 'open' }); h = el('div')(); h.append(el('slot')()); r.append(h) } log(h.firstChild.assignedNodes?.({ flatten: true }).length)</script>",
    ),
    (
        "templates",
        2_000,
        "<script>let t = document.createTextNode('deep'); for (let i = 0; i < N; i++) { const e = el('template')(); e.content.append(t); t = e } const c = t.cloneNode(true); log(c.innerHTML === t.innerHTML); $('host').append(t, c, 'deep')</script>",
    ),
    (
        "walks",
        DEPTH,
        "<script>const t = $('host'); const d = nest(t, el('div'), N); d.textContent = 'deep'; log(t.textContent + t.innerText.length + t.outerHTML.length); log(document.querySelectorAll('div div').length); log(d.closest('body') === document.body); log(getComputedStyle(d).color); d.getBoundingClientRect(); log(document.elementFromPoint(1, 1)?.tagName); log(t.contains(d)); log(t.compareDocumentPosition(d)); t.normalize(); const r = document.createRange(); r.setStart(t, 0); r.setEnd(d.firstChild, 2); log(r.toString()); let n = 0; const w = document.createTreeWalker?.(t); while (w?.nextNode()) n++; log(n); log(document.evaluate?.('count(//div)', document, null, 1, null).numberValue)</script>",
    ),
    (
        "ranges",
        4_000,
        "<script>const t = $('host'); const d = nest(t, el('div'), N); d.textContent = 'deep'; const r = document.createRange(); r.setStart(t, 0); r.setEnd(d.firstChild, 2); const c = r.cloneContents(); const x = r.extractContents?.(); if (x) { log(c.isEqualNode(x)); t.append(x) }</script><p>deep",
    ),
    (
        "events",
        DEPTH,
        "<script>const t = $('host'); let n = 0; const d = nest(t, () => { const e = el('div')(); e.addEventListener('ping', () => n++); return e }, N); d.textContent = 'deep'; d.dispatchEvent(new Event('ping', { bubbles: true })); log(n); new MutationObserver(r => log('seen' + r.length)).observe(t, { subtree: true, childList: true, characterData: true }); d.append('!'); d.tabIndex = 0; d.focus(); d.click()</script>",
    ),
    (
        "properties",
        DEPTH,
        "<script>let o = null; for (let i = 0; i < N; i++) { const e = el('div')(); e.inner = o; o = e } window.kept = o; $('host').append('deep')</script>",
    ),
    (
        "moved",
        12_000,
        "<script>const a = nest($('host'), el('div'), 500); const t = wrap(document.createTextNode('deep'), el('div'), 500); a.append(t); a.getBoundingClientRect(); let d = t; for (let i = 0; i < N / 1000; i++) { const n = wrap(document.createTextNode('x'), el('div'), 400); $('host').append(n); n.getBoundingClientRect(); while (d.firstElementChild) d = d.firstElementChild; d.append(n); n.getBoundingClientRect() }</script>",
    ),
    (
        "removed",
        DEPTH,
        "<script>const t = el('div')(); $('host').append(t); nest(t, el('div'), N).textContent = 'gone'; t.getBoundingClientRect(); t.remove(); $('host').append('deep')</script>",
    ),
    (
        "replaced",
        DEPTH,
        "<script>nest($('host'), el('div'), N).textContent = 'gone'; $('host').getBoundingClientRect(); $('host').replaceChildren('deep')</script>",
    ),
    (
        "dropped",
        DEPTH,
        "<script>for (let i = 0; i < 5; i++) { wrap(document.createTextNode('gone'), el('div'), N); } $('host').append('deep')</script>",
    ),
    (
        "restyled",
        6_000,
        "<style>.on div { color: red; padding: 1px }</style><script>const d = nest($('host'), el('div'), N); d.textContent = 'deep'; d.getBoundingClientRect(); $('host').className = 'on'; d.getBoundingClientRect(); d.textContent = 'still deep'; d.getBoundingClientRect(); d.style.display = 'flex'</script>",
    ),
];

fn source(index: usize) -> String {
    let (_, depth, markup) = PAGES[index];
    let body = markup.strip_prefix("PARSED").map_or_else(
        || {
            let more = "<script>d = nest(d, el('div'), N / 20)</script>".repeat(20);
            markup.replace("SCRIPTS", &more)
        },
        |tags| tags.repeat(depth) + "deep<div>deep",
    );
    format!(
        "<!doctype html><title>page</title><p>kept</p><p id=log></p>\
         <script>const N = {depth}; {HELPERS}</script><div id=host></div>{body}"
    )
}

/// Loads page `index`, lets its scripts run, lays it out, relays it out at another size and
/// closes it (in a child process of the test).
fn child(index: usize) {
    // (Debug builds take longer than a script may.)
    let mut policy = PagePolicy::default();
    policy.limits.script_turn_ms = 100_000;
    let document = HtmlEngine::native()
        .load(&source(index), None, policy)
        .expect("load");
    // (The first layout starts the scripts.)
    let _ = document.layout(Viewport::new(60, 20));
    for _ in 0..100 {
        let Ok(Some(wake)) = document.next_wake() else {
            break;
        };
        let _ = document.tick(wake);
    }
    let shown = |snapshot: &LayoutSnapshot, text: &str| {
        snapshot.runs.iter().any(|run| run.text.contains(text))
    };
    let snapshot = document.layout(Viewport::new(60, 20));
    let (kept, deep) = (shown(&snapshot, "kept"), shown(&snapshot, "deep"));
    // The other walks of a page: hits, text and focus of the whole document, print, pixels.
    let _ = document.hit_test(CellPoint::new(2, 2));
    let found = document.find_all("deep").unwrap_or_default();
    if let Some(found) = found.first() {
        let _ = document.reveal_match(found);
    }
    let _ = document.focus_step(None, true);
    let _ = document.anchor("host");
    let _ = document.paginate(PrintSetup::a4(CellPixels::DEFAULT));
    let _ = document.layout(Viewport::new(40, 10));
    let _ = document.screenshot(0.5);
    for island in &snapshot.islands {
        let _ = document.rasterize(island.id, PixelSize::new(80, 40));
    }
    let errors: Vec<String> = document
        .take_console()
        .unwrap_or_default()
        .into_iter()
        .map(|message| message.text)
        .collect();
    drop(document);
    println!("OUTCOME {kept} {deep} {errors:?}");
}

/// What page `index` printed, or how its process ended.
fn run(index: usize) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut process = std::process::Command::new(exe)
        .args([
            "--exact",
            "deep_trees_do_not_overflow_the_stack",
            "--nocapture",
        ])
        .env("BMUX_DEEP_PAGE", index.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = process.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if started.elapsed() > Duration::from_secs(120) {
            let _ = process.kill();
            let _ = process.wait();
            return Err("still running after two minutes".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut out = String::new();
    if let Some(stdout) = process.stdout.as_mut() {
        let _ = std::io::Read::read_to_string(stdout, &mut out);
    }
    out.lines()
        .find_map(|line| line.split_once("OUTCOME ").map(|(_, rest)| rest.to_owned()))
        .ok_or_else(|| format!("ended with {status}"))
}

#[test]
fn deep_trees_do_not_overflow_the_stack() {
    if let Some(index) = std::env::var("BMUX_DEEP_PAGE")
        .ok()
        .and_then(|i| i.parse().ok())
    {
        child(index);
        return;
    }
    let only = std::env::var("BMUX_DEEP_ONLY").ok();
    let mut failed = Vec::new();
    for (index, (name, ..)) in PAGES.iter().enumerate() {
        if only.as_ref().is_some_and(|only| only != name) {
            continue;
        }
        let started = Instant::now();
        let outcome = run(index);
        println!("{name}: {:?} {outcome:?}", started.elapsed());
        if outcome.as_deref() != Ok("true true []") {
            failed.push((name, outcome));
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}
