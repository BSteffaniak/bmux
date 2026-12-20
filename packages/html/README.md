# bmux_html

HTML and CSS laid out on a terminal cell grid, behind replaceable engine seams
(`Dom` + `StyleEngine`, `LayoutEngine`, `Rasterizer`, `ScriptEngine`).

* `simulator`: deterministic in-memory backend for consumer tests.
* `blitz`: html5ever, Stylo and Taffy (through Blitz), measured in whole cells by a
  synthetic font built from BMUX cell geometry.
* `resvg`: inline SVG and images as raster islands.
* `complex-scripts`: dictionary line breaking for Thai and similar scripts.
* `quickjs`: page scripts on QuickJS, bound only to the seam traits, so they run
  on any backend (the conformance tests run them on the simulator and Blitz).
  Events, forms, timers, observers, `fetch` under the page's network policy,
  `localStorage`, and host bridge objects (`HtmlEngine::with_bridge`), with a
  heap bound and a CPU budget per turn (`ResourceLimits`).
* `vello`: scripted `<canvas>` (Canvas 2D) drawn with `vello_cpu`; implies
  `quickjs`.
* `native`: the owned engine (`HtmlEngine::native()`), see below.
* `svg-raster`: SVG islands drawn with resvg for any backend (`resvg` is Blitz
  plus this).
* `bmux_js`: page scripts on the owned `bmux_js` engine instead of QuickJS (the
  same `bmux_web_api` platform); implies `quickjs`. Every test passes with it on
  the simulator, and the framework gates also pass on Blitz.

`HtmlEngine::load(source, base, policy)` returns a `Document` (hosted on its own
worker thread) whose `layout(viewport)` produces a `LayoutSnapshot`. Paint it with
`bmux_html_view`. Input goes to `Document::dispatch`; `Document::tick` drives
timers and animation frames.

## The native backend

`HtmlEngine::native()` (feature `native`) implements every seam with the owned
engine crates, with no third-party engine code (`src/native/`):

| Stage | Crates | Module |
| --- | --- | --- |
| Parse | `bmux_html_parser` into a `bmux_dom` arena | `parse.rs`, `dom.rs` (the `Dom` seam, moved here from `bmux_dom`'s tests) |
| Style | `bmux_css` `Stylist` + `StyleMap`, restyled from `bmux_dom` invalidations | `style.rs` |
| Layout | `bmux_layout` over a `LayoutSource`, `bmux_text` cell font | `source.rs`, `mod.rs` |
| Paint | `bmux_paint` display list, projected onto cells into `LayoutSnapshot` (and rasterized for `Document::screenshot`) | `paint.rs` (the `PaintSource`) |
| Streaming | a new parse reconciled in the same arena | `reconcile.rs` |

* **Parsing and scripts.** Sources parse as UTF-8 text through a sink that owns
  the arena, so a parse can stop at each parser-inserted `</script>`. With
  scripts on, the QuickJS engine drives it (`Page::next_parser_script`): each
  parser-blocking classic script (inline or external) runs at its pause, with
  `document.currentScript`, and its `document.write` output goes to the
  parser's insertion point (`Page::parser_write`); `async`, `defer` and module
  scripts run in the platform's document pass afterwards. An import map ends
  parse-time execution (the module loader only sees import maps in that pass).
* **Style.** The UA sheet, the cell sheet (`cell_sheet.rs`, shared with Blitz),
  `<style>` and `<link rel=stylesheet>` (fetched through the `AssetLoader`,
  with `@import`) in document order, `style` attributes and the HTML
  presentational hints (`width` / `height`, `bgcolor`, `align`, `valign`,
  `nowrap`, `cellpadding`, `cellspacing`, `border`, list `type`, `<font>`).
  The device is the viewport in CSS px (cells × cell size) with its colour
  scheme. Computed values stay the page's: `computed_style`,
  `computed_property` (`getComputedStyle`, with used `width` / `height` in px)
  and the CSSOM read the cascade, and unstyled text computes to the initial
  colour (the host-foreground signal is kept out of computed values).
* **Cell grid.** Layout uses a copy of each style normalized for the terminal:
  every font takes one row and whole cells per grapheme, padding, margins and
  gaps round to whole cells, visible border edges take exactly one cell
  (edges drawn 4px or thicker become heavy lines), thin filled boxes become
  one-row bars, and the body margin is zero. Layout runs in CSS px with the
  viewport's cell size, then `snap_to_cells`.
* **Generated content and replaced elements.** `::marker` (bullets and list
  ordinals honouring `start`, `reversed`, `value` and the counter style),
  `::before` / `::after` (strings, `attr()`, quotes, `counter(list-item)`),
  closed `<details>` showing only their summary, images (decoded by
  `bmux_raster`, SVG images sized from their root), inline SVG, canvas, video /
  iframe / embed / object placeholders, and form controls with intrinsic
  sizes.
* **Paint.** Fragments in CSS paint order (stacking contexts) become boxes,
  table cell borders as joined rules (with the table frame), bars, fieldset
  legends, text runs (styles, decorations and monospace from ancestors,
  inline backgrounds, translucent colours composited, clusters, links),
  `text-overflow` ellipses, islands, control text, focusables in tab order and
  anchors.
* **Script geometry.** `getBoundingClientRect` and the metrics derived from it,
  and used sizes in `getComputedStyle`, come from a layout of the page's own
  cascaded values with real font metrics (`LayoutEngine::node_rect_px`): each
  style's font is matched in the system font database (`bmux_fonts`, CSS font
  matching, the bundled diagram face without system fonts) and text is shaped
  with it, so widths and `line-height: normal` follow the fonts a browser here
  uses (`src/native/fonts.rs`),
  built lazily when scripts ask: unsnapped CSS px as a browser reports them,
  not the cell grid that is painted. Cell hit tests use fragment hit testing.
