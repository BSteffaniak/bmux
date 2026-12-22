# bmux_gif

A GIF codec without outside code: decoding (every frame, or the screens a
viewer shows), and encoding from indexed frames or straight from RGBA
animations, compactly and exactly.

- `Decoder`: frame by frame from a byte slice, palette indices expanded to
  RGBA8, every allocation bounded by a memory limit.
- `Compositor`: the screens a viewer shows: frames drawn at their offsets
  over what came before, after the previous frame's disposal (keep,
  background, previous), transparency applied.
- `AnimationEncoder`: full RGBA frames in; only the rectangle that changed
  is written, unchanged pixels transparent, identical frames merged into a
  longer delay, long delays split. Callers may supply damage rectangles so
  unchanged pixels are never read, and give frames by delay or by time on a
  timeline. Palettes are exact whenever a frame's colours fit; otherwise a
  quantizer (Wu or NeuQuant) with optional dithering. Frames are written as
  soon as the next one arrives, so memory stays at two screens.
- `WorkerPool`: threads that compress frames while the caller draws the next
  ones (`AnimationOptions::threads`, or a pool shared with the caller's own
  work through `AnimationEncoder::with_pool`). At most two frames per thread
  wait, 128 MiB of pixels, and the bytes are the same for every thread count.
- `quantize`: palette building (exact, Wu, NeuQuant), nearest-colour
  mapping with a cache, Floyd–Steinberg and ordered dithering.
- `Encoder` and `IndexedFrame`: the format layer (header, loop extension,
  frames with their own or the global palette).

## Correctness

- Decoding matches gif 0.14.2 on an encoder-made and hand-built corpus and
  24 deterministic corruptions of each fixture (`fixtures/decode.tsv`).
- `tests/oracle.rs`: animations encoded here decode, through ImageMagick and
  through giflib, to exactly the source screens and durations;
  `tests/oracle/verify.sh` re-checks and records the verified bytes. The
  reference tools are needed only to re-record, never to run the tests.
- `Compositor` is differential-tested against ImageMagick and giflib on the
  fixture corpus (`fixtures/composite.tsv`).
- Property tests round-trip random animations (exact, global and quantized
  palettes; damage; timelines) and random LZW streams against a textbook
  implementation at every code size, with immediate, deferred and no clears.
- Fuzzing (the repository's `fuzz/` workspace): `gif_decoder` (arbitrary
  bytes through `Decoder` and `Compositor`) and `gif_round_trip` (arbitrary
  animations through the encoder and back, checked exactly).
- `examples/gif_codec_benchmark.rs` times the encoder against full-frame
  encoding; `bmux_raster` re-exports this crate as `bmux_raster::gif`.
