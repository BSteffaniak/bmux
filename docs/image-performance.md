# Image pipeline performance

## Opt-in pure benchmark

`packages/image/benches/image_pipeline.rs` is a dependency-light `harness =
false`
benchmark. It generates fixed opaque eight-color RGBA fixtures and PNG bytes in
memory. It never probes or writes graphics to a terminal. Default fixture:
1280 × 720; default repetitions: 10. Select `--fixture palette` (default),
`solid`, `gradient`, `transparent`, or `detailed`. Transparent data exercises
alpha values 0/127/128/255; detailed data is deterministic high-frequency RGB,
not a photograph. Inputs are bounded to 4096 × 4096 and
1000 repetitions. Run inside the flake-selected shell:

```sh
nix develop --command cargo bench -p bmux_image --bench image_pipeline \
  --features kitty,sixel,iterm2 -- --iterations 20
nix develop --command cargo bench -p bmux_image --bench image_pipeline \
  --features kitty,sixel,iterm2 -- --iterations 20 --fixture detailed --json
nix develop --command cargo test -p bmux_image --features kitty,sixel,iterm2 \
  --test image_work_regression
```

JSON output is JSON Lines, one object per case. Case names include fixture and
dimensions, so results cannot silently mix input profiles. Capture stdout
separately from
Cargo diagnostics. Each case reports min/median/p95/max nanoseconds, sample
count,
output bytes, protocol command/chunk count, upload chunk count, source decode
and
fragment preparation deltas where available, and deterministic count stability.
No duration is a pass/fail threshold. Work-count instability is an error, not a
timing gate. Quantiles use sorted samples and integer indices (median `n/2`, p95
`(n-1)*95/100`); small sample counts do not support tail-latency conclusions.

Encoder cases isolate base64, bounded Kitty chunks, Sixel, and iTerm2 encoding
of
pre-generated PNG. `encoder/sixel-reference` runs a frozen pre-optimization
encoder from revision `73b533482f80`, in the same binary/profile on the
identical
fixture as `encoder/sixel`. It deliberately retains all 216 color scans per
band,
original quantization, allocation, palette order, and RLE behavior. The harness
asserts exact reference/current byte equality outside timing. Compare their
medians to compute a same-build speedup; no historical-machine timing is needed.
The reference is benchmark/test-only, not a selectable production
implementation.
PNG fixture construction is outside the encoder timing.
Encoder byte counts exclude terminal framing. Scene byte counts include framing.
Scene workloads cover cold/warm, movement, crop, hide/reveal, resize,
replacement,
and deletion for each host protocol, plus a fresh-key baseline and retained
versus deliberately invalidated upload state; the attach client renders through
the same `TuiImageCompositor`. Unsupported counters are zero (not proof of zero
internal work). Scene reconciliation, invalidation and fixture cloning are
outside render timing; the repair output an invalidation causes is inside it.

