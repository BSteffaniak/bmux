# bmux_paint

Painting for BMUX's owned web engine (`docs/engine-plan.md` in trowser): a backend-neutral
display list built from a `bmux_layout` fragment tree, with two outputs. No third-party
dependencies.

## Display list

`build(tree, source)` walks the fragment tree in CSS paint order (stacking contexts, CSS 2.1
Appendix E, from `FragmentTree::paint_order`) and emits, in CSS px with each item's scroll
clip and group opacity:

* `Box`: background (translucent colours composited over ancestors), border edges with used
  widths and line styles, corner radii, table role (tables and cells, for joined grids),
  anchors, focus roles and fieldset legends.
* `Text`: one item per text fragment with its baseline, source range, decorations propagated
  from ancestors, monospace from code-like ancestors, inline background, link, anchors and
  ellipsis clipping.
* `Control`: form control values, placeholders, range sliders and embedded-content labels.
* `Island`: images, SVG roots and canvases painted from pixels.
* `Outline`: authored outlines and the focused element's focus ring.

Everything document-specific (styles of elements and pseudo-elements, semantics, replaced
content) comes from the `PaintSource` trait; `bmux_html`'s native backend implements it over
`bmux_dom` and its prepared `bmux_css` styles (`packages/html/src/native/paint.rs`).

## Outputs

* **Cell projection** (`cells::project`): snaps the list to the terminal grid as a
  `bmux_html_models::LayoutSnapshot`: borders take one cell and join, thin filled boxes become
  lines, table cell borders become rules on one grid with the table frame, text splits into
  grapheme clusters with cell widths (tabs, soft hyphens, hanging spaces), controls and
  islands land in their content boxes, overflowing clipped lines end in an ellipsis, and link
  regions, focus targets and anchors take the painted cells.
* **Pixel raster** (`raster::rasterize`, feature `raster`): draws the list into a
  `bmux_raster` `Pixmap` with the shared anti-aliased path rasterizer: backgrounds (rounded
  corners), solid / double / dashed / dotted borders, `bmux_fonts` glyphs of the bundled
  diagram face with decorations, sliders, island pixels (`IslandPixels`, nearest-neighbour
  scaled) or a placeholder frame, outlines and focus rings, each with its clip and opacity.
  `bmux_html`'s `Document::screenshot` uses it.

## Known gaps

* Group opacity multiplies into each item's alpha instead of compositing a layer per stacking
  context (`bmux_layout` does not expose its stacking context tree yet).
* Text in the raster path uses one face with no shaping or font matching; glyphs are squeezed
  to the fragment's laid-out width.
* Transforms, filters, box shadows, gradients (painted as their average colour), background
  images and `mix-blend-mode` are not painted.
