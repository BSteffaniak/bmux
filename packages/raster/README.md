# bmux_raster

Neutral, bounded pixel operations for BMUX, with BMUX's own image codecs. PNG
decoding and encoding is always available (`png`); `gif` adds GIF decoding
(every frame, with placement and disposal) and encoding, `jpeg` adds baseline
and progressive JPEG decoding, and `formats` enables both plus BMP input for
`decode`. With `gif`, `AnimationEncoder` writes RGBA animations compactly (only
each frame's changed rectangle, unchanged pixels transparent, exact palettes
whenever a frame's colours fit, duplicate frames merged) and `Compositor`
decodes the screens a viewer shows. Callers supply image dimension and
allocation limits; surface-wide budgets, placement, clipboard policy and
terminal protocol negotiation stay in their owners. Rendered samples use
tightly packed straight-alpha RGBA8. PNG validation consumes the image data;
reading dimensions alone does not establish validity.

The codecs are checked against outputs frozen from the crates they replaced
(png 0.18.1, gif 0.14.2, zune-jpeg 0.5.15) by `tools/codec-reference`, over
PngSuite, encoder-made and hand-built corpora and deterministic corruptions of
each. Animations the GIF encoder writes are checked against two independent
decoders (`tests/gif_oracle`), and random animations and LZW streams round-trip
in property tests.
