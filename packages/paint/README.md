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
  ellipsis clipping; a vertical line's text carries how it sets its glyphs (`VerticalText`:
  its `text-orientation`, CSS Writing Modes 4 §5.1).
* `Control`: form control values, placeholders, range sliders and embedded-content labels.
* `Island`: images, SVG roots and canvases painted from pixels.
* `Outline`: authored outlines and the focused element's focus ring.

Items sit in the coordinates of their fragment tree layer (the document, a scroll
container's content, a fixed or sticky box), with their clip as a node of the tree's clip
chains, so one list stays valid at every scroll offset: scrolling moves layers, it does not
rebuild the list. Each layer keeps a `RowIndex` (`bmux_layout::index`, re-exported) of its items by the rows of layer px they
span (fixed 256 px bands, with page-tall items kept aside), so painting a scrolled layer
reads only what its clip may show. The list also records the items that add snapshot
metadata wherever they are (focus targets, anchors, links) and the table cells that draw
grid lines.

Everything document-specific (styles of elements and pseudo-elements, semantics, replaced
content) comes from the `PaintSource` trait; `bmux_html`'s native backend implements it over
`bmux_dom` and its prepared `bmux_css` styles (`packages/html/src/native/paint.rs`).

Builds keep what they derive from the document per element (semantics, the converted
style, the table role) and per text run (style, background, link, anchors) while
`PaintSource::memo_epoch` holds and no fragment was marked dirty, and a list for a new
layout at another width takes them over from the previous list (`DisplayList::inherit`
moves them, and going back to that width's layout hands them back,
`DisplayList::reclaim`): such a build reads geometry alone. A list keeps every
fragment's items in one vector (a range each, `DisplayList::items_of`), packed when
replaced ranges make up half of it, so building items allocates nothing per fragment.

## Outputs

* **Cell projection** (`cells::project`): snaps the list to the terminal grid as a
  `bmux_html_models::LayoutSnapshot`: borders take one cell and join, thin filled boxes become
  lines, table cell borders become rules on one grid with the table frame, text splits into
  grapheme clusters with cell widths (tabs, soft hyphens, hanging spaces), controls and
  islands land in their content boxes, overflowing clipped lines end in an ellipsis, and link
  regions, focus targets and anchors take the painted cells. Cells cannot turn glyphs: a
  vertical line's text stacks upright, one grapheme per row down the fragment and centred
  across it (wide graphemes two columns), right-to-left runs bottom up; `bmux_html`'s cell
  measurers lay vertical text out the same way (`TextEngineMeasurer::all_upright`), so
  every grapheme has its row. Layers are placed where the
  tree's scroll offsets put them: a layer moved by whole cells (scroll container offsets are
  kept in whole cells) is snapped in its own coordinates and shifted by whole cells, so
  scrolling never changes how an item snaps. Painted items a clip hides entirely (no row in
  common with it) are left out, so a scrolled container costs what it shows; focus targets,
  anchors and links still cover the whole document. `cells::node_rects` gives the cells a
  node paints (node rectangles and hit tests).
  The first paint of an item that replaced one (a relayout rebuilt it), or of a new
  painter, moves its text runs into the snapshot instead of copying them, leaving its
  cached projection hollow until a later paint uses it again.
  `cells::CellPainter` keeps each item's projection (in one arena of entries and ops
  for the whole document, packed like the list's items) as replayable ops (cells, runs, rules,
  link and focus geometry, with clips applied on replay) and shifts them by whole cells
  while its layer scrolls, so a scroll step projects only newly exposed items (or items
  touching the canvas's top or left edge, where projection clamps, or depending on another
  layer). `cells::project_all` projects the whole document, hidden items included, and
  `cells::project_fragments` only some fragments of it (a band of rows from
  `cells::fragments_on_rows`, the text fragments `query::TextIndex` picks for a
  search or for list markers), for whole-document queries; `realize_metadata`
  builds only the stale fragments whose items may add metadata (it remembers, per
  key, which do).
* **Pixel raster** (`raster::rasterize`, feature `raster`): draws the list into a
  `bmux_raster` `Pixmap` with the shared anti-aliased path rasterizer: backgrounds (rounded
  corners), solid / double / dashed / dotted borders, `bmux_fonts` glyphs of the bundled
  diagram face with decorations, sliders, island pixels (`IslandPixels`, nearest-neighbour
  scaled) or a placeholder frame, outlines and focus rings, each with its clip and opacity.
  Vertical text runs down its fragment: glyphs set upright (`bmux_text::vertical`) stack
  by their vertical advance with the em box centred on the line, the others are turned a
  quarter clockwise about it.
  `bmux_html`'s `Document::screenshot` uses it, with the layers at their scroll offsets.

## Known gaps

* Group opacity multiplies into each item's alpha instead of compositing a layer per stacking
  context (`bmux_layout` does not expose its stacking context tree yet).
* Text in the raster path uses one face with no shaping or font matching; glyphs are squeezed
  to the fragment's laid-out width.
* Vertical text draws no decorations in the raster path, and `text-combine-upright` is not
  painted (nor laid out).
* Transforms, filters, box shadows, gradients (painted as their average colour), background
  images and `mix-blend-mode` are not painted.
