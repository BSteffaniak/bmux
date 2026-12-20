# bmux_canvas

An owned, pure-Rust implementation of the HTML Canvas 2D rendering context model
(`CanvasRenderingContext2D`, `Path2D`, `CanvasGradient`, `CanvasPattern`,
`ImageData`, `TextMetrics`): the drawing state machine, without script bindings.
Geometry is rasterized by `bmux_raster::path`, colours and the `font` / `filter`
values are parsed by `bmux_css`, and text is shaped and outlined by `bmux_fonts`.
It has no third-party dependencies and is meant to replace `vello_cpu` for
canvases.

## Model

`Canvas2d` owns a premultiplied RGBA8 bitmap (`surface()`, a
`bmux_raster::path::Pixmap`) and the context. Drawing is immediate: every call
runs the HTML Standard's drawing model and updates the bitmap.

1. The shape (fill, stroke outline, text outlines or the `drawImage` rectangle)
   is rasterized to coverage in device space and painted with the fill or
   stroke style into a floating-point premultiplied layer.
2. `filter` functions run on the layer.
3. When shadows are drawn, the shadow (the layer's alpha in `shadowColor`,
   offset, blurred with σ = `shadowBlur` / 2) is composited first.
4. `globalAlpha` scales both; each is composited with
   `globalCompositeOperation` through the clipping region (an 8-bit coverage
   mask). Operators that change the destination where the source is
   transparent (`copy`, `source-in`, `source-out`, `destination-in`,
   `destination-atop`) composite over the whole clipping region.

| Area | API |
| --- | --- |
| State | `save` / `restore` (stack), `reset`, `resize`, `revision` |
| Transforms | `scale`, `rotate`, `translate`, `transform`, `set_transform`, `reset_transform`, `get_transform` (`Matrix`) |
| Compositing | `global_alpha`, `global_composite_operation` (`clear`, all Porter-Duff operators, `lighter`, `copy`, the separable and non-separable blend modes) |
| Smoothing | `image_smoothing_enabled`, `image_smoothing_quality` (nearest; bilinear for `low`; Catmull-Rom with box prefiltering when minifying for `medium` / `high`) |
| Filters | `filter`: `none`, `blur()`, `drop-shadow()`, `brightness()`, `contrast()`, `grayscale()`, `hue-rotate()`, `invert()`, `opacity()`, `saturate()`, `sepia()` (`url()` parses and draws unfiltered) |
| Shadows | `shadow_blur`, `shadow_color`, `shadow_offset_x` / `_y` |
| Styles | `set_fill_color` / `set_stroke_color` (CSS colours), `Style::{Color, Gradient, Pattern}`, `create_linear_gradient` / `create_radial_gradient` (two-point conical) / `create_conic_gradient`, `CanvasGradient::add_color_stop`, `create_pattern` (repeat modes, `CanvasPattern::set_transform`) |
| Lines | `line_width`, `line_cap`, `line_join`, `miter_limit`, `set_line_dash` / `line_dash`, `line_dash_offset` |
| Paths | `begin_path`, `move_to`, `line_to`, `quadratic_curve_to`, `bezier_curve_to`, `arc`, `arc_to`, `ellipse`, `rect`, `round_rect` (`Radius`), `close_path`; `Path2D` (same builders, `from_svg`, `add_path` with a matrix) |
| Drawing paths | `fill` / `fill_path`, `stroke` / `stroke_path`, `clip` / `clip_path` (`FillRule`), `is_point_in_path` / `is_point_in_path2d`, `is_point_in_stroke` / `is_point_in_stroke_path` |
| Rectangles | `fill_rect`, `stroke_rect`, `clear_rect` |
| Text | `set_font` (CSS `font` shorthand), `text_align`, `text_baseline`, `direction` (with `set_element_direction` for `inherit`), `letter_spacing`, `word_spacing`, `font_kerning`, `font_stretch`, `font_variant_caps`, `text_rendering`, `fill_text` / `stroke_text` (with `max_width`), `measure_text` (every `TextMetrics` field) |
| Images | `Image` (premultiplied; `from_straight`, `decode` for PNG, and JPEG / GIF / BMP with `formats`), `to_image` (canvas snapshots), `draw_image`, `draw_image_scaled`, `draw_image_rect` |
| Pixels | `create_image_data`, `get_image_data`, `put_image_data`, `put_image_data_dirty` (`ImageData`, straight alpha) |
| Encoding | `to_data_url`, `to_blob` (PNG through `bmux_raster`) |

Errors are `CanvasError` values named after the exception a binding throws
(`IndexSizeError`, `SyntaxError`, `InvalidStateError`, `TypeError`,
`RangeError`). Attribute setters ignore invalid values, as the IDL attributes do.
`ImageData` is straight alpha; `get_image_data` / `put_image_data` convert with
rounded premultiplication and unpremultiplication (transparent pixels read
back as transparent black).

### Fonts