The attach benchmark calls public image compositor entry points, not the full
CLI attach transport or PTY runtime. The TUI harness calls public scene and
image
adapter APIs, not a complete application cell renderer. Resize changes viewport
and destination geometry; it is not a terminal scrollback/reflow simulation.
The plain attach warm/fresh-ID path and clipped retained path are distinct APIs:
compare `clipped-cold`, `retained-warm`, and `invalidated-upload-baseline`.
These three use identical source bytes, protocol, viewport, destination, crop,
size, and covers before any mutation workload. Both warm candidates are cloned
from the same committed cold frame (not each other's results), with decoded and
prepared caches equally populated. Only the invalidated candidate marks host
uploads uncertain, outside timing; repair deletion/reupload is inside timing.
Their decode/preparation deltas must match, including equally incurred eviction
work for oversized fixtures. No 17 × 13 replacement fixture contaminates this
comparison. The comparison still includes candidate cloning and host repair
bookkeeping, so it is an end-to-end upload-invalidation delta, not a pure base64
cost. These are diagnostic workloads, not substitutes for semantic
coverage of scrollback anchors, normal/alternate screens, overlay authority,
reflow, or partial-output repair in their owning lanes.

## Reproduction identity and baseline

Record revision plus uncommitted diff identity, `flake.lock` hash, `rustc -Vv`,
Cargo profile/features, benchmark artifact SHA-256, OS/kernel, CPU model/count,
CPU governor/power mode, memory, and competing load with every measurement.
Record fixture dimensions, iterations, protocol, and exact command. Debug and
release results must never be combined. No Bcode provider/model is involved in
executing the pure harness. For this source-preparation lane the orchestration
selection was profile `sol`, provider `bcode.openai-compatible`, model
`gpt-6.1-sol`; it is provenance, not benchmark machine identity.

Historical user-provided isolated Kitty debug baseline: 1280 × 720 redraw,
approximately 4.96 MB, 1200 upload chunks, 75–84 ms, with fresh IDs causing
reupload. This lane did not execute it or establish machine/profile identity.
The harness provides `tui/kitty/fresh-key-baseline` and
`tui/kitty/invalidated-upload-baseline` to remeasure rather than treating
that
observation as a universal target. Raw fixture size is 3,686,400 bytes; padded
base64 payload is 4,915,200 bytes before headers/framing, split into 1200
3072-byte raw chunks. Warm retained output should be assessed independently.

There are **no flaky CI wall-clock performance gates**. Deterministic
integration
tests cover base64 lengths/roundtrips, Kitty bounded chunks/continuations,
iTerm2 body roundtrip/byte count, Sixel fixed-palette partial bands, and
retained
compositor behavior, selected fixtures against frozen Sixel wire bytes, and
injected partial-output repair without time thresholds. Coordinator owns
compilation, full validation,
and benchmark execution in the reserved shared build resource.

## Sixel colours

Images for Sixel terminals get a palette of their own: an exact one of
up to 256 registers where the colours fit, else 128 from Wu's quantizer, shared
with `bmux_gif` (`ImageConfig::sixel` sets both numbers).
`codec::sixel::SixelPalette` documents each step.
Everything is whole numbers, so the bytes are the same on every system.

- **Animations.** A palette is kept while it is nearly as good as a new one, then
  extended in registers the picture does not use, or a few more, and only then
  replaced. All parts of one picture in a frame share its palette.
- **Size.** More registers mean shorter runs. 256 for pictures of more colours
  (`SixelOptions::approximated`) are worth about 1 dB on the pictures below and 3
  on a gradient, for 7 to 57% more bytes. Runs go on over pixels that another
  register writes later. That changes no pixel and saves 15 to 25% of what these
  palettes would write without it; against the fixed cube the size depends on the
  picture, as below.
- **Dithering** is off unless asked for (`SixelDither`). Error diffusion makes
  still areas shimmer; the ordered pattern mostly stays still.
- **Terminals with fewer registers.** Nothing here asks the terminal how many it
  has. Set `SixelOptions::colors` for those.
- **Cropped pane images** are encoded again without changing a colour.
- `codec::sixel::encode` still writes the fixed 6 x 6 x 6 cube, byte for byte.
  Only examples, tests and the benchmark use it.

`examples/sixel_quality.rs` measures PNG frames given to it. Below: 20 frames of
the racer, or 5 of the synthetic picture in `packages/raster/src/bench`, shifted
a little each time. One thread of a Ryzen 9 7945HX, ten runs taking turns at a
load of 23 to 30. A run's time is its median frame; the best and the middle of the
ten are given. The machine was busy: runs differ by up to 1.8 times, and a single
run at a load of about 17 was up to 1.4 times faster than the best here. So
compare the rows, and expect less on a quiet machine. "Still pixels changed"
counts pixels that are the same in two frames but were shown in another colour.

| Pictures | Colours | ms, best / middle run | choosing them | KiB a frame | PSNR, dB | still pixels changed |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| moving benchmark (gradient), 320 x 320 | fixed cube (before) | 0.6 / 1.0 | none | 20 | 24.9 | 0.00% |
| moving benchmark (gradient), 320 x 320 | 128 registers (default) | 6.3 / 10.1 | 2.9 / 4.6 | 17 | 30.9 | 0.00% |
| moving benchmark (gradient), 320 x 320 | 256 registers | 7.0 / 11.7 | 2.8 / 4.3 | 27 | 33.9 | 0.00% |
| moving benchmark (gradient), 320 x 320 | 128, ordered | 9.9 / 15.9 | 2.6 / 4.2 | 62 | 25.4 | 0.00% |
| moving benchmark (gradient), 320 x 320 | 128, error diffusion | 13.3 / 21.1 | 2.9 / 4.6 | 44 | 27.9 | 0.00% |
| racer, day, 640 x 384 | fixed cube (before) | 1.1 / 1.6 | none | 22 | 25.1 | 0.00% |
| racer, day, 640 x 384 | 128 registers (default) | 3.6 / 5.5 | 2.2 / 3.4 | 20 | 48.2 | 0.15% |
| racer, day, 640 x 384 | 256 registers | 2.5 / 3.1 | 1.0 / 1.2 | 23 | 48.4 | 0.00% |
| racer, day, 640 x 384 | 128, ordered | 4.9 / 6.4 | 2.4 / 3.1 | 28 | 47.8 | 0.15% |
| racer, day, 640 x 384 | 128, error diffusion | 9.1 / 10.9 | 2.3 / 2.8 | 64 | 42.4 | 14.68% |
| racer, night, 640 x 384 | fixed cube (before) | 1.2 / 1.5 | none | 30 | 23.8 | 0.00% |
| racer, night, 640 x 384 | 128 registers (default) | 3.6 / 4.3 | 2.1 / 2.5 | 26 | 44.6 | 0.87% |
| racer, night, 640 x 384 | 256 registers | 3.8 / 4.9 | 2.2 / 2.9 | 28 | 45.8 | 0.52% |
| racer, night, 640 x 384 | 128, ordered | 5.2 / 6.5 | 2.1 / 2.5 | 55 | 42.8 | 3.10% |
| racer, night, 640 x 384 | 128, error diffusion | 10.9 / 13.5 | 2.1 / 2.5 | 96 | 39.3 | 27.41% |
| test picture, 640 x 384 | fixed cube (before) | 1.2 / 1.9 | none | 42 | 24.8 | 0.00% |
| test picture, 640 x 384 | 128 registers (default) | 9.8 / 12.3 | 3.7 / 4.3 | 130 | 41.1 | 0.06% |
| test picture, 640 x 384 | 256 registers | 11.1 / 12.3 | 3.6 / 4.2 | 158 | 42.1 | 0.90% |
| test picture, 640 x 384 | 128, ordered | 10.4 / 12.7 | 3.2 / 4.1 | 181 | 39.0 | 0.05% |
| test picture, 640 x 384 | 128, error diffusion | 23.3 / 24.6 | 3.7 / 3.9 | 181 | 38.8 | 38.50% |
| racer, day, 1600 x 960 | fixed cube (before) | 6.3 / 7.5 | none | 56 | 25.1 | 0.00% |
| racer, day, 1600 x 960 | 128 registers (default) | 11.5 / 13.5 | 4.8 / 6.0 | 51 | 47.7 | 0.09% |
| racer, day, 1600 x 960 | 256 registers | 11.0 / 12.6 | 4.3 / 4.8 | 56 | 48.4 | 0.02% |
| racer, day, 1600 x 960 | 128, ordered | 18.3 / 21.7 | 4.6 / 5.6 | 101 | 47.3 | 0.52% |
| racer, day, 1600 x 960 | 128, error diffusion | 45.3 / 50.8 | 4.8 / 5.4 | 363 | 41.1 | 19.68% |
| racer, night, 1600 x 960 | fixed cube (before) | 6.6 / 7.4 | none | 77 | 23.8 | 0.00% |
| racer, night, 1600 x 960 | 128 registers (default) | 12.8 / 13.7 | 5.3 / 5.8 | 64 | 44.7 | 0.91% |
| racer, night, 1600 x 960 | 256 registers | 13.4 / 14.4 | 5.6 / 6.6 | 69 | 45.9 | 0.45% |
| racer, night, 1600 x 960 | 128, ordered | 21.3 / 25.3 | 5.1 / 5.8 | 216 | 43.1 | 1.66% |
| racer, night, 1600 x 960 | 128, error diffusion | 55.0 / 60.3 | 5.2 / 6.0 | 501 | 38.4 | 31.16% |
| test picture, 1600 x 960 | fixed cube (before) | 7.5 / 9.1 | none | 248 | 25.0 | 0.00% |
| test picture, 1600 x 960 | 128 registers (default) | 46.8 / 57.2 | 13.1 / 15.5 | 743 | 40.7 | 0.00% |
| test picture, 1600 x 960 | 256 registers | 54.5 / 59.2 | 13.2 / 14.0 | 888 | 41.8 | 0.00% |
| test picture, 1600 x 960 | 128, ordered | 51.7 / 57.9 | 12.7 / 14.8 | 1072 | 37.8 | 0.00% |
| test picture, 1600 x 960 | 128, error diffusion | 138.4 / 146.8 | 13.0 / 13.3 | 1079 | 37.9 | 41.20% |

The render benchmark's `image/sixel/moving` writes, text included, per frame:

| Colours | bytes | against the baseline |
| --- | ---: | ---: |
| fixed cube (the baseline) | 85,639 | |
| 128 registers (default) | 82,779 | -3.3% |
| 256 registers | 92,895 | +8.5% |

So 128 is the default.

**Pictures of very many colours cost more than before.** A photo has a new colour
at nearly every pixel, so its runs are short: at 128 registers the test picture
takes about three times the bytes of the old cube (130 against 42 KiB at 640 x
384, 743 against 248 at 1600 x 960), for about 16 dB less error. That is fine on a local
terminal. Over a slow link ask for 16 registers: the size is about the old cube's
(39 and 231 KiB), and it still looks better (34.6 against 24.8 dB). The benchmark
`image/sixel/moving-photo` watches the size of such pictures.

At 30 new pictures a second of 1280 x 720 as noisy as the test picture, that is
17 MB a second instead of 5.5 (572,342 and 183,769 bytes a picture). For a slow
link set fewer colours for the view: 16 registers write 187,145 bytes, 5.6 MB a
second. On gradients, though, 16 look worse than the old cube (21.1 against 24.8
dB at 1280 x 720).

The number is set, the first that says one:

1. for one image, by its key: `ImageKey::with_colors(Some(16))`, or for a 3D view
   `Raster3d::builder().sixel_colors(16)` (`city_racer --output sixel
   --sixel-colors 16`). It is a hint inside the process: a serialized key has none;
2. for all an application shows, by the `ImageConfig` its presenter is given:
   `SixelOptions::default().approximated(16)`.

An image that has at most 256 colours keeps them all in either case;
`SixelOptions::colors` lowers that.

Quantizing on the GPU is not worth it: choosing the palette takes 1 to 7 ms of a
racer frame, and the pixels must come back to be written as text anyway.

### What one encode costs

Minimum / median of one thread of a Ryzen 9 7945HX in a release build, at a load
of about 20: 100 encodes at 320 x 320 and 25 at 1280 x 720, the palettes taking
turns. Cycles are the thread's own in user space. Each picture is encoded alone,
with no earlier palette to keep.

| Picture | Colours | ms | million cycles | bytes | PSNR, dB |
| --- | --- | ---: | ---: | ---: | ---: |
| gradient, 320 x 320 | fixed cube (before) | 0.56 / 0.60 | 1.94 / 2.00 | 20,619 | 24.9 |
| gradient, 320 x 320 | 128 registers (default) | 5.82 / 6.24 | 15.67 / 16.33 | 17,759 | 30.9 |
| gradient, 320 x 320 | 16 registers | 4.06 / 4.40 | 9.65 / 10.09 | 5,339 | 21.6 |
| gradient, 1280 x 720 | fixed cube (before) | 4.45 / 4.69 | 15.17 / 15.88 | 119,275 | 24.8 |
| gradient, 1280 x 720 | 128 registers (default) | 21.25 / 22.63 | 70.80 / 72.58 | 133,142 | 30.6 |
| gradient, 1280 x 720 | 16 registers | 15.58 / 16.69 | 52.37 / 53.44 | 40,910 | 21.1 |
| test picture, 1280 x 720 | fixed cube (before) | 4.29 / 4.46 | 14.85 / 15.23 | 183,769 | 24.9 |
| test picture, 1280 x 720 | 128 registers (default) | 27.69 / 28.63 | 94.90 / 97.56 | 572,342 | 40.8 |
| test picture, 1280 x 720 | 16 registers | 18.07 / 18.94 | 62.70 / 64.07 | 187,145 | 34.6 |

**An animation pays this for every new picture.** The palette often stays the
same, but every pixel is counted to know that. Of a moving frame at 128
registers, in ms (the search was timed on its own, so the last two columns are
approximate):

| Picture | fixed cube, whole | 128 registers, whole | choosing | colour search | the rest |
| --- | ---: | ---: | ---: | ---: | ---: |
| gradient, 320 x 320 | 0.6 | 4.6 | 1.4 | 2.6 | 0.6 |
| gradient, 1280 x 720 | 4.5 | 21.3 | 7.1 | 8.1 | 6.0 |
| test picture, 1280 x 720 | 4.4 | 29.0 | 7.2 | 6.2 | 15.6 |
| racer, day, 1600 x 960 | 5.9 | 10.4 | 4.2 | 1.1 | 5.1 |
| racer, night, 1600 x 960 | 6.1 | 10.8 | 4.4 | 1.1 | 5.3 |

**Pictures of at most 256 colours** keep each of them, undithered, to sixel's
hundredths. They need no histogram for the quantizer: pixels are counted by colour,
and go into a histogram only once there is a colour too many (or two colours share a
slot of the count). Before, every picture had one made of all its pixels. Same bytes, minimum of two times 40
encodes at a load of about 18, the two builds taking turns. "Colours" are the RGB
colours of the source; those that round to the same hundredths share a register.

| Picture | Colours | Registers | bytes | whole, ms | choosing, ms | choosing, million cycles |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| terminal, plain text, 1456 x 720 | 182 | 72, exact | 270,498 | 12.2 to 11.0 | 3.3 to 2.2 | 11.6 to 7.9 |
| diagram, 640 x 240 | 6 | 6, exact | 1,622 | 0.89 to 0.75 | 0.43 to 0.28 | 1.5 to 1.0 |
| terminal, coloured diff, 1456 x 720 | 736 | 117 | 152,645 | 9.0 to 8.7 | 2.8 to 2.4 | 9.9 to 8.4 |
| chart, 800 x 400 | 853 | 128 | 8,918 | 1.85 to 1.67 | 0.83 to 0.61 | 3.0 to 2.1 |
| test picture (photo), 1280 x 720 | 23,785 | 128 | 572,342 | 26.3 to 26.3 | 6.8 to 6.6 | 24.0 to 23.7 |

Smooth text in several colours soon has more than 256, as the diff does: it is then
off by at most 6 of 255 in a channel.

Possible later work, an estimate:

- **Counting every fourth pixel** when choosing: about 3.5 ms at 1280 x 720. It could
  miss small areas of a new colour, so the quality needs measuring.

Not building a new palette to compare with the last would save only about 0.5 ms.

## Read-only transport/base64 audit

Source observations from the initial ownership-v1 checkout (names are more
stable than evolving line numbers; other lanes may subsequently implement
these):

- `codec/base64.rs::base64_encode` allocates the padded string and pushes four
  characters per three bytes. `base64_decode` allocates and accepts nonalphabet
  bytes permissively. Do not silently make parsing stricter as a perf change.
- `codec/kitty.rs::encode_transmit_chunks` collects chunk slices, allocates one
  base64 string plus a formatted command per chunk, then retains `Vec<Vec<u8>>`.
  At 1280 × 720 RGBA the payload expansion alone is 4/3, independent of content.
- `codec/iterm2.rs::encode_body` and `encode_body_with_cells` allocate a base64
  string and copy it into the returned body. PNG encoding costs are separate.
- `ipc_convert.rs::pane_image_to_ipc` clones raw bytes before passing a borrowed
  slice into `compress_image_payload`; the no-compression/small-payload branch
  copies again with `to_vec`. Compression benefits depend on source protocol;
  Kitty raw traffic is intentionally skipped by the existing policy.

Candidate follow-up changes from that audit, outside this lane; reconcile with
current owner changes before applying:

1. Borrow `img.payload.raw.as_deref().unwrap_or_default()` in `pane_image_to_ipc`
   to eliminate the intermediate raw clone while retaining owned IPC output.
2. Add a checked append-to-buffer base64 helper preserving the standard alphabet
   and padding. Write Kitty/iTerm2 headers and encoded payload directly into one
   reserved command buffer; iterate raw chunks without collecting slice pointers.
3. Consider a streaming Kitty command writer only with explicit candidate-state
   commit/repair semantics. Partial writes must not mark uploads successful.
   Keep the 4096 encoded-byte chunk budget, repeated geometry, `m=1/m=0`, and
   `q=2` suppression. Benchmark allocation changes separately from cache reuse.
4. Cache decoded/prepared content with bounded byte/count eviction and stable
   identity/content/geometry/protocol keys; preserve crop, occlusion, hiding,
   deletion, reset, and failure repair. Do not use unbounded global caches.

No codec, model, registry, transport, or core implementation is changed by this
lane. Suggestions require their owners' correctness review and measurements.

## TUI Sixel cold/warm audit (read-only)

A reported warm sample slower than cold is not yet attributed by measurement.
The current source path is `TuiImageCompositor::render` → `render_candidate`
→ `render_image_clipped`. The clipped cache retains encoded non-Kitty output;
`cache.find` success skips pixel preparation and Sixel encoding, then writes the
cached encoded bytes. Repeated encoding is therefore expected on misses,
eviction, or changed source/crop/size/protocol/cell metrics, not an ordinary
hit.
Sixel is stateless on the host: warm still emits its complete encoded image.

Warm work that remains in the adapter:

- `render` clones `self` before rendering. Derived `Clone` deep-copies the
  payload map and registry images; `decoded` entries also retain owned source
  `TuiPayload` byte vectors alongside shared decoded results. Cold state has
  fewer owned buffers than warm state.
- `decode_cached` on a hit clones `(*entry.2)` (`ImagePayload`), including its
  decoded `PixelBuffer::data`, before cropping. Partial crop allocates and copies
  another pixel buffer. Full crop avoids that extra crop buffer, not the clone.
- Payload identity checks and both adapter/compositor cache lookup compare byte
  vectors; hits still scan content. Cache Arc handles avoid copying prepared
  bytes, but do not eliminate these byte comparisons.
- Each render recreates image vectors and output `Vec`, and warm Sixel still
  copies cached encoded bytes into output. Registry replacement drops old owned
  images. Candidate state destruction/allocation is part of the public render
  timing; scene reconciliation is not.

At 1280 × 720 each RGBA clone is 3,686,400 bytes; do not interpret a zero
encode
or preparation counter as zero memory traffic. The public TUI adapter does not
expose its decode/preparation counters, so the harness reports unavailable
counts as zero there. A targeted owner follow-up could expose those counters,
measure allocations/copied bytes, and move immutable payload ownership to shared
handles without moving application authority or bypassing candidate commit.
Do not remove failure-safe cloning until an equivalent commit/repair design is
proved. The production adapter now retains shared immutable, uncropped sources;
candidate clones share source buffers and clip changes reuse the decoded source.

## Local informational measurements

On the Nix-selected Rust 1.96.0 toolchain, release profile with
`kitty,sixel,iterm2`, 1280 × 720 fixtures:

| Case                                                   | Reference median | Optimized median | Samples |
| ------------------------------------------------------ | ---------------: | ---------------: | ------: |
| Palette Sixel encoding                                 |        293.54 ms |          4.11 ms |       5 |
| Detailed Sixel encoding                                |        353.50 ms |         46.45 ms |       3 |
| Kitty deliberately invalidated upload / retained frame |         17.63 ms |         0.254 ms |       5 |

The frozen Sixel reference and optimized encoder produced identical bytes
(144,262 palette; 4,115,157 detailed). The Kitty comparison used identical
source and geometry: invalidation emitted 4,962,060 bytes / 1,200 upload chunks;
retention emitted 40 bytes / zero uploads. Warm TUI Sixel rendering measured
0.395 ms median after sharing source buffers. These are terminal-free harness
results, not nested-terminal latency or CI thresholds.

Commands: `cargo bench -p bmux_image --bench image_pipeline --features
kitty,sixel,iterm2 -- --iterations 5 --json` (palette) and the same command with
`--iterations 3 --fixture detailed --json`. Measurements ran alongside workspace
validation and other processes, not an isolated machine. Linux 6.12.74,
x86_64, AMD Ryzen 9 7945HX, 32 logical CPUs, 30 GiB RAM, `powersave` governor.
Rust commit `ac68faa20c58cbccd01ee7208bf3b6e93a7d7f96`, LLVM 22.1.2.
Source base: `73b533482f807408d352babc00de43011417ad01` plus this image-pipeline
diff. `flake.lock` SHA-256:
`279d8c78e730c6b30e497f20ce8140ffcf6f8ec8285fd9162e1fd0b5b475052e`.
Benchmark executable SHA-256:
`6c39edfaf06928787f822f4bd0577270d15d1e920acb0af4927a79ffb20e4417`.

## Validation limitation

Focused image, transport, TUI runtime, rich presenter and pane image tests pass,
as do CLI tests, clippy, dependency checks, workspace builds, PTY smoke and the
compatibility matrix. Full nextest is **not green**: completed runs recorded
sandbox-startup failures in unrelated playbook fixtures (5,408/5,409 passed on
the final-source run). A serialized rerun encountered unrelated interactive
recording deadlines under concurrent external test load and was interrupted
following the user's explicit exception. Assertions and deadlines were not
relaxed. Failure logs remain in `/tmp/image-perf-nextest-v4.log` and
`/tmp/image-perf-nextest-scheduled.log`; these local paths are not durable CI
artifacts. Rerun the full suite on a quiescent host before claiming full-suite
acceptance.

## Actual nested-terminal reproduction (separate)

A pure encoder microbenchmark cannot establish visible correctness or nested
terminal transport throughput. For real reproduction, use an explicitly owned
isolated BMUX runtime and a child PTY under a known host terminal; never repoint
an active user's daemon. Record host terminal/version, TERM/profile/cell pixel
size, selected image protocol, BMUX client and daemon artifact hashes and
compatibility, isolated config/state endpoint, terminal size, and recording
identity. Display the same fixture inside the nested pane, record cold and warm
redraws, then movement, clipping/overlay, hide/reveal, resize/reflow,
normal/alternate screen transitions, deletion/reset, and injected output
failure.

Capture wire bytes/chunks and decode/preparation counts alongside recording
frames and verify scrollback anchors and committed output. CLI attach
integration
and rich presenter repro commands belong to the coordinator; this document does
not invent a command or claim a nested run was performed. Keep nested timings
separate from pure benchmark JSON and run release repetitions without a CI time
threshold. Retain exact commands and machine/profile metadata with results.
