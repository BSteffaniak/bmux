# bmux_html

HTML and CSS laid out on a terminal cell grid, behind replaceable engine seams
(`Dom` + `StyleEngine`, `LayoutEngine`, `Rasterizer`, `ScriptEngine`).

The engine is fully owned and pure Rust: the native backend and every optional
part below are BMUX crates, with no third-party engine code.

Backends:

* `native` (the default to use; `HtmlEngine::native()`, also
  `HtmlEngine::default()`): the owned engine, see below.
* `simulator`: deterministic in-memory backend for consumer tests.

Optional parts:

* `bmux_js`: page scripts on the owned `bmux_js` engine, through
  `bmux_web_api`, bound only to the seam traits, so they run on any backend
  (the suites run them on the simulator and native). Events, forms, timers,
  observers, `fetch` / `XMLHttpRequest`, `localStorage`, and host bridge objects
  (`HtmlEngine::with_bridge`), with a heap bound and a CPU budget per turn
  (`ResourceLimits`). `HtmlEngine::set_script_code_cache_limit` bounds the
  process's compiled-script cache (192 MiB by default).
* `quickjs`: the same page scripts on QuickJS, the interim engine kept for
  comparisons. Each engine feature enables only its own engine: with both,
  scripts run on `bmux_js` and QuickJS is linked for comparisons only
  (`HtmlEngine::script_engine` says which runs).
* `scripts`: the script host both engines share; `bmux_js` and `quickjs` enable
  it, and on its own it runs nothing.
* `svg-raster`: inline SVG and SVG images drawn by `bmux_svg` as raster
  islands; implies `native` (the backend that rasterizes them).
* `canvas`: scripted `<canvas>` (Canvas 2D) drawn by `bmux_canvas`, on
  whichever engine is enabled (it enables none itself).

Raster images (PNG, JPEG, GIF, BMP, WebP) decode through `bmux_raster`.

`HtmlEngine::load(source, base, policy)` returns a `Document` (hosted on its own
worker thread) whose `layout(viewport)` produces a `LayoutSnapshot`. Paint it with
`bmux_html_view`. Input goes to `Document::dispatch`; `Document::tick` drives
timers and animation frames. `HtmlEngine::load_response` also takes the
document's response headers (CSP, `Referrer-Policy`).

Every `Document` call is a round trip to the worker (about 15 µs; a cold TodoMVC run makes
73, about 1% of its wall time and 0.3% of its cycles). A same-thread mode, where the host
thread runs the page itself, is a possible future configuration for hosts that want one
thread per tab; the worker stays the default for isolation and its large stack.

## Owned stack

| Stage | Crate |
| --- | --- |
| HTML parsing | `bmux_html_parser` |
| DOM | `bmux_dom` |
| CSS cascade and computed values | `bmux_css` |
| Text (segmentation, bidi, shaping, cell metrics) | `bmux_text`, `bmux_fonts`, `bmux_unicode_segmentation` |
| Layout | `bmux_layout` |
| Paint (cell projection and pixel raster) | `bmux_paint` |
| SVG | `bmux_svg` |
| Canvas 2D | `bmux_canvas` |
| Raster images | `bmux_raster` (`bmux_gif`) |
| Fetch (CORS, CSP, MIME sniffing, policy) | `bmux_web_fetch` over `switchy_url` and friends |
| Web platform bindings | `bmux_web_api` |
| JavaScript | QuickJS (interim), `bmux_js` |

## Networking

Every subresource and script request goes through `bmux_web_fetch` (`assets.rs`):

* Page assets under the document's directory (the host's `bmux-page:` scheme,
  other host schemes, and a `file:` document's siblings and subdirectories) are
  answered by the host's `AssetResolver` with a MIME type from their extension.
  Other `file:` URLs are refused unless the host supplies a `FetchHost` that
  reads them.
