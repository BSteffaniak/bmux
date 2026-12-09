# bmux_html_view

Paints a `bmux_html` `LayoutSnapshot` into a BMUX `PaintCx`.

* Text paints at the snapshot's cell columns and widths; borders and table grids
  join through a junction-aware line canvas (rounded corners where a radius meets
  single lines; heavy edges meet light ones in mixed-weight glyphs).
* Translucent page colors blend with the base style's background when it is a known
  color.
* The view paints over the host's canvas without repainting it: text and line cells
  the page leaves uncolored keep the background beneath them, so text inside a
  colored box (a pill, a card, a flex item) sits on that box's color. Neither the
  base style's background nor one inherited from an enclosing host is repainted;
  the base background is the canvas color the host has already painted.
* Raster islands become image contributions when the host shows images and
  supplies pixels (`HtmlView::visible_islands` says what to rasterize); otherwise
  alt text, the figure caption, or a labelled box is drawn.
* Hit regions (links, focus targets), selection runs and scrolling derive from the
  same snapshot. Only row bands inside the visible clip are painted.

Scroll position and focus are caller-owned (`HtmlViewState`).

Render a file for manual checks:

```sh
cargo run -p bmux_html_view --example render_html -- page.html 80
```
