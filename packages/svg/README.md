# bmux_svg

An owned, pure-Rust SVG renderer for BMUX: SVG 1.1 and the static subset of SVG 2. It
replaces `resvg` / `usvg` / `tiny-skia` with BMUX's own crates:

- **XML**: `xml`, a small bounded XML 1.0 parser (namespaces, internal entities including
  markup, CDATA, character references; external entities ignored).
- **Inline SVG**: `Tree::from_dom` (feature `dom`) lowers an SVG subtree of a `bmux_dom`
  document into the same internal model.
- **Styling**: `bmux_css`'s syntax layer and selector engine: presentation attributes,
  `<style>` sheets (with `@media` screen rules), `style` attributes, `!important`, the
  `marker` and `font` shorthands, `inherit`, `currentColor` and every CSS Color 4/5 syntax
  `bmux_css` parses. `mix-blend-mode`, `isolation`, `mask-mode` and `background-color` are
  CSS-only (no presentation attribute), as in browsers.
- **Text**: `bmux_fonts` for CSS font matching (`fonts::FontDb` over a
  `bmux_fonts::system::FontDatabase`, or any `FontResolver`), per-character fallback,
  OpenType shaping and glyph outlines.
- **Rasterization**: `bmux_raster::path` (anti-aliased fills, stroking, compositing and the
  gradient shaders added for this crate) onto a premultiplied RGBA8 `Pixmap`; images decode
  through `bmux_raster` (PNG, JPEG, GIF, BMP) and `.svgz` through `bmux_deflate`.

No third-party runtime dependencies. All math that affects pixels goes through `libm`, so
output is deterministic across platforms.

## API

```rust
use bmux_svg::{Options, Pixmap, Transform, Tree, render};

let tree = Tree::from_str(svg_text, &Options::default())?; // or Tree::from_data(bytes, ..)
let size = tree.size();                                    // width() / height() in px
let mut pixmap = Pixmap::new(w, h);
render(&tree, Transform::scale(sx, sy), &mut pixmap);     // premultiplied RGBA8
let straight = pixmap.to_straight();                       // straight-alpha RGBA8
```

- `Tree::from_str(&str, &Options)`, `Tree::from_data(&[u8], &Options)` (UTF-8 / UTF-16 /
  gzip), `Tree::from_dom(&bmux_dom::Dom, NodeId, &Options)` (feature `dom`).
- `Tree::size()`, `Tree::view_box()`, `Tree::root()` (the resolved `tree::Group`),
  `Tree::node_by_id()`.
- `render(&Tree, Transform, &mut Pixmap)`; the transform maps the tree's pixel size.
- `Options`: `dpi`, `font_family`, `font_size`, `languages` (`systemLanguage`),
  `default_size`, `style_sheet` (an extra sheet, e.g. page CSS for inline SVG), `fonts`
  (`Option<Arc<dyn FontResolver>>`; text is skipped without one), `image_loader`
  (`Option<Arc<dyn Fn(&str) -> Option<Vec<u8>>>>` for non-`data:` hrefs), `limits`.
- `Limits`: element count (including `<use>` clones), nesting depth, `<use>` expansions,
  filter region pixels, image pixels and bytes, SVG-in-SVG image nesting, layer pixels.
  Exceeding the element or nesting limits is an `Error::ElementsLimitReached`; oversized
  filters, images and layers are skipped. Malformed input never panics.
- `tree`: the resolved render tree (groups with transform / opacity / blend mode / clip
  path / mask / filters, paths with fill and stroke, images) for callers that want to walk
  it.

## Migrating from resvg (as used in `packages/html`)

`packages/html/src/svg_raster.rs` maps one to one:

| resvg / usvg / tiny-skia | bmux_svg |
| --- | --- |
| `usvg::Options { fontdb, font_family, .. }` | `Options { fonts: Some(Arc::new(FontDb::diagram())), font_family, .. }` |
| `fontdb::Database` + `load_font_data` + `set_*_family` | `fonts::FontDatabase` + `load_font_data` + `set_generic_families`, wrapped in `FontDb::new`; `FontDb::diagram()` is exactly the bundled-diagram-font setup |
| `usvg::Tree::from_str(src, &opt)` | `Tree::from_str(src, &opt)` |
| `usvg::Tree::from_data(bytes, &opt)` | `Tree::from_data(bytes, &opt)` |
| `tree.size().width()` / `.height()` | `tree.size().width()` / `.height()` |
| `tiny_skia::Pixmap::new(w, h)` (u32, `Option`) | `Pixmap::new(w, h)` (usize, always succeeds) |
| `tiny_skia::Transform::from_row(sx, 0, 0, sy, tx, ty)` | `Transform { m: [sx, 0.0, 0.0, sy, tx, ty] }` |
| `resvg::render(&tree, ts, &mut pixmap.as_mut())` | `render(&tree, ts, &mut pixmap)` |
| `pixmap.take()` + manual un-premultiply | `pixmap.to_straight()` |
| `usvg::Error` | `Error` (`Display` for messages) |

`svg_markup.rs` keeps working: it serializes script-built SVG to markup, which
`Tree::from_str` parses. With the native DOM, `Tree::from_dom` can skip serialization.

## Coverage