`set_font_provider` takes a `FontProvider`: `BundledFonts` (the default: the
bundled diagram face for every family, deterministic), `FontSet` (faces
registered by family, as `@font-face` adds them, over a fallback provider) and,
with the `system` feature, `SystemFonts` (platform fonts through
`bmux_fonts::system::FontDatabase`: CSS font matching and per-character
fallback). Text is shaped with `bmux_fonts::shape` (GSUB / GPOS, kerning unless
`fontKerning` is `none`) and drawn as glyph outlines through the same drawing
model as paths. Hanging and ideographic baselines come from the `BASE` table
when the font has one.

## Features

| Feature | Adds |
| --- | --- |
| `formats` | JPEG, GIF and BMP decoding for `Image::decode` |
| `system` | `SystemFonts` |

## Conformance

### WPT

`tests/wpt/` translates the WPT `html/canvas/element` 2D tests that check
pixel values: the inline script of every generated test (WPT commit
`3a047195`, `html/canvas/element/<category>/*.html`) that calls
`_assertPixel` / `_assertPixelApprox`, with its canvas size and image
resources (`tests/wpt/images/`, `tests/wpt/fonts/CanvasTest.ttf`; BSD-3-Clause,
`tests/wpt/LICENSE.md`). A small JavaScript subset interpreter
(`tests/wpt/js.rs`) runs each script; its host objects (`tests/wpt/host.rs`)
map the canvas API onto this crate and the testharness helpers onto Rust
checks. `cargo test -p bmux_canvas --test wpt` prints the table below and fails
when a test listed in `tests/wpt/expected-pass.txt` stops passing.

| Category | Pass | Fail | Unsupported | Total |
| --- | --- | --- | --- | --- |
| compositing | 86 | 0 | 0 | 86 |
| drawing-images-to-the-canvas | 22 | 0 | 9 | 31 |
| drawing-rectangles-to-the-canvas | 32 | 0 | 0 | 32 |
| fill-and-stroke-styles | 197 | 1 | 13 | 211 |
| filters | 0 | 0 | 2 | 2 |
| line-styles | 23 | 0 | 0 | 23 |
| path-objects | 176 | 0 | 1 | 177 |
| pixel-manipulation | 14 | 0 | 0 | 14 |
| shadows | 47 | 0 | 0 | 47 |
| text | 25 | 0 | 3 | 28 |
| the-canvas-state | 5 | 0 | 0 | 5 |
| transformations | 22 | 0 | 0 | 22 |
| **Total** | **649** | **1** | **28** | **678** |

That is 649 of 678 (95.7%), and 649 of the 650 tests the harness can run.

- The failure, `2d.gradient.relativecolor`, uses CSS relative colour syntax,
  which `bmux_css` does not parse yet.
- Unsupported tests need features outside this crate or the harness: image
  elements that load asynchronously or change `src` (`new Image`,
  `deferTest`), `currentColor` from element styles (`canvas.setAttribute`,
  style sheets), `CanvasFilter` objects and SVG filters, `beginLayer`,
  `shapeText`, `CSSRGB` / `CSS.hsl` objects, and `createImageBitmap` crop
  rectangles.

To refresh: check out WPT (a sparse checkout of `html/canvas/element` and
`fonts/CanvasTest.ttf` is enough), run
`WPT_CANVAS_ELEMENT=<wpt>/html/canvas/element cargo test -p bmux_canvas --test wpt -- --ignored`
to regenerate `tests/wpt/canvas-2d.txt`, copy any new `/images/` resources the
tests name into `tests/wpt/images/`, then
`UPDATE_WPT=1 cargo test -p bmux_canvas --test wpt` to rewrite
`expected-pass.txt` and `results.md`, and update the commit above.

### Against `vello_cpu`

`tests/vello.rs` replays traces of the `bmux_html` `Canvas2d` calls
(`tests/fixtures/vello/*.trace`) through the mapping below and compares the
result with the bitmap `vello_cpu` drew for the same calls (`*.png`). Both are
composited over white and smoothed with a 3×3 box (absorbing sub-pixel
anti-aliasing differences) before comparing per-pixel channel differences:

| Fixture | Mean difference | Pixels differing by more than 48 / 255 |
| --- | --- | --- |
| `chartjs` (Chart.js 4.4.1 bar and line chart, 800×400) | 0.21 / 255 | 0.002% |
| `shapes` (gradients, arcs, dashes, clip, text, `arcTo`, even-odd) | 1.8 / 255 | 0.43% |

The `chartjs` trace is the last animation frame of `bmux_html`'s
`chart_js_draws_a_responsive_canvas` test; `shapes` is hand-written. To
regenerate the PNGs, log the `Canvas2d` calls of a page from `bmux_html`
(features `simulator,vello`) in the trace format (one call per line, tab
separated: `new w h`, `set property T|G value`,
`gradient kind args offset=colour|…`, `call method args text`), replay them
through that `Canvas2d` and encode `image()` with `bmux_raster::encode_png`.

## Switching `bmux_html` over

