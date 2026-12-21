# bmux_raster

Neutral, bounded pixel operations for BMUX, with BMUX's own image codecs. PNG
decoding and encoding is always available (`png`); `gif` adds GIF decoding
(every frame, with placement and disposal) and encoding, `jpeg` adds baseline
and progressive JPEG decoding, `webp` adds WebP decoding, and `formats`
enables all three plus BMP input for `decode`. With `gif` (the `bmux_gif`
crate, re-exported as `gif`), `AnimationEncoder` writes RGBA animations
compactly (only each frame's changed rectangle, unchanged pixels transparent,
exact palettes whenever a frame's colours fit, duplicate frames merged) and
`Compositor` decodes the screens a viewer shows. Callers supply image dimension and allocation limits;
surface-wide budgets, placement, clipboard policy and terminal protocol
negotiation stay in their owners. Rendered samples use tightly packed
straight-alpha RGBA8. PNG validation consumes the image data; reading
dimensions alone does not establish validity.

The codecs are checked against outputs frozen from the crates they replaced
(png 0.18.1, gif 0.14.2, zune-jpeg 0.5.15) by `tools/codec-reference`, over
PngSuite, encoder-made and hand-built corpora and deterministic corruptions of
each. GIF animation encoding and compositing are further checked in `bmux_gif`
against ImageMagick and giflib.

## WebP (`webp` feature)

`bmux_raster::webp::decode` (and `decode` with `formats`, which detects the
`RIFF....WEBP` signature) returns straight RGBA8 for:

- lossy (`VP8` chunk) keyframes (RFC 6386): all intra modes, segments,
  multiple token partitions, simple and normal loop filters;
- lossless (`VP8L`, RFC 9649): all four transforms (predictor, cross-color,
  subtract-green, color indexing with pixel bundling), color cache, meta prefix
  codes and LZ77 with the distance map;
- `ALPH` chunks, raw or VP8L-compressed, with every filter (the
  pre-processing hint is ignored, as `dwebp` does by default);
- extended `VP8X` files, and animations, which decode to their first frame
  drawn on a transparent canvas (`ANIM` background colour ignored, as libwebp's
  animation decoder does).

`webp::decode_image` also reports whether the image can be transparent, so
`transcode_png` writes RGB for opaque lossy files.

The output matches libwebp 1.6.0's `dwebp` (default options) exactly,
including its fancy chroma upsampling and fixed-point YUV to RGB conversion:
all 131 files of libwebp-test-data (lossy, lossless, alpha, 14 MB lossless
and 24-megapixel lossy images) and 36 more made with `cwebp` or by hand (odd
sizes, simple filter, sharpness, segments, every alpha mode and filter) decode
bit for bit. 76 of these
are vendored in `src/webp/fixtures` with their expected digests. Damaged
files follow libwebp too: each of 3,117 corrupted or truncated still-image
fixtures is accepted or rejected as libwebp's C code does,
with identical pixels when accepted, including how a lossless stream that
reads past its end behaves. libwebp's SSE2 transforms differ from its own C
code on such out-of-range coefficients, so a SIMD `dwebp` disagrees on 39 of
them.

Known gaps: only the first animation frame is decoded (no later frames,
blending or disposal), ICC profiles and EXIF orientation are not applied, and
interframes (never used by WebP) are rejected. Lossy decoding is scalar: about
2x slower than libwebp with SSE2; lossless is on par.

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