Shapes (`rect` with `rx` / `ry` / `auto`, `circle`, `ellipse`, `line`, `polyline`,
`polygon`, `path` with the full path-data grammar including arcs and error recovery);
fill / stroke with every stroke property (`stroke-dasharray` with `pathLength`, miter
limits, caps, joins), `fill-rule`, `opacity` / `fill-opacity` / `stroke-opacity`,
`paint-order` (with markers), `visibility`, `display`, `shape-rendering`; `transform` in SVG
and CSS syntax with `transform-origin` (on shapes, groups, the root, paint servers and clip
paths); `viewBox` / `preserveAspectRatio`; nested `<svg>`, `<g>`, `<a>`, `<use>` (cycle-safe,
bounded), `<symbol>`, `<defs>`, `<switch>` / `systemLanguage` / `requiredExtensions`;
linear and radial gradients (spread methods, `gradientTransform`, `href` inheritance,
`fr`, `color-interpolation`), patterns (`viewBox`, both unit systems, nested and
recursive references), clip paths (`clip-rule`, nested clips, `clip-path` on children,
`objectBoundingBox`), masks (luminance and alpha, `mask-type`, `mask-mode`, nested masks,
`color-interpolation`), markers (`orient` with `auto-start-reverse`, `markerUnits`,
`viewBox`, overflow, context paints), `context-fill` / `context-stroke` from `<use>` and
markers, `<image>` (data URLs, loader callback, PNG / JPEG / GIF / BMP / SVG / SVGZ,
`preserveAspectRatio`, `image-rendering`), `<text>` / `<tspan>` / `<tref>` / `<textPath>`
(xml:space and white-space, x / y / dx / dy / rotate lists, text chunks with
`text-anchor`, `letter-spacing`, `word-spacing`, `dominant-baseline` and
`alignment-baseline` basics, `baseline-shift`, `text-decoration`, font matching with
fallback, variable `wght` / `wdth` axes, `font-feature-settings`, `font-kerning`,
`startOffset`, `side`), `mix-blend-mode` (all separable and non-separable modes),
`isolation`, and the root's `background-color`.

Filters: `feGaussianBlur`, `feOffset`, `feFlood`, `feComposite` (including arithmetic),
`feMerge`, `feColorMatrix`, `feBlend`, `feDropShadow`, `feComponentTransfer`,
`feMorphology`, `feTile`, `feImage` (elements and images), primitive subregions,
`primitiveUnits`, `color-interpolation-filters`, filter `href` inheritance, filter lists
and the CSS filter functions (`blur`, `drop-shadow`, `grayscale`, `sepia`, `saturate`,
`hue-rotate`, `invert`, `opacity`, `brightness`, `contrast`).

**Unsupported filters** (they produce transparent black, like an unknown primitive):
`feTurbulence`, `feConvolveMatrix`, `feDisplacementMap`, `feDiffuseLighting`,
`feSpecularLighting` (and `feDistantLight` / `fePointLight` / `feSpotLight`).
`BackgroundImage`, `BackgroundAlpha`, `FillPaint` and `StrokePaint` inputs are
transparent; `enable-background` is ignored.

Other known gaps: vertical writing modes and `glyph-orientation-*`; `textLength` /
`lengthAdjust`; bidi reordering beyond whole right-to-left runs; `font-variant`;
context paints with gradients / patterns are evaluated in the shape's space instead of the
context element's; filters on rotated or skewed content use axis-aligned kernels; WebP
images; CSS `@import` and geometry properties (`x`, `width`, `d`, ...) in CSS (SVG 1.1
behaviour, matching resvg); animation. Offscreen layers (opacity, clips, masks, filters)
are the size of the target pixmap.

## Conformance

`tests/resvg_suite.rs` renders a vendored subset of the resvg test suite
(`tests/resvg/`, see its README) and compares with the reference PNGs: a pixel differs
when no pixel in the reference's 3x3 neighbourhood is within 40 on every premultiplied
channel, and a test passes with at most 0.2% differing pixels. Results (release build):

| Category | Vendored subset | Full upstream suite |
| --- | --- | --- |
| shapes | 132 / 133 | 132 / 133 |
| structure | 212 / 215 | 266 / 272 |
| painting | 298 / 326 | 298 / 326 |
| paint-servers | 168 / 172 | 168 / 172 |
| masking | 111 / 112 | 111 / 112 |
| filters | 257 / 292 | 291 / 419 |
| text | 185 / 277 | 252 / 416 |
| **total** | **1363 / 1527 (89.3%)** | **1518 / 1850 (82.1%)** |

The references are resvg's own renderings, so a few "failures" are resvg behaviour that
differs from browsers (for example CSS Color 4 `rgba(... 50%)` renders black there).
Known failing areas: the unsupported filters above; text in vertical writing modes, with
`textLength`, and with sub-pixel glyph placement differences along `textPath`; resvg's
blur at filter-region edges; context paints with gradients inside `<use>`;
`mix-blend-mode: plus-lighter`.

`tests/resvg/passing.txt` lists the passing tests and guards against regressions (debug
builds check every eighth test, release builds all of them).

`tests/resvg_parity.rs` renders every `bmux_mermaid` SVG snapshot with resvg (configured
like `bmux_html`'s rasterizer) and with this crate: all 302 are within 0.5% differing
pixels (the largest difference is 0.07%). `packages/html/tests` has no SVG fixtures.

`tests/robustness.rs` covers deep nesting, `<use>` cycles and bombs, recursive paint
servers / clips / masks, hostile values and determinism.