* **Shadow DOM.** Scripts attach shadow roots (`Dom::attach_shadow`) and adopt
  constructed sheets (`Dom::set_adopted_style_sheets`). Shadow trees style with
  their own `<style>` and adopted sheets (`bmux_css` scoped stylesheets with
  `:host`, `:host()`, `:host-context()`, `::slotted()` and `::part()`), and lay
  out and paint in the flat tree (slots replaced by their assigned nodes or
  fallback). `tests/native_shadow.rs` renders a custom element with slots and
  adopted styles.
* **Incremental relayout.** Restyled elements (`Styles::take_changes`), changed
  generated text, and `bmux_dom`'s layout dirty bits (text nodes whose data changed,
  elements whose attributes changed) update the box tree in place with
  `LayoutTree::update_style`, `update_text` and `mark_dirty`, so only the changed
  boxes and their ancestors lay out again; `bmux_dom::Dom::structure_version`
  tells structural changes apart, which rebuild the box tree.
* **Input.** `Document::dispatch` is shared by every backend (hit testing,
  default actions, focus, text editing, script listeners through
  `bmux_web_api`). On native, script listeners live in `bmux_dom`'s listener
  lists and every event (host or script) goes through its dispatch
  (`Page::listen`, `dispatch_begin` / `dispatch_next` / `dispatch_finish` over
  `bmux_dom::Dispatcher`): capture / target / bubble, shadow retargeting and
  composed paths, passive defaults and `once` (`tests/native_events.rs`); the
  native page also mirrors focus and hover into
  `bmux_dom`'s element state (`Page::focus_changed` / `hover_changed`), so
  `:focus`, `:focus-within` and `:hover` restyle.

### Parity

Every suite runs on the simulator, Blitz and native: facade conformance,
scripts, the web platform essentials, libraries (Chart.js, D3, Mermaid) and the
framework gates (React 18, Preact and Vue TodoMVC, the router app), plus the
layout policy, islands and streaming tests on Blitz and native, and
native-only tests (`native_dom.rs`, `native_cssom.rs`, `native_input.rs`,
`native_paint.rs`). All pass.

Script-visible geometry intentionally differs from the cell backends: the
library and script suites take each backend's geometry (the native backend
reports the default 8px body margin and unsnapped boxes).

### Performance

`cargo test --release -p bmux_html --features native,blitz --test
bench_backends -- --ignored --nocapture`: median load + first layout and
relayout at a new width, on a shared machine under load (load average 12–19),
two runs:

| Page | Blitz load | Native load | Blitz relayout | Native relayout |
| --- | --- | --- | --- | --- |
| guide | 1.3–1.8 ms | 1.0–1.8 ms | 0.16–0.31 ms | 0.24–0.47 ms |
| dashboard | 0.85–1.7 ms | 0.86–1.7 ms | 0.11–0.22 ms | 0.17–0.35 ms |
| long-article | 0.90–1.9 ms | 0.81–1.5 ms | 0.14–0.28 ms | 0.17–0.34 ms |
| report | 1.1–1.4 ms | 0.94–1.5 ms | 0.13–0.19 ms | 0.19–0.32 ms |
| large (400 pages) | 227–395 ms | 154–179 ms | 67–102 ms | 93–107 ms |

Native loads are on par with Blitz for ordinary pages and well under it on the
large document. Restyle there went from about 156 ms to 31 ms (best of 12,
`profile_large_document` in `src/native/mod.rs`): the large document repeats
each page's `<style>` 100 times, and identical sheets now share one parse and
cascade only at their last position, so its `:has()` rule is matched once per
element instead of 100 times; styles are shared between all elements (and
pseudo-elements) with identical cascade inputs in a restyle, not only the last
32; `::marker`, `::placeholder`, `::backdrop`, `::first-line` and friends are
only styled where they can exist, and `::before` / `::after` only when a matched
rule sets `content`; rule-hash and bloom lookups no longer allocate. Before
this work the same table read 312 ms (Blitz) against 305 ms (native) on a
quieter machine. Relayouts stay 1.0–1.5× Blitz.

### Known gaps

* Structural changes (nodes inserted or removed, shadow roots, slot assignment,
  generated content appearing, replaced sizes, attributes that shape boxes such as
  `colspan` or `open`) rebuild the whole box tree: `bmux_layout` has no subtree
  rebuild yet. Within one block formatting context, in-flow blocks relay out
  together (`bmux_layout` caches formatting context roots only).
* Script geometry still lays out the cascade that includes the cell sheet
  (computed values use the page's own cascade); `line-height: normal` and
  widths follow the system fonts this machine has, which may differ from the
  fonts a browser elsewhere picks.
* Group opacity is applied per painted item (`bmux_layout` does not expose its
  stacking context tree to `bmux_paint` yet).
* Parse-time scripts report errors without stack traces.
* Video and frames are placeholders; SVG and canvas pixels still use resvg and
  vello.