* `http(s)` requests the page policy permits (`NetworkPolicy`, enforced as a
  fetch request filter: assets under the document's directory are page assets,
  not network requests) go to the host's transport
  (`HtmlEngine::with_network(NetworkHooks { transport, host, config })`, for
  example `bmux_web_fetch`'s `SwitchyTransport`), or without one to the
  `AssetResolver`, whose responses are treated as CORS-permitted.
  `NetworkHooks::streaming` gives scripts responses while they come, `EventSource` included, and
  `NetworkHooks::sockets` opens `WebSocket`s; without them a script waits for whole responses, and
  sockets and event streams fail.
* Elements fetch with their destination (images, stylesheets, scripts) and
  their `crossorigin` attribute (`cors` mode, with credentials only for
  `use-credentials`), so CSP (response headers, and `<meta http-equiv>` in
  `<head>` from the point the parser inserts it), mixed content, MIME sniffing
  and opaque response blocking apply; `max_asset_bytes` bounds bodies. The first
  `<base href>` sets the base URL unless `base-uri` refuses it.
* Scripts' `fetch()` and `XMLHttpRequest` send any method, headers and body
  through `PageFetcher::fetch_script`: the request header guard, CORS preflights
  and filtered headers, CSP `connect-src`. Page assets on the host's own schemes
  are same-origin to the page. CSP governs inline `<script>` and `<style>`
  (nonces, hashes, `'unsafe-inline'`), `style=""` (but not CSSOM writes),
  event handler attributes (`script-src-attr`, hashes with `'unsafe-hashes'`),
  `eval` / the function constructors / string timers (`'unsafe-eval'`; refused
  ones throw `EvalError`) and form submission (`form-action`).
* CSP violations (enforced and report-only, from fetches and from those checks) fire
  `securitypolicyviolation` (`SecurityPolicyViolationEvent`) at the element that caused
  them (inline `<script>` and `<style>`, event handler and style attributes, a form) or
  the document, with `sourceFile` (the document for inline content, the calling script
  and its line and column for `eval`), and are reported to the policy's `report-to`
  endpoint (from the response's `Reporting-Endpoints`) or `report-uri` URLs through the
  document's fetch, with the response's status (`DocumentResponse::status`), at most 100
  per document and each distinct report once per endpoint. Hosts still see every
  violation through `FetchHost::report_violation`. A response's CSP `sandbox` without
  `allow-scripts` stops scripts, and without `allow-forms` form submission.
* String compilation goes through the engine's compile hook
  (HostEnsureCanCompileStrings / HostGetCodeForEval) on `bmux_js`: report-only
  `'unsafe-eval'` violations are reported, enforced ones throw `EvalError`, and `eval`
  is never wrapped (direct eval keeps its scope). QuickJS has no such hook: there
  `eval` and the function constructors are wrapped once a policy refuses strings or
  requires Trusted Types, and report-only `'unsafe-eval'` is not reported.
* Trusted Types (`require-trusted-types-for 'script'`, `trusted-types` with names, `*`,
  `'allow-duplicates'` and `'none'`): `trustedTypes`, policies, `TrustedHTML` /
  `TrustedScript` / `TrustedScriptURL`, the default policy, and the sinks `innerHTML`
  and `outerHTML` (elements and shadow roots), `insertAdjacentHTML`, `document.write` /
  `writeln`, `Range.createContextualFragment`, `script.src` / `text` / `textContent`,
  `setAttribute` for event handlers, `script src` and `iframe srcdoc`, string
  `setTimeout` / `setInterval`, and `eval` / the function constructors (a
  `TrustedScript` evaluates on `bmux_js`). The API is compiled on first use. Not covered:
  `DOMParser` (the platform has none yet), a script's `innerText` reported under its own
  sink name (it goes through `textContent`), and source positions for inline content (the
  parser keeps none).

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
* **Style.** The UA sheet, the cell sheet (`cell_sheet.rs`),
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
  `::before` / `::after` (strings, `attr()`, nested quotes with `quotes`,
  `counter()` / `counters()` with `counter-reset` / `-increment` / `-set`, scoped
  by style containment; `list-item` keeps HTML's ordinals),
  closed `<details>` showing only their summary, images (decoded by
  `bmux_raster`, SVG images sized from their root), inline SVG, canvas, video /
  iframe (without a frame document) / embed / object placeholders, and form controls with intrinsic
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
  uses (`src/native/fonts.rs`). SVG text, canvas text and script measurement
  (`measureText`, `getBBox`, `getComputedTextLength`) select faces from the same
  page fonts (`src/fonts.rs`) and shape with them, so measured text is the text
  painted;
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

### Scrolling

The host scrolls the document; the document scrolls its scroll containers
(CSS Overflow 3, CSSOM View).

* **Root scroller.** The viewport is the root scroller, and the host owns it:
  it scrolls its view over `LayoutSnapshot::rows` / `cols`. The root element's
  `overflow`, or the body's when the root's is `visible`, propagates to the
  viewport (that element then neither clips nor scrolls), so the common
  `html, body { height: 100% } body { overflow: auto }` app shell is one
  viewport tall rather than an empty scroller. A propagated `hidden` / `clip`
  keeps the document to the viewport along that axis.
* **Document extent.** `rows` and `cols` (and the bands) cover only the root
  scroller's scrollable overflow: content clipped by an `overflow: hidden |
  clip | auto | scroll` element does not extend the document. Boxes, rules,
  text runs and islands carry their clip, link hit rectangles take only their
  shown cells, and hit tests respect clips.
* **Scroll containers.** Every other element with `overflow` other than
  `visible` / `clip` is a scroll container whose offset the document keeps
  (in CSS px, clamped to its scrollable overflow; the painted layout shows it
  in whole cells). `LayoutSnapshot::scroll_containers` lists them outermost
  first with their scrollport, clip, offset and extent in cells and which
  axes the user may scroll (`auto` / `scroll`; `hidden` scrolls only from
  scripts), so hosts can draw scrollbars and route wheel turns. Scrolling
  moves the latest layout's layers without laying anything out or building
  its display list again, then projects what the scrolled containers show:
  painted items a clip hides entirely are left out of the snapshot (focus
  targets, anchors and links still cover the whole document).
* **Whole-document queries.** `Document::snapshot(SnapshotRequest)` paints what
  a request asks of the latest layout, hidden items included, with the
  containers as they are or all at offset zero (`SnapshotOffsets::Origin`,
  where nothing is scrolled off the canvas): the whole document
  (`SnapshotRequest::whole`), a band of document rows (`band`), the list markers
  (`markers`, which extraction reads), the runs of the blocks whose text may hold
  a search (`containing`), or the whole document's links, anchors and focus
  targets (`metadata`). Only the fragments the request needs are built and
  projected: text requests read an index of the laid-out texts (one per inline
  formatting context, kept with the layout), and metadata requests build only
  the fragments whose items may add metadata (`bmux_paint::realize_metadata`)
  and keep their answer until the next layout or scroll. `SnapshotRequest`
  (in `bmux_html_models`) is non-exhaustive and versioned
  (`SnapshotRequest::VERSION`) so requests can grow. `Document::find_all`
  searches all of the document's text, including text containers scrolled away
  or clip, and gives each match the container offsets that reveal it;
  `Document::reveal_match` applies them. `snapshot::find` (and
  `Document::find`) search only what a snapshot shows. On the 20 000 element
  root-scrolled page (`bench_pages bench_queries`), a search that matches once
  takes about 1 ms (8 ms right after a layout at a new width, which indexes the
  texts; 20–50 ms before), and focus steps, anchors and `links_in` take about
  3 ms after such a layout and 20–50 µs after that (1.5–5 ms before); with a
  root window the first metadata query after a new width builds the metadata
  fragments the window did not paint (about 15–20 ms on a loaded machine, 22 M
  instructions in `bench_layout`; 31–34 ms and 35 M before display list builds
  looked their memo up by slot and refreshed metadata-below only where it
  changed).
* **Print.** `Document::paginate(PrintSetup)` lays the document out for paged
  media: styles are computed for `print` (so `@media print` sheets apply and
  `screen` ones do not), the content is fragmented onto pages
  (`bmux_layout::LayoutTree::paginate_with`: forced and avoided breaks,
  orphans / widows, cloned decorations, repeated table headers) whose boxes come
  from the document's `@page` rules (size, margins, `:first` / `:left` /
  `:right`, named pages via `page`), with the setup's page size and margins
  where they say `auto` (`PrintSetup::a4`), and each page comes back as a
  `PrintedPage` painted to cells (`LayoutSnapshot`) with its size, margins,
  name and side. Page-margin boxes (`@top-center { content: "…" }`, with
  `counter(page)` and `counter(pages)`) are sized from their content and share
  their side as CSS Paged Media §5.3 does, take their rules' `color`,
  `background-color`, `font-weight`, `font-style`, `text-align`,
  `vertical-align`, padding and borders, and print their content wrapped in
  them. With `PrintSetup::raster` each page also comes back in pixels
  (`bmux_paint`'s rasterizer), its images decoded and drawn as screenshots draw
  them and its page-margin boxes drawn over it. The screen styles and layout
  come back on the next layout.
* **Wheel.** `InputEvent::Wheel` fires `wheel` at the element under the
  pointer; unless a listener cancels it, the nearest scroll container around
  that element that can move that way scrolls (per axis, chaining outwards at
  the edges). What none takes comes back as
  `DispatchOutcome::unconsumed_scroll`, and the host scrolls the document by
  it; a cancelled wheel scrolls nothing.
* **Keyboard scrolling.** `InputEvent::Scroll { point, delta_cols,
  delta_rows, granularity }` (`Line`, `Page` = the scrollport less two rows,
  `Document` = to the start or end) scrolls the containers under `point`, or
  without a point the focused element's, then the *main scroller*: when the
  document itself does not overflow the viewport, the largest visible scroll
  container that can move that way. The rest is `unconsumed_scroll`, in the
  same granularity, for the host's view.
* **Revealing elements.** Moving focus (`InputEvent::Focus`, `focus()`),
  fragment links, `Document::scroll_to_anchor` and `scrollIntoView` scroll
  each container around the element (innermost first, CSSOM View
  alignment), and report the element's box after that as
  `DispatchOutcome::reveal` (or the return value, or `Document::take_reveal`
  outside dispatch) for the host to show: the root scroller's part.
* **Scripts.** `scrollTop` / `scrollLeft` (get and set), `scrollTo`,
  `scrollBy`, `scroll`, `scrollIntoView`, `scrollWidth` / `scrollHeight`,
  `clientWidth` / `clientHeight` and `getBoundingClientRect` follow the
  container offsets; `scroll` events fire at containers that moved (not
  bubbling) after each dispatch, tick or evaluation. The root element's
  client size is the viewport; the document's own scroll position (the
  host's) reads 0, and `window.scrollTo` does nothing.

Host contract: lay the document out again whenever a dispatch, tick or
`scroll_to_anchor` reports dirty (scrolling reports `Dirty::PAINT`); scroll
the view by `unconsumed_scroll`; show `reveal`. `bmux_html_view`'s
`HtmlViewState::scroll_request` applies an unconsumed request to a view.
`tests/native_scroll.rs` replicates the bmux.dev docs shell.

### Progressive frames and `content-visibility`

With a root window (`set_root_window`), a layout stops the root's flow below the
window and its margin, and `content-visibility: auto` contents off the window
skip layout (CSS Contain 2 §4). What a frame shows is always right:

* Contents are relevant to the user, and lay out, when near the window, focused,
  selected, in the top layer, `:target`, or being revealed (`keep_relevant`, from
  `reveal_target`, `reveal_match` and `scrollIntoView`) until the window moves on.
  A layout whose skips changed lays out again (up to three passes) before it
  returns.
* Whole-document queries (find, focus navigation, anchors, links, full snapshots)
  lay skipped `auto` contents out first; `hidden` contents stay out of all of them.
  `tests/whole_document.rs` checks every such query against an unwindowed page.
* Last remembered sizes (CSS Sizing 4 §6.4) are taken from every layout that laid
  an element with `contain-intrinsic-size: auto …` out with its contents, and
  dropped once it no longer says `auto`, so skipping never moves what follows.
* `contentvisibilityautostatechange` fires after layouts with the net change since
  the last one.
* Absolutely positioned boxes placed against a containing block cut short by the
  stop (a `bottom` inset, percentages of its height) are not painted or hit until
  the layout that places them (`FragmentFlags::provisional`); vertical documents
  lay out whole.

### Frames

A frame document (an `<iframe>`'s, created by the web platform's frames; see
`bmux_web_api`'s `frames.rs`) is a page of its own: its host shows it with
`LayoutEngine::attach_frame(iframe, Subdocument { id, page })`, giving it a
`FrameId` unique in the page tree. The frame lays itself out incrementally for
a viewport the size of its `<iframe>`'s content box; the page owns the frame's
root scroll and composes the frame's latest snapshot into its own
(`bmux_html::frames`), so nothing of the page's layout or paint is redone when
only a frame changes:

* **Ids.** Frame items carry their frame in the top 12 bits of their node and
  island ids (`NodeId::in_frame`, `NodeId::frame`, `NodeId::local`; the same on
  `IslandId`). DOM generations stay below 2^20 so a document's own ids never use
  them. Frames of frames keep the ids their frame page gave them.
* **Painting.** Boxes, rules, runs and islands of the frame move to the content
  box less the root scroll, clipped to it (and to the clips around the
  `<iframe>`), and go into the page's lists right after the `<iframe>`'s own
  items, at its place in CSS paint order (`CellPainter::paint_marking` notes
  where), so content stacked over the `<iframe>` paints over the frame. Links
  (with run and island link indexes renumbered), anchors and scroll containers
  are appended. The `<iframe>` itself is listed as a scroll container: its
  content box, the frame's root offset and its document's extent.
* **Focus order.** A frame's focus targets go, in the frame's own order, where
  its `<iframe>` is in the page's sequential focus navigation (as a target with
  `tabindex` 0), in the snapshot and in whole-document queries, so
  `focus_step` enters and leaves frames in order.
* **Scrolling.** A frame's root is one of the page's scroll ports (the
  `<iframe>`'s), and a frame node's scroll chain is the frame's panes, then its
  root, then the page's around the `<iframe>`: wheel and keyboard scrolling
  over a frame and the reveals of `find_all`, `anchor` and `focus_step` scroll
  frame panes and roots and chain on to the page (overscroll behavior: auto).
* **Queries.** Whole-document snapshots (`Document::snapshot`) hold the
  frames' whole documents, so `find_all`, `focus_step`, `anchor` and `links_in` see their
  content. `hit_test`
  descends into frames and returns namespaced nodes; `frame_at(point)` gives
  the frame, its `<iframe>` and the cell in the frame document; frames of frames
  are found by asking the frame's page in turn. `island_content` serves frame
  islands. `scroll_frame(iframe, cols, rows)` moves a frame's root.
* **Changes.** A page needs layout (or paint) when a frame does.

`Document::frames`, `Document::frame_at` and `Document::scroll_frame` expose
these to hosts. Input routing into frames (dispatching to the frame document,
wheel chaining into `scroll_frame`) is the frames owner's: the page dispatches
events to its own document.

### Suites

Every suite runs on the simulator and native: facade conformance, scripts, the
web platform essentials, fetch, libraries (Chart.js, D3, Mermaid) and the
framework gates (React 18, Preact and Vue TodoMVC, the router app), plus the
layout policy, islands, `file:` pages and streaming tests and native-only
tests (`native_dom.rs`, `native_cssom.rs`, `native_input.rs`,
`native_paint.rs`, `native_events.rs`, `native_shadow.rs`,
`native_scroll.rs`). All pass.

Script-visible geometry intentionally differs between backends: the library
and script suites take each backend's geometry (the native backend reports the
default 8px body margin and unsnapped boxes).

The Blitz backend (html5ever, Stylo, Taffy, Parley), resvg and `vello_cpu` were
removed once the native engine and the owned SVG and canvas crates reached
parity: `bmux_svg` keeps all 302 Mermaid snapshots within 0.5% of resvg's
pixels, and `bmux_canvas` draws the Chart.js trace within 0.21/255 of
`vello_cpu` on average.

### Performance

`cargo test --release -p bmux_html --features native --test bench_backends --
--ignored --nocapture` prints the median load + first layout and relayout at a
new width for the streaming fixtures and a 400-page document. Before Blitz was
removed, on a shared machine under load, native loads were on par with Blitz
for ordinary pages (about 0.8–1.8 ms) and well under it on the large document
(154–179 ms against 227–395 ms), with relayouts 1.0–1.5× Blitz's.

Restyle on the large document went from about 156 ms to 31 ms (best of 12,
`profile_large_document` in `src/native/mod.rs`): the large document repeats
each page's `<style>` 100 times, and identical sheets now share one parse and
cascade only at their last position, so its `:has()` rule is matched once per
element instead of 100 times; styles are shared between all elements (and
pseudo-elements) with identical cascade inputs in a restyle, not only the last
32; `::marker`, `::placeholder`, `::backdrop`, `::first-line` and friends are
only styled where they can exist, and `::before` / `::after` only when a matched
rule sets `content`; rule-hash and bloom lookups no longer allocate.

A page keeps its latest layout at one other viewport width while the document
does not change (`Laid::shows`), so going back to that width (a terminal
resized and back) reuses its fragment tree, display list and cell cache:
`bench_pages bench_relayout` alternating 120/100 columns on the 20 000 element
docs page went from 87 ms to 0.08 ms. A layout at a width not seen before lays
out, syncs and paints the whole document (about 200 ms there; on the
root-scrolled 20 000 element page 180 ms, from 280 ms before display items and
cell projections were kept in arenas and the build memo moved between widths:
`bench_layout` counts 491 M instructions and 249 K allocator calls per step,
from 605 M and 437 K).

#### Layout and paint gate (`bench_layout`)

`tests/bench_layout.rs` counts what layout and paint cost in instructions
retired and allocator calls (`bmux_bench`'s per-thread `InstructionCounter`,
inherited by the threads a layout starts, and `CountingAllocator`), which
machine load does not move, per page and case: a layout alternating between two
widths and at a new width on the docs page, synthetic docs pages of 2 000 and
20 000 elements, a 20 000 element page the root scrolls and its
`content-visibility` variant, each whole and against a root window, and
whole-document queries (find, focus steps, anchors, `links_in`) cold after a
new width and warm. Each case also splits its counts by stage (layout, fragment
tree, display items, projection, metadata and the rest), from stage boundaries
`bmux_layout::probe` reports to a hook only benchmarks install.

```sh
cargo test --release -p bmux_html --features native --test bench_layout -- --metrics
cargo test --release -p bmux_html --features native --test bench_layout -- --check-baseline
cargo test --release -p bmux_html --features native --test bench_layout -- --update-baseline
cargo test --release -p bmux_html --features native --test bench_layout -- --wall
```

`--check-baseline` fails when a case's instructions or allocator calls per step
grow more than 3% (and by more than 200 K instructions or 200 calls, the noise
of the smallest cases) over `tests/bench/baseline-layout.txt`; stage lines are
reported, not gated. Layout and paint changes run it before landing, with the
script engines' gates (`bench_engines --check-baseline`), and refresh the
baseline with `--update-baseline` when they improve the counts. `--wall`
prints wall-clock medians of the same steps (not a gate).

Page turns against QuickJS (the engine performance plan's G1 speed criterion; not a gate):
`bench_engines --turns` loads each page (a blank page, the TodoMVC apps, the router app,
the virtual list, chart.js, d3 and mermaid), runs its scripts on the first layout, settles
its timers and animation frames, lays it out and paints it again, and closes it. A cold turn
is the first in a fresh process (parse and compile included); a warm turn is a second
document of the same page in that process (code caches populated), a third turn loads what
the second offered the cache (one-time work of the second setup such as freezing the shared
atom base done), and a fourth turn is the process's steady state (on `bmux_js`, documents
set up from the realm image of the prelude's definitions the third captured). Each run of
each page
is a fresh child process, and `--other` interleaves the children of the same bench built
with the other engine, run by run, so both share the machine's load. It reports medians of
wall time, user-space cycles and instructions (all threads of the turn, counted once the
document's thread has ended) per page, turn and engine, their ratios (this build over the
other) and their geomean per kind.

```sh
# the QuickJS build of the bench: note the path of the executable it prints
cargo test --release -p bmux_html --features native,quickjs --test bench_engines --no-run
# bmux_js against it: 9 runs (the default) of every page, or `--runs N`, `--filter react`
cargo test --release -p bmux_html --features native,bmux_js --test bench_engines -- \
    --turns --other target/.../release/deps/bench_engines-<hash>
```

`--phases` (same options; 5 runs by default) splits each page's warm turn by phase:
instructions and cycles per phase, each phase's own (what a phase nested in it did is the
nested one's), medians per engine. The phases come from hooks only benchmarks install:
`bmux_web_api::probe` (making the document, the platform, the prelude, running the
document's scripts, ticks, teardown), `bmux_js::probe` through it (getting a script's code
from the code cache or compiling it, decoding a cached function body or compiling a lazy
function on its first call, running script code) and `bmux_layout::probe` (layout, fragment
tree, display items, projection, metadata). QuickJS has no engine phases, so its script work
shows in the host phases.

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
* Video is a placeholder; frames show only once the web platform created them
  (pages with scripts, `bmux_js`). Wheel events fire at frame nodes through the
  page's dispatch; dispatching into the frame document is the frames owner's.
* Scroll containers scroll instantly (no smooth scrolling, `scroll-snap`,
  `scroll-padding` / `scroll-margin` or `scrollend`), and `overscroll-behavior`
  does not stop scroll chaining. Scripts cannot read or set the host's
  document scroll position.
* CSP: on the simulator, inline `<style>` and `style=""` are not checked
  (native checks them); style attribute violations are not reported to the
  host (they are enforced). `<base href>` is read when parsing pauses, after
  parsing and before each script, not on every DOM change.
* SVG text measurement reads font longhands (attributes, inline styles and the
  SVG's own `<style>` rules), not the `font` shorthand.
* Trees may be of any depth, but only so much of one is shown: the parser nests
  elements at most 512 deep (deeper ones become siblings, as in browsers),
  layout gives elements boxes down to 600 levels (deeper ones have none of
  their own and lay out as `display: contents`, so their text still shows, in
  the box above), and an inline SVG is drawn down to 128 levels below its
  `<svg>` (deeper shapes are left out).
