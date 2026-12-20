# bmux_raster

Neutral, bounded pixel operations for BMUX, with BMUX's own image codecs. PNG
decoding and encoding is always available (`png`); `gif` adds GIF decoding
(every frame, with placement and disposal) and encoding, `jpeg` adds baseline
and progressive JPEG decoding, and `formats` enables both plus BMP input for
`decode`. With `gif` (the `bmux_gif` crate, re-exported as `gif`),
`AnimationEncoder` writes RGBA animations compactly (only each frame's changed
rectangle, unchanged pixels transparent, exact palettes whenever a frame's
colours fit, duplicate frames merged) and `Compositor` decodes the screens a
viewer shows. Callers supply image dimension and allocation limits;
surface-wide budgets, placement, clipboard policy and terminal protocol
negotiation stay in their owners. Rendered samples use tightly packed
straight-alpha RGBA8. PNG validation consumes the image data; reading
dimensions alone does not establish validity.

The codecs are checked against outputs frozen from the crates they replaced
(png 0.18.1, gif 0.14.2, zune-jpeg 0.5.15) by `tools/codec-reference`, over
PngSuite, encoder-made and hand-built corpora and deterministic corruptions of
each. GIF animation encoding and compositing are further checked in `bmux_gif`
against ImageMagick and giflib.

## Vector paths (`vector` feature)

`bmux_raster::path` is the shared, font-independent vector rasterizer used by
`bmux_fonts` for glyphs and intended for SVG and Canvas 2D:

- `Path` (lines, quadratic and cubic Béziers), `Transform`, and the `PathSink`
  trait producers draw into.
- `rasterize` / `rasterize_in`: an anti-aliased scanline rasterizer with exact
  horizontal coverage and 16 sub-scanlines per pixel, non-zero and even-odd
  fill, sub-pixel positioning through the transform, and optional clipping to
  a pixel rectangle. Output is a coverage `Mask`.
- `stroke`: path to path stroking with miter / round / bevel joins, butt /
  round / square caps, a miter limit and dash patterns. Curves are sampled
  with their exact tangents (caps and edges follow the true normals, and no
  joins are drawn inside a curve); strokes wider than the curvature radius
  emit the folded inner side as separate lobes. The result is a union of
  positively oriented pieces to fill with non-zero.
- `composite`: premultiplied RGBA8 `Pixmap`, solid or shader `Paint`, clip
  masks, the Porter-Duff operators and the separable and non-separable blend
  modes of Compositing and Blending Level 1 (`fill_path`, `fill_mask`).
- `gradient`: linear and two-point conical (radial) gradient shaders with pad /
  reflect / repeat spread, interpolated in straight sRGB through a colour
  table, for `Paint::Shader` (used by `bmux_svg`).

Hinting is left to the callers (`bmux_canvas` evaluates its own gradients and
patterns as shaders).
