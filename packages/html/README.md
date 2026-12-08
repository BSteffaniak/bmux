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

`HtmlEngine::load(source, base, policy)` returns a `Document` (hosted on its own
worker thread) whose `layout(viewport)` produces a `LayoutSnapshot`. Paint it with
`bmux_html_view`. Input goes to `Document::dispatch`; `Document::tick` drives
timers and animation frames.