`packages/html/src/canvas.rs` is a string-dispatched facade over `vello_cpu`
driven by the QuickJS bindings in `packages/web-api`. Each of its entry points
maps onto this crate as `tests/vello.rs` does (its `set`, `gradient` and
`call` functions are the reference implementation of the mapping):

| `bmux_html::canvas::Canvas2d` | `bmux_canvas::Canvas2d` |
| --- | --- |
| `new(size, max_pixels)` | check `size.area() <= max_pixels`, then `new(width, height)` (and `set_font_provider` if the page has web fonts) |
| `size()` | `width()`, `height()` |
| `revision()` | `revision()` |
| `has_pending()` | always `false` (drawing is immediate) |
| `set("fillStyle" / "strokeStyle", Text(css))` | `set_fill_color(css)` / `set_stroke_color(css)` |
| `set(_, Gradient(id))` | keep the `Arc<CanvasGradient>` built for `id`; `set_fill_style(Style::Gradient(g))` / `set_stroke_style` |
| `set("lineWidth" / "miterLimit" / "lineDashOffset" / "globalAlpha", n)` | `set_line_width` / `set_miter_limit` / `set_line_dash_offset` / `set_global_alpha` with the parsed number |
| `set("lineCap" / "lineJoin" / "textAlign" / "textBaseline" / "direction", s)` | `LineCap::parse` / `LineJoin::parse` / `TextAlign::parse` / `TextBaseline::parse` / `Direction::parse`, then the setter |
| `set("font", s)` | `set_font(s)` |
| `create_gradient("linear" / "radial" / "conic", args, stops)` | `create_linear_gradient` / `create_radial_gradient((x0, y0, r0), (x1, y1, r1))` / `create_conic_gradient`, then `add_color_stop` per stop; store `Arc::new(gradient)` under the returned id |
| `call("save" / "restore" / "reset")` | `save` / `restore` / `reset` |
| `call("translate" / "scale" / "rotate" / "transform" / "setTransform" / "resetTransform")` | the same-named methods (`set_transform(Matrix::new(a, b, c, d, e, f))`) |
| `call("getTransform")` | `get_transform().to_array()` |
| `call("setLineDash", segments)` | `set_line_dash(segments)` |
| `call` with a path builder | `begin_path`, `close_path`, `move_to`, `line_to`, `quadratic_curve_to`, `bezier_curve_to`, `rect`, `round_rect(…, &[Radius::Circular(r)])`, `arc(…, ccw != 0)`, `ellipse(…)`, `arc_to(…)` (radius errors become `IndexSizeError`) |
| `call("fill" / "clip", [rule])` | `fill(FillRule)` / `clip(FillRule)` (`1` is `EvenOdd`) |
| `call("stroke")` | `stroke()` |
| `call("fillRect" / "strokeRect" / "clearRect")` | `fill_rect` / `stroke_rect` / `clear_rect` |
| `call("fillText" / "strokeText", [x, y, max?], text)` | `fill_text(text, x, y, max)` / `stroke_text` |
| `draw_image(&RasterImage, [sx, sy, sw, sh, dx, dy, dw, dh])` | `Image::from_straight(w, h, &rgba)` (cache it per image handle), then `draw_image_rect(&image, [sx, sy, sw, sh], [dx, dy, dw, dh])`; canvas sources use `to_image()` |
| `read(x, y, w, h)` | `get_image_data(x, y, w, h)?.into_data()` |
| `write(data, w, h, x, y)` | `put_image_data(&ImageData::from_data(data, w, Some(h))?, x, y)` |
| `image()` | `RasterImage { size, rgba: surface().to_straight().into() }` |
| `parse_color(text)` | `Rgba::parse(text)` |

The prelude's stubs can then be filled in: `createPattern` (`create_pattern`
with `to_image()` or decoded images), `isPointInPath` / `isPointInStroke`,
`measureText` (`measure_text`, replacing `text_metrics::measure`), `Path2D`
objects (build a `Path2D` and pass it to `fill_path` / `stroke_path` /
`clip_path` instead of replaying its operations), `globalCompositeOperation`,
`shadow*`, `filter`, `imageSmoothing*`, `letterSpacing` / `wordSpacing` and
`toDataURL` / `toBlob`.

## Known gaps

- Colour glyphs (`COLR`, `sbix`, `CBDT`) draw as their monochrome outlines
  with the fill style; text runs are shaped in one direction (no Unicode
  bidirectional algorithm) and scripts are itemized only at face fallback
  boundaries.
- `toDataURL` / `toBlob` always encode PNG (other types fall back, as the
  standard allows; there is no JPEG or WebP encoder yet).
- `url()` filters and `CanvasFilter` objects are not applied; layers
  (`beginLayer` / `endLayer`) and `drawFocusIfNeeded` are not modelled.
- Gradients are evaluated per pixel without dithering; `clear` clears covered
  pixels fully rather than by their anti-aliasing coverage.
- Canvases are limited to 8192 pixels a side (the rasterizer's bound).
