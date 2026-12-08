# bmux_html

HTML and CSS laid out on a terminal cell grid, behind replaceable engine seams
(`Dom` + `StyleEngine`, `LayoutEngine`, `Rasterizer`, `ScriptEngine`).

* `simulator`: deterministic in-memory backend for consumer tests.
* `blitz`: html5ever, Stylo and Taffy (through Blitz), measured in whole cells by a
  synthetic font built from BMUX cell geometry.
* `resvg`: inline SVG and images as raster islands.
* `complex-scripts`: dictionary line breaking for Thai and similar scripts.

`HtmlEngine::load(source, base, policy)` returns a `Document` (hosted on its own
worker thread) whose `layout(viewport)` produces a `LayoutSnapshot`. Paint it with
`bmux_html_view`.
