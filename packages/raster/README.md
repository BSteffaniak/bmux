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
dimensions alone does not establish validity. `decode_cancellable` gives up when
its caller says so, for a PNG between any two rows; `bmux_decode_pool` runs it
in the background.

The codecs are checked against outputs frozen from the crates they replaced
(png 0.18.1, gif 0.14.2, zune-jpeg 0.5.15) by `tools/codec-reference`, over
PngSuite, encoder-made and hand-built corpora and deterministic corruptions of
each. GIF animation encoding and compositing are further checked in `bmux_gif`
against ImageMagick and giflib.

## PNG encoding

The encoder is BMUX's own (no third-party PNG crate), over `switchy_deflate`:

- `png::encode_image` and `png::RowEncoder::with_spec` write any color type
  at every bit depth PNG allows (gray 1-16, indexed 1-8, RGB, gray-alpha and
  RGBA at 8 and 16) as an `ImageSpec` describes, with `PLTE`, palette alpha
  (`tRNS`) and gray / RGB transparent-color keys. `encode` and `encode_png`
  are the whole-byte shorthands; `RowEncoder` streams rows into bounded IDAT
  chunks.
- Rows are filtered adaptively: per row, the first of Up, Sub, Average and
  Paeth that leaves only zeros, otherwise the one with the smallest sum of
  absolute signed residuals (ties to the later filter). Paeth runs in
  eight-bit arithmetic so it vectorizes.
- `Compression::{Stored, Fast, Balanced, Best}` (`from_level` maps zlib
  levels 0-9) pick the deflate level: `Fast` is `switchy_deflate`'s
  adaptive run-length coder. Image data that compression would grow is
  stored instead.
- `png::encode_rgba8_reduced` losslessly picks the smallest form for RGBA8
  pixels: a palette (translucent entries first so `tRNS` stays short) at the
  smallest index depth for up to 256 colors, gray at 1-8 bits when every level
  is exact, otherwise gray, gray-alpha, RGB or RGBA as the pixels need.

Output is byte-for-byte deterministic (frozen digests in
`src/png/encode_tests.rs`). Tests round-trip every color type, depth,
palette and transparency against independently assembled files, and every
valid PngSuite image through the decoder.

`cargo test --release -p bmux_raster -- --ignored bench --nocapture` times the
encoder (fastest of several runs, RGBA8 input). Against the png 0.18.1 crate's
`Compression::Fast` (fdeflate) it replaced, on the same machine:

| Image | png 0.18.1 | `Fast` | `encode_rgba8_reduced` | `Balanced` |
| --- | --- | --- | --- | --- |
| noisy photo-like 1024x768 | 6.1 ms, 1,521,515 B | 8.2 ms, 1,534,072 B | 8.6 ms, 1,309,487 B | 352 ms, 1,008,513 B |
| flat UI 1024x768 | 0.50 ms, 23,104 B | 0.92 ms, 9,745 B | 2.0 ms, 5,915 B | 9.0 ms, 6,187 B |
| Chart.js render 800x400 | 0.39 ms, 28,322 B | 0.70 ms, 25,020 B | 0.98 ms, 25,020 B | 5.2 ms, 23,491 B |
| resvg render 300x300 | 0.21 ms, 52,744 B | 0.40 ms, 54,410 B | 0.43 ms, 54,410 B | 6.0 ms, 30,752 B |

Filtering is now faster than the old encoder's (about 1.7 ms of the photo's
time); the remaining gap is `switchy_deflate`'s run-length coder, which
builds an adaptive Huffman code per 256 KiB block where fdeflate uses one
fixed table: slower per literal but up to 2.4x smaller on synthetic images.
Closing it needs a faster literal path in `switchy_deflate`.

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
