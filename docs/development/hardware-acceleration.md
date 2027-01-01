# Hardware acceleration

How bmux uses what the machine offers (CPU instruction sets, cores, GPUs, video
encoders), and what each step measured. Every accelerated path keeps a correct
CPU fallback. One section per workstream; a section belongs to its workstream.

Rules that hold everywhere:

- **CPU versions are bit-exact.** Which one ran never shows in a result.
- **Measured or dropped.** A version that does not win on real work is removed
  or opt-in, with its number written down here.
- **Simulations use the portable version**, whatever the host's CPU.

## HW0: CPU dispatch and baselines

`bmux_cpu_dispatch` (`packages/cpu-dispatch`) picks the version of a kernel to
run. bmux ships one binary per architecture, compiled for the oldest CPU it
supports (SSE2 on x86-64, NEON on aarch64), so anything newer is chosen while it
runs.

### Tiers

| Tier | CPU features | For |
| --- | --- | --- |
| `Portable` | the target's baseline | always there |
| `Ssse3` | SSSE3 | byte shuffles |
| `Sse41` | SSE4.1, SSSE3 | rounding, blends |
| `Pclmul` | PCLMULQDQ, SSE4.1, SSSE3 | CRC folding |
| `Avx2Fma` | AVX2, FMA, BMI1, BMI2, LZCNT, POPCNT | float kernels, 32-byte integers |
| `Neon` | NEON (every aarch64 CPU) | hand-written versions only |
| `Crc`, `Pmull`, `DotProd` | NEON and the CRC-32, AES, dot product extensions | checksums, integer sums |

`f64::mul_add` is a library call on baseline x86-64. Compiling the same body for
`Avx2Fma` turns it into one instruction, with the same bits.

A tier is a row in `__tier_features!` and a variant of `Tier`. AVX-512 has none:
add one when a kernel shows a gain with it.

### Writing a kernel

```rust
bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Neon = arm::fog_row];
    /// Mix a row toward the sky.
    pub(super) fn fog_row(color: &mut [Rgb], depth: &[f64], fog: Fog) -> u64 {
        // The portable body; Avx2Fma runs it too, compiled for AVX2 and FMA.
    }
}
```

The crate's documentation describes the macro. In short:

- Give a kernel a row, a tile or a buffer, never a pixel. A dispatched call costs
  about 2 ns.
- Take slices and plain values as arguments. Generics, lifetimes and closures
  work; `self` and patterns do not.
- Mark every helper in the hot loop `#[inline(always)]`. One that is not inlined
  keeps the baseline's instructions.
- A hand-written version is a safe `#[target_feature]` function. The compiler
  refuses it if its tier lacks a feature it needs, and no `unsafe` is needed to
  hook it up.
- `Neon` with the portable body is that body again: do not list it.

Prove the versions equal with `testing::assert_tiers_equal`, or
`testing::for_each_tier` around a property test, and compare floats by their bits.
Measure with `testing::report_throughput` inside `for_each_tier`.

### aarch64 on an x86-64 Linux machine

`nix develop .#aarch64 --command cargo test -p CRATE` builds a crate's tests for
aarch64 Linux and runs them under QEMU's user-mode emulation, with every extension
the tiers name. It proves hand-written NEON versions equal to the portable one; it
says nothing about their speed. It suits crates that compile no C.

### Choosing less

In order of precedence:

1. The features `force-portable` and `simulator` always run the portable version.
2. `BMUX_CPU_TIER`: `auto`, `portable` (or `off`), `ssse3`, `sse41`, `pclmul`,
   `avx2`, `neon`, `crc`, `pmull`, `dotprod`. It also caps every scope. A value that
   is none of these is ignored, and `selection().ignored_environment` reports it.
3. `with_limit(limit, || ...)`: one consumer's setting, on the calling thread. Work
   given to other threads opens its own scope there.
4. `set_process_limit(limit)`: once, before the first kernel runs. It fails if the
   process already uses other tiers.
5. Everything the CPU has.

`selection()` says what was chosen, out of what, and what decided it;
`tier_name()` is for telemetry. A plugin loaded as a dynamic library has its own
copy of these settings: it follows the environment variable, not the host's
`set_process_limit`.

### Simulations

`simulation/support` depends on the crate with its `simulator` feature, so in every
simulation built on it `active()` is a constant and no kernel asks the CPU or reads
the environment. The scanner (`cargo sim NAME --check`) needs no
`// simulation-safe:` annotation and no metadata table:

- With the feature, the detecting code is compiled out and not scanned.
- Without it, the read of `BMUX_CPU_TIER` and the cached choice are findings, so a
  simulation that forgets the feature fails its check.

A crate that simulations run only adds `bmux_cpu_dispatch = { workspace = true }`.
A simulation without `sim_support` that comes to link a kernel (the consensus
ones link no crate with one) must enable the feature itself.

Checked by linking a kernel from `bmux_terminal_grid`, which all three run: the
pane-runtime, pty and local-terminal checks pass, and pane-runtime's fails with the
feature removed.

### Baselines

What stands out:

- On 8 MiB, `Fingerprint` is no faster than SipHash: it hashes one 8-byte word at a
  time, each waiting for the last.
- The terminal parser takes non-ASCII text at half the speed of ASCII (since fixed, see HW3).
- Drawing at pixel density takes two to four times a 30 Hz frame, at its fastest.

Recorded with the kernels as they were at `bc728be7d` (only benchmarks and
`bmux_cpu_dispatch` added), before any was dispatched. Every number is the
baseline x86-64 (SSE2) build, single-threaded.

Machine: AMD Ryzen 9 7945HX (16 cores, 32 threads), Linux 6.12, rustc 1.99.1.
It was shared, with a load average of 40 to 65, and it shows: the
fastest times of two runs of the script differed by up to 1.8 times (PNG
encoding). Each number is the better of the two. To judge a change, time both
builds in turn on one machine rather than against this table:

```sh
nix develop --command scripts/bench-kernels.sh            # all groups
BMUX_CPU_TIER=portable scripts/bench-kernels.sh raster    # one group and tier
```

Rates count decoded bytes (RGBA for images). The tier column shows what
dispatched kernels may use, not what an undispatched one was compiled for.

| Kernel | Fastest ms | Median ms | MB/s at the fastest |
| --- | ---: | ---: | ---: |
| PNG encode fast, photo 1024x768 | 11.12 | 13.25 | 283 |
| PNG decode (fast), photo 1024x768 | 11.91 | 12.84 | 264 |
| PNG encode balanced, photo 1024x768 | 463.18 | 522.33 | 7 |
| PNG decode (balanced), photo 1024x768 | 8.33 | 11.76 | 378 |
| PNG encode fast, ui 1024x768 | 0.98 | 1.30 | 3204 |
| PNG decode (fast), ui 1024x768 | 0.43 | 0.52 | 7299 |
| PNG encode balanced, ui 1024x768 | 6.92 | 7.67 | 455 |
| PNG decode (balanced), ui 1024x768 | 0.32 | 0.40 | 9960 |
| PNG encode fast, landscape 1280x960 | 15.23 | 16.32 | 323 |
| PNG decode (fast), landscape 1280x960 | 16.74 | 17.70 | 294 |
| PNG encode balanced, landscape 1280x960 | 601.87 | 704.40 | 8 |
| PNG decode (balanced), landscape 1280x960 | 15.85 | 19.02 | 310 |
| JPEG decode 4:2:0, landscape 1280x960 | 10.33 | 12.55 | 476 |
| WebP lossy decode, landscape 1280x960 | 31.66 | 36.46 | 155 |
| Lanczos3 3840x2160 to 960x540, source bytes | 92.94 | 115.64 | 357 |
| CRC-32, 16 MiB | 8.42 | 9.01 | 1994 |
| Adler-32, 16 MiB | 1.53 | 2.20 | 10937 |
| base64 encode, 8 MiB | 19.60 | 23.90 | 428 |
| base64 decode, 8 MiB | 37.74 | 49.13 | 222 |
| SipHash-1-3, 8 MiB | 1.69 | 2.03 | 4962 |
| Fingerprint, 8 MiB | 1.64 | 1.71 | 5131 |
| VT parser and grid, ASCII text | 112.30 | 118.66 | 37 |
| VT parser and grid, ASCII text with a style per word | 49.12 | 52.98 | 85 |
| VT parser and grid, box drawing | 236.39 | 280.26 | 18 |
| VT parser and grid, CJK text | 228.50 | 258.17 | 18 |
| VT parser and grid, Latin text with accents | 205.55 | 285.24 | 20 |

#### Racer frames

Wall time of `draw` at 200 x 60 cells, over 360 frames; the pixel scenarios also
draw the view at 8 x 16 pixels per cell:

| Scenario | Fastest ms | Median ms |
| --- | ---: | ---: |
| `racer/drive` | 5.12 | 7.81 |
| `racer/drive-dithered` | 6.06 | 9.24 |
| `racer/drive-pixels` | 60.16 | 86.22 |
| `racer/night-pixels` | 116.89 | 177.14 |

`docs/perf-baselines/render/racer-linux.json` holds the reproducible metrics
(instructions for `draw`, per frame):

| Scenario | Linux x86-64 | macOS arm64 | Allocated bytes |
| --- | ---: | ---: | ---: |
| `racer/drive` | 44.0M | 24.2M | 50,558 |
| `racer/drive-dithered` | 54.7M | 33.3M | 50,558 |
| `racer/drive-pixels` | 483.0M | 256.3M | 9,469,109 |
| `racer/night-pixels` | 964.4M | 412.5M | 9,472,869 |

The x86-64 build runs about twice the instructions. In `racer/drive-pixels` 24%
of them are inside `fma` itself (`perf record -e instructions:u`), not counting
what each call makes its caller save and reload. The macOS file predates the
racer's last change (`4618c91b1`), so the two do not draw exactly the same frames.

## HW7: GPU context, adapter choice and `[rendering]`

Three crates, so that only programs that draw link a graphics API:

| Crate | Links wgpu | What it does |
| --- | --- | --- |
| `bmux_render_policy` | no | Settings with their sources, adapter ranking, and `resolve`: what a renderer runs on and why. Pure functions. |
| `bmux_gpu` | yes | Enumeration, the device, loss and retry, self-checks, readback, pipeline cache. |
| `bmux_gpu_probe` | yes | The `bmux-gpu-probe` executable behind `bmux render backends`. |

The user's side (settings, variables, the command) is in
[operations.md](../operations.md#rendering-hardware).

### Using it from a renderer

```rust
use bmux_gpu::{ContextOptions, SharedGpu, check_device};
use bmux_render_policy::{Consumer, gpu_request};

// The merged settings: defaults, [rendering], [rendering.<consumer>], environment.
let settings = config.rendering.settings(Consumer::Raster3d);
// None: draw on the CPU and leave the GPU alone.
let Some(request) = gpu_request(Consumer::Raster3d, &settings) else { return cpu() };
let gpu = SharedGpu::process();
let context = gpu.acquire("raster3d", &request, &ContextOptions::default())?;
gpu.self_check("raster3d", &context, |context| {
    check_device(context)?;
    compare_with_the_cpu_renderer(context)
})?;
```

- `gpu_request` applies the same rules as `resolve`, so the listing is true. A
  renderer that also has a CPU path gets hardware adapters only unless the user
  asks for more; bterm, which has none, gets a software adapter for
  `backend = "cpu"`.
- An error means "draw on the CPU for now". Asking again each frame is cheap:
  a driver is touched only when the retry wait is over.
- `acquire_for_window` takes a `WindowTarget` and returns the surface with the
  context: an OpenGL adapter comes from another instance than a Vulkan one, so a
  surface cannot be made in advance.
- `SharedGpu::prefer(Power::High)` before the first `acquire` asks for the faster
  GPU for everyone. A renderer whose settings rule out the shared adapter gets a
  context of its own; compare `ContextId`s before sharing a texture.
- Check `context.is_lost()` each frame (one atomic load). The context owns the
  device's error and loss callbacks: do not replace them; use error scopes, or
  `take_error`.
- Log `context.summary()`: one line with adapter, kind, API, driver, reason and
  granted features.
- When a renderer gains a GPU path, threads or SIMD kernels, or starts to follow
  these settings, change its entry in `Consumer::support`. Settings, warnings and
  the listing follow from it.

### CPU threads and SIMD

- SIMD levels are `bmux_cpu_dispatch`'s. `[rendering] simd` limits every kernel of
  a bmux process: the CLI and the server set it before the first kernel runs. A
  renderer with settings of its own wraps its work in
  `with_limit(settings.simd.value, ...)`. `BMUX_CPU_TIER` beats both.
- `resolve(...).cpu_threads.value` is the thread count to use. For HTML:
  `document.set_layout_threads(n)`.

### Choosing an adapter

`choose` ranks hardware by `power` (integrated first for `low`, discrete first
for `high`), then devices of unknown kind, virtual ones, and software. Among
equals Vulkan, Metal and Direct3D 12 come before OpenGL. OpenGL is started only
when the others offer nothing better than a software adapter, or a setting names
one of its adapters. An adapter that cannot draw to the window or gives no device
is passed over, with a warning.

### Loss and self-checks

After a loss or a failed device the next attempt waits 2 s, doubling to 120 s,
and stops after 6 failures in a row; a context that lived 5 minutes clears the
count. A request no adapter fits is not repeated in the session. A self-check
runs once per renderer and adapter and session; a difference or a panic keeps
that renderer, and only it, off that adapter for the session, with a log warning
and an entry in `SharedGpu::checks`.

### Why the probe is a separate program

`bmux` is a headless program: `bterm_architecture` forbids it, its server and its
client from depending on wgpu, even optionally. The size and start time alone
would not have decided it (release build, x86-64 Linux):

| | `bmux` | wgpu linked into it | `bmux-gpu-probe` |
| --- | --- | --- | --- |
| Size | 398.8 MB | 401.5 MB (+2.7 MB, 0.7%) | 5.2 MB |
| `bmux --version`, median of 80, two rounds | 160 and 75 ms | 146 and 71 ms | |

The start times were taken in turns on a busy machine: their difference is noise.

The probe also keeps a crashing driver out of `bmux`: the listing reports a crash
as that adapter's failure. `bmux` looks for it only beside its own executable.
When it is missing, the listing says so, with the path, and gives the adapters as
unknown (`null` in JSON), never as none.

Everything that ships `bmux` ships it: releases (`bin-packages` in
`clippier.toml`), `cargo xtask build`, `stage` and `install` (slots included) and
the Bterm bundle. `cargo build` makes it too; `cargo build -p bmux_cli` does not.

Static musl builds cannot load drivers, so their probe finds no adapter; the
listing says that too.

Drivers are loaded by one thread at a time (`adapters::instance`): the Vulkan
loader crashes when two threads look for drivers at once, which the crate's own
tests hit.

### Tested on

A Ryzen 9 7945HX's Radeon 610M (RADV, Mesa 25.2.6), lavapipe (LLVM 21.1.7) and
the same Radeon through OpenGL: enumeration, naming each by index, and drawing
and computing the check pattern on each. Live discrete selection was **not run**: the
machine's RTX 4070 was in an error state (`nvidia-smi`: "GPU requires reset") and
its Vulkan driver did not load. Discrete ranking is covered by unit tests over
adapter lists.

## HW3: terminal parser

Text other than ASCII is printed in runs, as ASCII is: `Perform::print_text` gets a whole run, and
the grid writes it a row segment at a time. Two adjacent characters are written this way only if
both stand apart (`bmux_unicode_segmentation::stands_apart`, read from the segmentation tables), so
no rule can join them. The first character of a run, and every one that may join another, is
printed alone against the cell on screen. A run may therefore begin or end anywhere in a cluster.

The end of plain ASCII is found eight bytes at a time in integer arithmetic. There is no SIMD
kernel: the whole parser is about a fifth of the time to repaint ASCII, and less when text scrolls.

`packages/terminal-grid/tests/bench_parser.rs`, 200x60 grid, 4 KiB reads, 1000 lines of
scrollback, Ryzen 9 7945HX with other work running (load above 20). The fewest of five
alternating runs:

| Stream | Instructions per byte | Cycles per byte |
| --- | --- | --- |
| box drawing, repainted | 490.9 → 97.9 | 100.4 → 22.8 |
| CJK, repainted | 554.5 → 109.6 | 112.4 → 28.3 |
| box drawing, scrolling | 558.3 → 147.5 | 128.5 → 39.3 |
| CJK, scrolling | 604.2 → 175.4 | 129.2 → 47.2 |
| Latin with accents | 490.3 → 209.4 | 116.6 → 64.7 |
| emoji and combining marks | 403.3 → 337.1 | 93.6 → 77.5 |
| ASCII, repainted | 27.6 → 22.6 | 7.1 → 5.4 |
| ASCII, scrolling | 212.9 → 82.9 | 64.7 → 21.5 |
| ASCII, short lines | 256.5 → 134.3 | 70.6 → 31.5 |
| ASCII, a style per word | 151.8 → 125.7 | 38.9 → 28.2 |
| cursor moves and styles | 81.9 → 84.3 | 17.1 → 17.2 |

A row scrolled off the screen is encoded for history straight from its cells, a line of plain
ASCII in one copy, and the rows of a line without wide cells are counted by division.

### Full history

A pane's scrollback is limited to its configured lines and to 8 MiB, counted as stored, including
what each line costs besides its text. It used to be counted as decoded cells, which kept fewer than
1,800 full lines of plain text at 190 columns. `tests/bench_history.rs`, 190x50 grid, the default
10,000 lines, best of 15 with other work running:

| Line | Lines kept | Memory, MiB | Copy mode opens, ms |
| --- | --- | --- | --- |
| plain ASCII | 1,766 → 10,000 | 0.7 → 3.3 | 0.25 → 0.67 |
| ASCII, a few styles | 1,928 → 10,000 | 1.4 → 6.8 | 0.26 → 0.75 |
| CJK | 3,187 → 10,000 | 2.5 → 7.6 | 0.36 → 0.87 |
| a style in every cell | 4,793 | 8.4 | 1.7 |
| a combining mark in each line | 8,004 | 8.1 | 1.4 |

The last two were not measured before the change. Text that changes style in every cell keeps fewer
lines than configured; of plain ASCII, about 29,000 would fit. Memory includes the screen.

What the server keeps for one wide pane with much styling (420x90, the `plain-stream` text of the
render benchmarks: screen, history, parser and output buffer) grew from 1.9 to 9.3 MB, for 800 and
6,793 lines. Once history is full, replaying the text 50 times more takes no further memory.

Attaching and resizing take as long as before (under 1 ms), and showing the top of history takes 1 ms
instead of 12, since the lines below it are no longer decoded. Copy mode copies what a pane holds,
and all such copies together may hold 48 MiB.

The protocol tracker still looks for the next escape a byte at a time. `memchr` made plain ASCII
about 20 times faster there, but text with an escape every few bytes 2 to 26% slower, at each of four
code alignments.

## HW4: IPC transport

### Reading frames

`FrameReader` (`packages/ipc/src/transport/frame_reader.rs`) reads into a 64 KiB buffer it keeps, and
decodes frames where they lie. A longer frame is read into a second buffer, reused while long frames
keep coming. Everything received stays in the reader, never in the future, so a receive dropped by a
timeout or `select!` loses nothing. The two halves of a split Unix stream share no lock around their
reads and writes; dropping the write half now ends the stream for the peer.

### Frame read times

`scripts/bench-ipc-transport.sh OLD NEW` runs two builds of
`packages/client/benches/ipc_transport.rs` alternately. Seven rounds on a busy Linux machine (load 16
to 24), old being `c65a2a538`; the receiver's cost per frame, lowest / median:

| Frame | Old CPU | New CPU | Old user cycles | New user cycles |
| --- | ---: | ---: | ---: | ---: |
| 100 B | 6.85 / 7.21 us | 1.02 / 1.23 us | 1,981 / 2,024 | 524 / 568 |
| 16 KB | 8.87 / 10.28 us | 3.20 / 3.81 us | 3,954 / 4,290 | 1,979 / 2,333 |
| 1 MB | 923 / 1,093 us | 128 / 141 us | 342,436 / 356,765 | 106,419 / 112,307 |

Part of this is not the buffer: the old reader read the clock four times a frame, and this machine's
clock source (`hpet`) makes each a system call. Frames are now timed only when IPC timing is traced.
Expect less on a machine whose clock source is `tsc`. The frames were sent without pause; a frame that
arrives alone gains less, since there is nothing to read with it.

`recvfrom` calls per frame fell from 2 to 0.006 (100 B) and 0.25 (16 KB), and rose from 3.8 to 6.1 for
1 MB frames, counted under strace.

Possible later work: `switchy_async`'s driver allocates a small list each time it wakes for data
(`Driver::dispatch`), which is why a 1 MB frame, read in several waits, takes about six allocations.
It could keep the list.

Images hardly change: 30 images a second of 1920x1080 cost the client 6.10 / 6.82 ms each before and
6.43 / 6.65 ms after. Compression and JSON are nearly all of that.
That benchmark sends raw pixels. A real server encodes a Kitty program's pixels as PNG first, so these
two numbers do not describe an image in a pane.

### Fetching images

This fixes a bug first: images had to fit in one reply of a plugin, 1 MiB of JSON, and larger ones
were dropped silently. With a real server and client on one machine, PNGs of 60, 198 and 270 KB were
shown, and 300 KB, 1.5 MB and a 1920x1080 photo never.

The server announces images; the client fetches their bytes in parts of at most 240 KiB
(`packages/cli/src/runtime/attach/image_fetch.rs`), apart from keys and frames. What it has asked for
and not received is bounded (`image_pace.rs`): a constant 480 KiB on the same machine, and to other
machines a window that starts at 64 KiB, grows while parts come back in time, shrinks when they wait
in a queue, and never exceeds 960 KiB.

**Simulated, not measured on a network**: the module's own model of a link that sends one part after
another, for 20 seconds, without the first two. "Echo waits" is how long the echo of a key would wait
behind image parts, longest (mean). The simpler variant is a constant window of 256 KiB, in parts of
32 KiB.

| Round trip, rate | Used, adapting | Echo waits, adapting | Used, constant | Echo waits, constant |
| --- | ---: | ---: | ---: | ---: |
| 20 ms, 1 Mbit/s | 100% | 45 (45) ms | 100% | 1,815 (1,815) ms |
| 20 ms, 2 Mbit/s | 100% | 111 (54) ms | 100% | 897 (897) ms |
| 20 ms, 5 Mbit/s | 100% | 77 (40) ms | 100% | 347 (347) ms |
| 20 ms, 10 Mbit/s | 100% | 52 (30) ms | 100% | 163 (163) ms |
| 20 ms, 20 Mbit/s | 100% | 57 (31) ms | 100% | 71 (71) ms |
| 20 ms, 50 Mbit/s | 100% | 54 (29) ms | 100% | 16 (16) ms |
| 150 ms, 1 Mbit/s | 97% | 243 (87) ms | 100% | 1,685 (1,685) ms |
| 150 ms, 2 Mbit/s | 92% | 116 (44) ms | 100% | 767 (767) ms |
| 150 ms, 5 Mbit/s | 96% | 137 (30) ms | 100% | 217 (217) ms |
| 150 ms, 10 Mbit/s | 94% | 89 (18) ms | 100% | 33 (33) ms |
| 150 ms, 20 Mbit/s | 92% | 80 (14) ms | 64% | 0 (0) ms |
| 150 ms, 50 Mbit/s | 71% | 4 (0) ms | 27% | 0 (0) ms |

**Measured** with a real server and client in a network namespace, 150 ms there and back, three runs
of each build in turn, on a machine with other work (load 15 to 29). A program in the pane shows one
image and echoes keys, one typed after the other came back; without an image an echo takes 155 ms.
"Before" is 846598ab3. Before, an image was part of the reply that the pane's text waited for too.

| Link, image | Image shown, before | After | Slowest echo, before | After | Median echo, after |
| --- | ---: | ---: | ---: | ---: | ---: |
| 10 Mbit/s, 270 KB PNG | 1.7 to 2.2 s | 1.7 to 2.0 s | 1.7 to 2.1 s | 0.5 s | 161 to 178 ms |
| 2 Mbit/s, 270 KB PNG | 5.0 to 5.2 s | 2.2 to 2.4 s | 4.8 to 5.1 s | 0.6 s | 192 to 237 ms |
| 10 Mbit/s, 1.5 MB PNG | never | 3.2 to 3.6 s | | 0.5 to 0.6 s | 178 to 192 ms |
| 2 Mbit/s, 1.5 MB PNG | never | 10.2 to 10.3 s | | 0.6 to 1.5 s | 252 to 262 ms |
| 10 Mbit/s, 1920x1080 RGBA | never | 6.4 to 7.1 s | | 0.6 to 0.7 s | 177 to 189 ms |

Bytes on the wire for one image, without a limited rate (both directions, with headers):

| Image | Before | After |
| --- | ---: | ---: |
| 60 KB PNG | 225 KB | 68 KB |
| 270 KB PNG | 996 KB | 293 KB |
| 300 KB PNG | never shown | 328 KB |
| 1.5 MB PNG | never shown | 1.58 MB |
| 6 MB PNG | never shown | 6.24 MB |
| 8.3 MB of RGBA pixels, 1920x1080 | never shown | 3.69 MB |

A program that prints a log without pause for 8 seconds sent 96 to 100 MB over the wire before, and 69
to 70 MB after (113 MB with compression off). Both sides use more CPU time then (the server 13 to 19%,
the client 25 to 30%), because the client gets to draw about 40% more frames a second. For each frame
the server uses 2.0 ms where it used 2.6, and the client 1.1 ms as before (two runs of 6 seconds).

An idle client wakes no thread in 20 seconds, with an image on screen or in a hidden tab or without
one.

The window adapts because the constant one holds up typing for 0.2 to 1.8 s on slow links and leaves
most of a fast, distant one unused. The constant one is better where it happens to fit, as at 150 ms
and 10 Mbit/s.

## HW5: CRC-32 and Adler-32

`switchy_deflate` (in MoosicBox) checksums PNG chunks, zlib and gzip streams and
WOFF tables with the CPU's vector instructions. It picks the version itself, with
the standard library's feature detection, once an input is long enough to gain:

| Checksum | Version | From |
| --- | --- | --- |
| CRC-32 | x86-64 VPCLMULQDQ folding, 512-bit (AVX-512) or 256-bit (AVX2) | 256 bytes |
| | x86-64 PCLMULQDQ folding (SSE4.1) | 64 bytes |
| | aarch64 PMULL folding | 128 bytes |
| | aarch64 CRC-32 instructions | 8 bytes |
| Adler-32 | x86-64 AVX2 | 64 bytes |
| | aarch64 NEON | 64 bytes |

Shorter inputs and other CPUs run the portable code. Every version computes the
same exact integer function, and the crate's tests hold each to the portable one
at every length up to 1100 bytes, every alignment, the largest sums and random
inputs. It does not go through `bmux_cpu_dispatch`, so `BMUX_CPU_TIER` has no
effect on it.

### Measured

GB/s on a Ryzen 9 7945HX (Zen 4) under a load average of about 50: the best of 60
runs, repeated twice, the lower result.

| Input | CRC-32 before | PCLMULQDQ | VPCLMULQDQ 256 | VPCLMULQDQ 512 | Adler-32 before | AVX2 |
| --- | --- | --- | --- | --- | --- | --- |
| 64 B | 2.0 | 3.2 | | | 1.9 | 4.8 |
| 256 B | 2.0 | 7.2 | 9.6 | 9.2 | 4.9 | 15.5 |
| 1 KiB | 2.0 | 7.1 | 14.3 | 22.9 | 6.3 | 27.8 |
| 64 KiB | 2.0 | 7.3 | 18.4 | 37.8 | 7.2 | 39.2 |
| 8 MiB | 1.9 | 9.0 | 19.5 | 38.8 | 7.9 | 38.6 |

The target was 10 GB/s for CRC-32 and twice the speed for Adler-32. A CPU with
PCLMULQDQ but not VPCLMULQDQ was not measured; that version falls short of 10 GB/s
on this one.

Whole operations gain less, as the coding dominates. MB/s, before and after
alternating, the best of 80 runs:

| Data (gzip) | `RunLength` | `Fast` | Decompress | 16 KiB pushes |
| --- | --- | --- | --- | --- |
| Image-like rows, 8 MiB | 854 to 1394 | 582 to 744 | 800 to 1251 | 609 to 926 |
| Source text, 4 MiB | 302 to 358 | 331 to 367 | 310 to 402 | 339 to 465 |

With zlib framing (Adler-32) image rows decompress about 1.1x as fast, and
compression does not measurably change.

The aarch64 versions pass the same tests under QEMU's user-mode emulation. They
have not run on hardware, so their speed and thresholds are unmeasured.

### Checksums in simulations

`simulation/support` turns on the crate's `simulator` feature, which builds only
the portable versions. A simulation that links `switchy_deflate` without
`sim_support` must enable it itself (the consensus ones do not link it).

## HW11: web renderer run-merging

The Canvas backend (`packages/web-renderer/src/canvas/runs.rs`) paints a run of
one background as one rectangle, and one row's text of one style as one
`fillText` with spaces across the gaps. A glyph joins a run only when it is a
plain left-to-right character, measured in the current font to advance like the
others and to keep its ink inside its cell. Runs turn ligatures and kerning off
(`textRendering`) and are spaced to the cells (`letterSpacing`); a browser
without those two properties draws glyph by glyph as before. Wide, combining,
emoji and overhanging clusters are drawn alone under their own clip.

Calls from WASM into JavaScript per frame, 160x45, every import counted, 10x20
cells, headless Chromium 149:

| Frame                                  | Full repaint     | Scroll by a line |
| -------------------------------------- | ---------------- | ---------------- |
| Code, six colors, some bold            | 79,239 to 1,097  | 77,263 to 1,150  |
| Random ASCII, one style                | 79,239 to 409    | 79,286 to 450    |
| Boxes, blocks, emoji, italics, lines   | 78,519 to 12,395 | not measured     |
| Every cell its own two colors          | 79,239 to 27,516 | 79,286 to 27,583 |

The first frame in a font measures its glyphs once (300 to 500 more calls). The
last row stays under the 5x target: two colors per cell need two fills.

Pixels are identical at whole-pixel cell sizes. At fractional ones (a browser's
usual monospace advance) they differ where cells meet: painting cell by cell
left faint seams in backgrounds and lines, and merged runs have none. Check with
`packages/web-renderer/tests/canvas-runs-browser.test.mjs`.

## HW10: build and platform

### Launch hashing

A `bterm` launch used to read every bundle artifact three times, one after
another: when choosing the companion, before launch admission and before starting
it. `packages/bterm/src/compatibility/bundle.rs` now reads them once, up to four
files at a time, and keeps them open. Size and times are never evidence:

- On Linux a read lease (`F_SETLEASE`) taken before hashing tells whether anyone
  has opened a file for writing since. While it holds, later checks compare only
  the path's inode with the open file's, and the manifest's digest. A writer
  waits until the launch is over.
- Without a lease (a file of another user, such as a system-wide install, or a
  network or stacked file system; other platforms) the bytes are hashed again at
  each check, as before.
- On Linux the companion is executed through its verified open file, so
  replacing it, a parent directory or a link after the check changes nothing. A
  script companion still runs by path, right after the check: its interpreter
  must open it by name.

Cold launch to an attached, ready companion from an empty private root, page
cache warm, load average 18 to 27, old and new alternating; minimum and median:

| Bundle            | Before           | After          |
| ----------------- | ---------------- | -------------- |
| Release (0.8 GB)  | 9.4 s, 10.1 s    | 2.6 s, 2.8 s   |
| Debug (3.8 GB)    | 47.2 s, 57.9 s   | 9.1 s, 9.6 s   |

Attaching again to the running companion: release 8.5 s to 1.5 s, debug 49.7 s
to 7.8 s (minimums). Measured with a small frontend running the real launch path
(`managed-connect`'s code) against real `bmux` companions, with the real `bterm`
executable in the bundle as a payload; release is five runs, debug four.

### Android hot crates

The Android core is optimized for size (`[profile.mobile]`, `opt-level = "s"`).
Four crates are built at `opt-level = 3` instead: `bterm_native_renderer`,
`swash`, `bmux_terminal_grid` and `bmux_codec`. Each candidate was measured alone, on
x86-64 Linux with the same profile (fat LTO), changing only its level.

Frames of `headless_render_bench` on lavapipe, `full-repaint` and `scroll`, all
three sizes, 20 frames each. Exact user-mode instructions of the whole process,
lavapipe included, which repeat to 0.02%:

| At level 3                          | Repaint         | Scroll          |
| ----------------------------------- | --------------- | --------------- |
| None                                | 393.1 G         | 389.3 G         |
| `bterm_native_renderer`             | 315.7 G (-20%)  | 313.0 G (-20%)  |
| All six planned                     | 315.7 G (-20%)  | 313.0 G (-20%)  |
| `bterm_native_renderer` and `swash` | 299.7 G (-24%)  | 297.3 G (-24%)  |
| Everything                          | 298.8 G (-24%)  | 296.3 G (-24%)  |

Cycles were noisy on this loaded machine. With the renderer at level 3 they fell
by about 15% (smallest of two runs).

`swash` was not one of the planned candidates; the profile showed that it does
the text shaping. On top of the renderer it saves 5% of the instructions. Over six
alternating rounds, repaint took fewer cycles in every round (median 4.5% fewer);
for scroll the gain is unclear (median 2% fewer, no gain in two rounds). It adds
134 KB to the benchmark's binary.

The other crates kept: `bmux_terminal_grid` parses with 9% fewer instructions
and 10% to 17% fewer cycles (`bench_parser`), and `bmux_codec` decodes a
synthetic frame 6% to 14% faster (minimums, noisy).

Left at `"s"`:

- `bmux_fonts` and `bmux_raster`: no gain in frame time. The renderer shapes and
  rasterizes text with `swash`, not with them.
- `bmux_image`: 4% fewer instructions (`image_pipeline`), cycles within noise.
- `zeno` and `skrifa`: no gain on top of the renderer and `swash`.

The cost to the phone's arm64 build, from the Android workflow's signed build with
and without the four settings (one run each, same base commit):

| | All at `"s"` | Four crates at 3 |
| --- | --- | --- |
| Signed APK | 98.38 MB | 98.52 MB (+147 KB) |
| Peak RAM and swap in use on the runner | 16.0 GB | 15.6 GB |

The link nearly fills the runner (16 GB and 3 GB of swap) either way.

Thin LTO would need far less memory, but the library gets much larger. Both at commit
ebe7d249f, arm64, fat from the Android workflow and thin built locally:

| | Fat LTO | Thin LTO |
| --- | --- | --- |
| Library | 73.38 MB | 90.37 MB (+23.2%) |
| APK | 108.12 MB | 125.11 MB (+15.7%) |
| Peak memory | 18.8 GB (RAM and swap in use on the runner) | 4.7 GB (largest compiler process) |

The limit for a change was 3%, so `[profile.mobile]` stays at fat LTO, and frame times
with thin LTO were not measured.

Not measured: frame times in the app. The plan asked for them on an emulator, but
an emulator draws in software, so they would say little about a phone, and none was
run on a phone. The gains above are from x86-64 benchmarks; on arm64 only size and
build memory were measured.

## HW6: recording export

A GIF export draws and compresses frames on a pool of worker threads that lives
as long as the export, and can write a video through `ffmpeg` instead. Settings
are in [images.md](../images.md#optional-auto-export-for-user-initiated-recordings).

- **Pipelined GIF encoder.** `bmux_gif`'s workers compress frames while the
  export draws the next ones. At most two frames per thread (128 MiB of pixels)
  wait, and frames are written in order. Half the machine's cores work, unless
  `recording.export.threads` says otherwise.
- **Parallel rows.** The rows of a frame that are not cached are drawn on the
  same pool.
- **Video.** `ffmpeg` gets raw frames through a pipe. An encoder is used only
  after it has encoded a short trial of the export's size that decodes again.
  Automatic exports stay GIF until `recording.export.format` says otherwise.

### Export time and size

Ryzen 9 7945HX (16 cores, 32 threads), old and new builds alternating, while other
builds kept the load average between 12 and 37. "Old" is b0afd8e85.

The export benchmark (160x45 cells, 24 fps, 1440x765 pixels), release build,
median wall time and range:

| Recording | Runs each | Old | New | Speedup | Size |
| --- | --- | --- | --- | --- | --- |
| 15 s | 5 | 6.9 s (4.8 to 8.1) | 3.9 s (2.6 to 4.3) | 1.8x | 39.0 MB |
| 300 s | 3 | 138 s (123 to 144) | 77 s (74 to 77) | 1.8x | 841 MB |

The 300 s runs are from a build whose export threads still ran at the lowest
priority; the final one was not timed at that length. The new export spends about
10% more CPU time.

Old and new files are byte for byte the same (SHA-256), at both lengths, and for
1, 2, 7 and 16 workers.

### Why the export runs at normal priority

The lowest priority (`SCHED_IDLE`) and nice 19 were tried and taken out. Keystroke
echo in a pane of an isolated debug-build server that was exporting, with 32 busy
loops beside it, 8 windows each:

| Export threads | Echo p99 | Echoes over 60 ms | Windows with a pause over 200 ms |
| --- | --- | --- | --- |
| Normal | 30 ms | 7 | 0 of 8 |
| Nice 19 | 40 ms | 40 | 1 of 8 |
| `SCHED_IDLE` | 34 ms | 38 | 2 of 8 |

With only 4 threads for the server and no busy loops the p99 was 11.4 ms under
`SCHED_IDLE`, 15.3 ms at normal priority and 19.3 ms in the old build (3 runs
each). The pauses were nearly all waits for the disk, not for a core, and the old
build has them too: these servers had rolling recording on, see below.

### Video formats

Video of the 15 s recording, new build, median of 3 runs, trial included:

| Encoder | Time | Size |
| --- | --- | --- |
| GIF, for comparison | 2.7 s | 39.0 MB |
| `libx264`, lossless | 4.0 s | 34.0 MB |
| `libsvtav1` | 3.8 s | 10.9 MB |
| `libvpx-vp9` (WebM) | 4.7 s | 11.2 MB |
| `hevc_vaapi`, Radeon | 3.0 s | 21.9 MB |
| `h264_vaapi`, Radeon | 3.1 s | 35.9 MB |

The GPU encoders beat the CPU ones on time, not on size, and nothing beats GIF
on time here: drawing the frames takes most of it.

### Recording can pause the display while the disk is busy

This is on master, older than this work, and still open. With rolling recording
on, a pane's keystroke echo can stop for a second or more when another
program keeps the disk busy. Four isolated servers of the old build were typed into at
once for 40 s, beside a program that kept writing and syncing 1 MB blocks, in 6
rounds (about 1,700 keys per server and round):

| Rolling recording | Diagnostic events | Rounds with a pause over 200 ms | Longest echo |
| --- | --- | --- | --- |
| On | On | 3 of 6 | 1079 ms |
| On | Off | 2 of 6 | 1266 ms |
| Off | On | 0 of 6 | 135 ms |
| Off | Off | 0 of 6 | 58 ms |

The median and the p99 are alike in all four. From the code, the cause is the
recording queue: a pane's reader hands its output to the recording before it
shows it, and waits when 64 events are queued, while the recording's writer waits
for `fsync`.

It takes a recording: rolling recording is off by default
(`recording.rolling_window_secs = 0`). Manual recordings use the same queue.

A queue that never holds up the display, with one `fsync` per batch of events, was
written and measured on 2026-12-24, but did not land. In 14 rounds beside a
program that wrote and synced one 256 MiB file, with rolling and manual
recordings, 1 echo took over 200 ms without it (340 ms) and none with it, which
could be chance (p = 0.50). The median echo was 2.3 ms without it and 2.4 ms with
it. That load did not bring the pauses back, so it does not show whether the queue
cures them.

### GPUs that must stay closed

GPUs in `rendering.exclude_adapters` do not encode either. **A number there turns
every hardware encoder off**: it is an index, and learning which GPU has it would
mean opening them. Name the vendor (`"nvidia"`) to exclude one GPU only.

No cheap check tells that an NVIDIA GPU has failed: on a machine with a faulted
RTX 4070, sysfs describes it as healthy. So each trial is bounded: a child that
hangs, ignores `SIGTERM` or survives even a kill is passed over for the next
encoder, and its GPU is left alone for an hour or until the server restarts.
Tests stage each case with a stand-in for `ffmpeg`.

Tests and the export benchmark use CPU encoders only.
`BMUX_TEST_HARDWARE_ENCODERS` (such as `vaapi`) adds others to the test, and
`BMUX_EXPORT_BENCH_ENCODERS` picks the benchmark's.

### Not tested

- NVENC and VideoToolbox: written, never run.
- The Windows part (no console window for `ffmpeg`): never compiled, as the
  toolchain has no such target.
- AV1 and VP9 over VAAPI: this Radeon has neither encoder, and the trial refuses
  them.

Still open: whether the new recording queue ends the pauses above, under a load
that causes them.

## HW1: the raster3d CPU path

`bmux_tui_components::raster3d` draws 3D scenes. `Rasterizer` draws at once into a
`FrameBuffer`; everything that may be drawn by something else goes through a recorded scene.

### Recorded scenes and backends

| Type | What it is |
| --- | --- |
| `Recorder` | Records a frame with `Rasterizer`'s methods, and what happens on the way out: `background`, `speed_lines`, `grade` |
| `MeshRef`, `TextureRef` | A shared mesh or texture with an `AssetKey { id, version }`; `update` changes it and its version |
| `SceneList` | A recorded frame: view, environment, ordered `Draw`s, lights, `Finish`. Plain data in an `Arc` |
| `RenderSpec` | What to make of it: `frame()`, `cells(CellOptions)`, `image(format)`, in a `stream` |
| `RenderBackend` | `info`, `supports`, `submit` (gives a `Ticket`), `collect` (`Wait::Block` or `Wait::Poll`), `render` (both) |
| `Rendered` | The outputs asked for and the statistics |
| `CpuBackend` | The reference |

The contract is in the module's documentation (Backends). Why it is shaped this way:

- **A scene is data, not calls.** A backend can sort it into tiles, upload it, draw it on
  another thread, or draw it a second time: a frame whose device was lost is drawn again on the
  CPU from the same `Arc`.
- **Assets have a version, not a dirty flag.** Any number of backends can cache an asset without
  telling each other when they have seen a change. Two clones that change separately never
  share a version.
- **The finish is parameters, not a closure.** The racer's sky, speed lines and high-contrast
  palette were a closure per pixel, which no GPU can run and no kernel can vectorize.
- **Cells carry tags.** Routing a pointer needs the tag under a cell and nothing else, so a GPU
  reads back cells and no pixels.
- **`stream`.** Holding colours and sending only what changed depend on the frame before. With
  two views a frame, each has its own history.
- **Buffers come back by themselves.** Outputs are `Arc`s the backend keeps a clone of; once the
  caller's are gone it draws into them again.

What the GPU backend and the builder add, and where each goes without changing a caller:

| Addition | Where |
| --- | --- |
| Quadrants, sextants, octants, braille | `CellEncoding` variants with their `density` and `symbol`; a `RasterCell`'s `pattern` has 8 bits, enough for 2 x 4. The scene's view has the encoding's density |
| Kitty, sixel and layers shared with a native presenter | a `RenderSpec` field and a `Rendered` method each |
| Supersampling | a `RenderSpec` field: samples per view pixel. The view, and all sizes in pixels, keep the output's density, so the same scene is drawn with or without |
| Palettes and dithering | `Palette` variants and `CellOptions` fields, `ColorGrade` for tables |
| Reading back only changed cells | inside the backend, per `stream`; `Rendered::cells` stays the whole frame |
| Frames in flight | `submit` now and `collect(.., Wait::Poll)` in a later frame; at least 8 may wait |
| Choosing a backend, falling back | above the trait (`supports`, `RenderError::DeviceLost`), with the scene still at hand. The names `Raster3d`, `Backend` and `Output` are free for it |

### How the CPU draws

`CpuBackend` prepares every triangle, sprite and streak of a scene once (cull, light, clip,
project, snap), sorts them into tiles of 64 x 32 pixels, and draws a tile at a time: its prims in
the scene's order, its lights, its fog, its finish, then its share of the outputs, while its
pixels are in the first cache. `Rasterizer` uses the same kernels over the whole frame.

- **Blocks of eight pixels.** A row is filled in blocks whose pixels are all worked out the same
  way and masked at the end, in `f64` as before, so the compiler makes vector instructions of it.
  Coverage is exact in whole numbers, and a triangle's constants are worked out once.
- **Tiers.** The kernels are dispatched to AVX2 with FMA. The portable version is no slower than
  the code it replaced. There is no SSE4.1 version, and none was measured.
- **Threads.** Each prepares runs of draws until none are left, waits for the others', and draws
  rows of tiles until none are left. All frames submitted before the first is collected are drawn
  together, so the racer's cells and its dense view share the threads. One thread per 50,000
  pixels' worth of work, up to 8 (`CpuBackend::threads`); one on wasm32. The threads are
  scoped, not kept: starting one costs 0.1 to 0.2 ms, which a kept set would need `unsafe` to
  save.

The bits never change: the seeded scenes and the racer's frames have the digests recorded before
any of this on each tier, and on 1, 2, 7 and all of the machine's threads.

`racer_times`, before and after one after the other on a Ryzen 9 7945HX at a load of 19 to 28,
one thread, minimum / median ms per frame of the whole draw:

| Scenario | Before | One thread | Speedup |
| --- | ---: | ---: | ---: |
| `drive` | 4.66 / 5.23 | 3.81 / 4.18 | 1.2x / 1.3x |
| `drive-dithered` | 5.43 / 6.50 | 4.21 / 4.78 | 1.3x / 1.4x |
| `drive-pixels` (1.5 million pixels) | 45.25 / 53.72 | 19.73 / 21.48 | 2.3x / 2.5x |
| `night-pixels` (1.5 million pixels) | 73.37 / 104.23 | 26.42 / 32.66 | 2.8x / 3.2x |

The plan asked for 3x at this size; only the night's median reaches it.

`racer_threads`, the same machine at a load of 23, minimum / median ms per frame:

| Threads | `drive-pixels` | `night-pixels` |
| ---: | ---: | ---: |
| 1 | 19.29 / 21.01 | 27.60 / 33.97 |
| 2 | 11.00 / 12.97 | 14.84 / 16.78 |
| 4 | 6.41 / 7.55 | 8.48 / 11.17 |
| 8 | 4.00 / 4.97 | 7.44 / 9.04 |
| 16 | 3.65 / 4.43 | 5.28 / 6.80 |

A dense frame allocated 9.47 MB before and allocates 0.25 MB now. Nearly all of that is not the
pixels': with 1/64 of them it was only 12 KB less. Instructions per frame
(`racer_metrics`, one thread) went from 483 to 188 million (`drive-pixels`) and from 964 to 283
million (`night-pixels`).

## HW2: 2D raster, codecs and terminal float kernels

Every kernel gives the same bits on every tier, and the same as before it was
changed. Besides the tests that compare tiers, 1,524 pictures of the resvg suite
and 105 canvas drawings were rendered by both builds, on each tier: not one byte
differs.

Measured on the machine of HW0's baselines, shared as it was then (load average 35
to 60), the build of `ae513c79c` and the new one in turn, single-threaded unless it
says otherwise. "Before" is baseline x86-64. Cycles are user cycles per run
(`perf stat -e cycles:u`), the fewest of three rounds; times are the fastest run of
three rounds. Differences under 10% mean nothing.

### PNG encoding

A fast encode spent 28 to 55% of its time choosing each row's filter. The filters
and their costs have AVX2 and SSE4.1 versions; the PNG is the same bytes on every
tier.

| Fast encode | Portable ms | SSE4.1 ms | AVX2 ms |
| --- | ---: | ---: | ---: |
| photo 1024x768 | 11.25 | 10.32 | 9.55 |
| ui 1024x768 | 1.07 | 1.04 | 0.98 |
| chart 800x400 | 0.83 | 0.66 | 0.59 |
| resvg 300x300 | 0.61 | 0.46 | 0.41 |

That made the encoder match the `png` crate, so `bmux_image` uses `RowEncoder` for
everything it encodes and `png` is no longer a dependency. Both encoders were
called as `bmux_image` calls them (a row at a time, 16 KiB chunks, fast setting,
adaptive filter), 200 encodes per image, the fewest user cycles of three runs on
AVX2 (`perf stat -e cycles:u`):

| Image | `png` cycles | bmux cycles | `png` bytes | bmux bytes |
| --- | ---: | ---: | ---: | ---: |
| landscape 1280x960 | 10.9 G | 10.3 G | 2,047,009 | 2,011,584 |
| landscape 320x240 | 0.77 G | 0.81 G | 110,384 | 131,916 |
| gradient 1280x960 | 2.92 G | 2.75 G | 344,012 | 168,070 |
| text-like 1280x960 | 4.82 G | 5.22 G | 1,766,357 | 601,760 |
| chart 800x400 | 0.54 G | 0.52 G | 28,240 | 25,032 |
| resvg 300x300 | 0.42 G | 0.42 G | 52,702 | 54,446 |

What to know about it:

- On the portable tier the encoder takes 28% (landscape) to 49% (gradient) more
  cycles than the `png` crate. That is every x86-64 CPU without SSE4.1.
- Its speed on aarch64 is not measured. It runs the portable loops there.
- The small photo's PNG is 20% larger; text and flat images are much smaller.
- The balanced setting, for fitted images made without a cancellation token, takes
  up to 27% longer than the crate's (613 against 485 ms for the landscape) for the
  same size or less, but for 0.7% more on the chart.

`tools/codec-reference` keeps the crate, outside this workspace, to repeat the
comparison: `cargo run --release --bin png -- bench FILE...`.

### Small PNGs

The fast setting (`switchy_deflate`'s run-length level) fits its Huffman code to the
picture. It used to do so only past 256 KiB of filtered rows; smaller pictures got a
built-in code made for photographs. Now a smaller picture is held, its symbols are
counted, and it is written with whichever of its own, the built-in and the format's
fixed code is smallest, headers included. Larger pictures encode to the same bytes as
before.

| Fast encode, 64x64 RGBA | before | now | `png` crate, fast |
| --- | ---: | ---: | ---: |
| kitty-images benchmark | 6,875 B | 2,682 B | 4,838 B |
| photo | 7,873 B | 6,484 B | 6,967 B |
| icon | 7,167 B | 6,806 B | 7,428 B |
| screenshot crop | 2,523 B | 2,357 B | 2,624 B |
| chart crop | 342 B | 180 B | 329 B |
| gradient | 6,849 B | 2,696 B | 5,324 B |

The same pictures at 16x16 to 128x128 came out 5 to 62% smaller than before. An encode
allocates 7 to 10 times, from 21 to 129, but more bytes for a small picture (44 KB,
from 30 KB, for the benchmark's), as its rows are held.

Looking at the picture twice costs time. User cycles per encode, portable filters:

| Picture | before | now |
| --- | ---: | ---: |
| kitty-images benchmark, 64x64 | 162 K | 169 K |
| gradient, 64x64 | 161 K | 167 K |
| photo, 64x64 | 164 K | 173 K |
| screenshot crop, 64x64 (mostly flat) | 74 K | 113 K |
| photo, 16x16 | 21 K | 28 K |
| gradient, 512x512 | 3.39 M | 3.85 M |
| screenshot, 512x512 | 2.80 M | 2.44 M |
| photo, 512x512 | 11.9 M | 9.1 M |

So a small, mostly flat picture takes up to half more cycles, a 16x16 photo about a
third more and a 512x512 gradient 10 to 14% more. Large photos and screenshots take
fewer, as both passes handle eight bytes at a time. The `png` crate's fast mode was
quicker than either on every picture here.

### Images in a scrolling pane

A scroll used to copy every visible image twice, encoded and decoded: once for the
new projection and once into the registry's change log. The log kept up to 1,000 such
copies outside the pane's byte limit. It now holds only image ids.

What remains is the projection's copy: `project_viewport` clones the payload of every
image wholly in view on every scroll. That costs the image's encoded bytes plus, for
Kitty images, its decoded pixels: about 19 KB a scroll for a 64x64 RGBA picture, and
1.9 MB plus the PNG for an 800x600 one. Sharing the payload (an `Arc` in
`ImagePayload`) would remove it, but that type is serialized and used by several
crates. An image partly in view is also cropped and encoded again on every scroll.

### Decoding

| Million cycles | Before | Portable | SSE4.1 | AVX2 |
| --- | ---: | ---: | ---: | ---: |
| JPEG 4:2:0, landscape 1280x960 | 35.8 | 30.5 | 27.0 | 26.4 |
| WebP lossy, landscape 1280x960 | 94.2 | 86.3 | 77.8 | 80.2 |
| PNG unfilter Paeth, RGB and RGBA, 24 MiB | 134.4 | 135.7 | 84.6 | 85.9 |

By profile, JPEG's upsampling and colour conversion take half the cycles they did
and WebP's colour conversion a fifth. JPEG's 8x8 inverse transform gained only 1.3
times: its 32-bit arithmetic, which the reference decoder's exact output needs, was
vector code before. What remains is mostly entropy decoding (28% of a JPEG, over
half of a WebP), one symbol after another.

Dropped: hand-written Sub and Average unfilters, which were slower than the
portable loops, and AVX2 for Paeth, which has no more pixels side by side to use it
on.

### Resampling

| Lanczos3 3840x2160 to 960x540 | Before | Portable | SSE4.1 | AVX2 |
| --- | ---: | ---: | ---: | ---: |
| Million cycles, one thread | 280.2 | 147.1 | 102.9 | 66.3 |
| ms, one thread | 68.7 | 42.8 | 33.3 | 19.5 |
| ms, up to 8 threads | | 8.8 | 7.2 | 5.1 |

The vertical pass goes down the picture a cache line of each row at a time. The
feature `threads` (which `bmux_image` enables) splits it into bands of rows on
`switchy_thread`, for work worth it; a cancelled resize still stops between bands. Eight
threads made it 3.8 times faster with AVX2, on a machine whose cores were all busy;
how it scales on an idle one is not measured.

### Filling, compositing and blurring

| Million cycles, 1000x1000 circle | Before | Portable | SSE4.1 | AVX2 |
| --- | ---: | ---: | ---: | ---: |
| coverage of the path | 20.2 | 5.1 | 4.2 | 2.9 |
| fill, solid | 54.0 | 8.1 | 6.2 | 3.9 |
| fill, linear gradient | 116.6 | 45.9 | 48.2 | 22.8 |
| fill, radial gradient | 180.2 | 87.1 | 92.2 | 46.0 |
| fill, solid, multiply | 161.8 | 127.3 | 132.1 | 88.5 |
| fill, solid, luminosity | 224.0 | 151.4 | 141.6 | 78.9 |
| 2,000 circles of 10x10, path to pixels | 81.7 | 70.4 | 63.5 | 54.9 |

Small shapes gain least: their edges are most of them, and are walked one crossing
at a time.

| ms, 1000x600 | Before | Portable | SSE4.1 | AVX2 |
| --- | ---: | ---: | ---: | ---: |
| canvas fill solid | 18.0 | 4.8 | 5.1 | 3.3 |
| canvas fill solid, multiply | 38.9 | 25.3 | 24.4 | 16.6 |
| canvas fill linear gradient | 32.9 | 18.6 | 18.0 | 9.2 |
| canvas fill radial gradient | 36.5 | 34.9 | 26.1 | 12.1 |
| canvas scaled image from 256x256 | 57.3 | 46.8 | 35.3 | 14.8 |
| canvas blur 1.5 px | 162.3 | 135.8 | 126.3 | 7.7 |
| canvas blur 8 px | 28.6 | 9.6 | 9.4 | 7.6 |
| SVG linear gradient | 25.6 | 7.9 | 8.4 | 3.6 |
| SVG pattern | 53.6 | 14.6 | 10.8 | 11.2 |
| SVG group opacity | 22.4 | 4.6 | 3.8 | 2.6 |
| SVG blend multiply | 42.1 | 23.5 | 22.5 | 10.3 |
| SVG blur 6 | 70.5 | 25.0 | 18.9 | 18.6 |
| SVG blur 1.4 | 248.3 | 187.4 | 183.4 | 33.1 |
| SVG color matrix | 61.5 | 39.6 | 39.2 | 20.9 |

What to know to write another:

- `path::composite::fill_mask_with` takes a `Shader`. Implement it for a struct with
  `#[inline(always)]` on `color`: a closure is a shader too, but the compiler may
  leave its body outside the kernel, where `mul_add` stays a call.
- `std::array::from_fn` and `Option::map_or` with a large closure stay outside the
  same way. Look at the profile for functions that should not be there.
- `as` casts from floats to integers check for overflow and NaN, which keeps many
  loops from vectorizing. `path::round_positive` rounds without them.
- `path::blur` blurs floats and bytes, rows and columns, four lines side by side.

### Terminal float kernels

| ms | Before | Portable | AVX2 |
| --- | ---: | ---: | ---: |
| 60,000 subcell strokes | 12.1 | 12.1 | 7.7 |
| 6,000 subcell curves | 4.5 | 4.4 | 3.8 |
| unproject 200x60 cells, affine | 0.087 | 0.085 | 0.032 |
| unproject 200x60 cells, projective | 0.127 | 0.122 | 0.032 |

Translated and scaled projections take the same time as before.

Path stroking was left alone: it computes points segment by segment, not in rows.

## HW3: base64 and fingerprints

Rates count decoded or hashed bytes, one thread, fastest run. Old and new code ran
in one binary on a loaded machine (load average 24 to 28). Reproduce with
`scripts/bench-kernels.sh image fingerprint`.

### Base64

`bmux_image::codec::base64` works on whole groups: tables in the portable version,
byte shuffles on SSSE3 and AVX2, NEON's interleaved loads and 64-byte lookups on
aarch64. A group with a byte outside the alphabet goes through the old
byte-at-a-time loop, which skips the byte. The loop hands back after a group
without one, so input with a byte to skip in every group never leaves it.

| 8 MiB, MB/s | before | portable | SSSE3 | AVX2 |
| --- | ---: | ---: | ---: | ---: |
| encode | 745 | 1508 | 4866 | 8722 |
| decode | 457 | 2301 | 6961 | 13132 |
| decode, 76-character lines | 449 | 1636 | 2254 | 2437 |
| decode, a byte to skip in each group | 452 | 536 | 538 | 534 |

The old code is kept in the tests. Every version is compared with it on every byte
value at every place of a block, every length up to 300, and random input with
bytes to skip. NEON passes them under QEMU; its speed is not measured.

### Fingerprints

`bmux_fingerprint::Fingerprint` (`packages/fingerprint`, moved out of `bmux_tui`)
hashes long input 64 bytes at a time in four independent lanes. It is plain 64-bit
arithmetic, so there are no tiers.

| MB/s | SipHash-1-3 | before | now |
| --- | ---: | ---: | ---: |
| 16 B keys | 1728 | 3619 | 3774 |
| 64 B keys | 3576 | 10151 | 8254 |
| 1 KiB | 4906 | 5810 | 25233 |
| 64 KiB | 5047 | 5135 | 26762 |
| 8 MiB | 4976 | 5105 | 24113 |

- It kept only the low half of each product, so high bits hardly spread: 63 zero
  bytes gave the same fingerprint with bit 63 flipped as with bit 67. It now folds
  both halves together. The tests flip every bit of keys of eight lengths.
- The image residency uses it in place of SipHash. A pane chooses those bytes and
  could make two images collide, so `Residency::find` compares the bytes on every
  hit, as it did before.

## HW9: raster3d on the GPU

`packages/raster3d-gpu` (`bmux_raster3d_gpu`) draws everything `CpuBackend` draws, and
makes its cells, but those whose errors are diffused.
Its README describes the API, the textures it leaves for later passes, and the tolerances.
`bmux_tui` and `bmux_tui_components` do not depend on it or on wgpu: a program links it and
hands its backend over.

```rust
let settings = config.rendering.settings(Consumer::Raster3d);
let raster = Raster3d::builder()
    .settings(settings)
    .provider(GpuProvider::default())
    .build(&target)?;
```

### How the GPU draws

- **What needs `f64` stays on the CPU.** Each instance's matrix is taken to camera space, and its
  mesh's origin to the middle of its bounds, before rounding to `f32`. Quads, sprites and streaks
  are few, and are cut and projected on the CPU.
- **Meshes are sent once**, with each face's normal and colour in its vertices, and kept up to a
  budget. A frame sends one buffer: instances, quads, shapes, lights, settings.
- **The recorded order is kept.** Only neighbouring draws of one mesh are joined, so the first of
  two draws at one depth stays, as on the CPU.
- **Depth falls with `1 / z`** from the near plane to 0 at the far one. Biased quads may come
  nearer than the near plane; the frame's depths are then scaled to leave room for them.
- **One compute pass** does lights, fog and finish, in tiles of 16 x 16 that try only the lights
  that reach them. Colours are whole numbers of 255 between steps, as on the CPU, so that light
  does not multiply a different rounding. A scene that needs none of it has no pass.

### Which draws

With `backend = "auto"`, `AutoBackend` times five frames of each kind of view (stream, size,
samples, lit or not, encoding, palette) on both, readback included, and takes the GPU if it needs
less than 90% of the CPU's time. It does this once per kind. Both rest between the frames, as they
do in a view drawn 30 times a second: an idle GPU slows its clock, and one kept busy looked faster
than it was in use. `"gpu"` takes the GPU for all it can
draw, and `"cpu"` never looks for one.

### How fast the GPU draws

`tests/racer.rs` (`bench`), 12 views of the racer on a Ryzen 9 7945HX, at a load of 14 (RADV) and 20
(lavapipe), min / median ms that the caller waits for a frame: frame after frame, and where it
says so at 30 a second, resting between them. The Radeon 610M is the CPU's own graphics, with 2
compute units.

| Radeon 610M (RADV) | 1600 x 960, day | night | 3840 x 2160, day | night |
| --- | ---: | ---: | ---: | ---: |
| CPU, 8 threads | 3.22 / 3.65 | 5.23 / 6.10 | 9.39 / 11.13 | 14.18 / 16.70 |
| 30 a second | 2.79 / 3.26 | 4.66 / 5.23 | 8.97 / 10.26 | 13.35 / 17.61 |
| CPU, 16 threads | 2.22 / 2.62 | 3.52 / 4.20 | 7.32 / 8.04 | 11.10 / 12.95 |
| 30 a second | 2.00 / 2.21 | 3.11 / 3.38 | 6.14 / 6.44 | 9.91 / 11.19 |
| GPU, read back | 2.28 / 2.58 | 3.75 / 4.56 | 13.84 / 14.45 | 16.31 / 17.87 |
| 30 a second | 3.57 / 4.45 | 5.10 / 5.43 | 13.49 / 14.29 | 17.23 / 17.76 |
| GPU, left there | 1.57 / 1.79 | 2.51 / 2.80 | 8.39 / 8.75 | 11.42 / 12.04 |
| of that, the caller's work | 0.37 / 0.60 | 0.64 / 0.94 | 0.67 / 1.01 | 0.74 / 1.06 |
| GPU timestamps | 1.01 / 1.10 | 1.65 / 1.77 | 7.34 / 7.60 | 10.11 / 10.76 |

| lavapipe | 1600 x 960, day | night | 3840 x 2160, day | night |
| --- | ---: | ---: | ---: | ---: |
| CPU, 8 threads | 3.70 / 4.24 | 5.63 / 6.32 | 13.84 / 14.91 | 19.56 / 22.26 |
| GPU, read back | 18.59 / 24.59 | 20.80 / 24.77 | 49.08 / 55.49 | 86.93 / 103.88 |
| GPU, left there | 12.16 / 14.14 | 18.40 / 22.30 | 39.04 / 43.93 | 76.87 / 88.84 |

- **Read back, the GPU does not win at 30 frames a second**: it loses both days by about 40% and is
  within 4% of 8 threads by night. Frame after frame it wins the two smaller views. 16 threads beat
  it at 30 a second in every view.
- **Left on the GPU**, frames beat 8 CPU threads in every view, frame after frame.
- lavapipe loses everywhere, by 4 to 6 times, which is why it has to be asked for.
- Left alone, `AutoBackend` took the CPU for three of the four, and the GPU for the smaller night.
- With more load the GPU gains, as the CPU's threads wait for others.
- Measured again at a load of 19 to 36, runs differed by up to 1.9 times on the Radeon and more on
  lavapipe, so the tables keep the numbers from the quieter machine. The outcome was the same: read
  back at 30 a second the GPU lost both days, by 20% to 50%, and was from 5% faster to 16% slower
  than 8 threads by night; 16 threads beat it in every view, and lavapipe lost everywhere.
- No discrete GPU was measured: this machine's was faulted.

### Cells, images and the builder

`Raster3d::builder()` (`packages/tui-components/src/raster3d/builder.rs`) has every choice:
backend, outputs in order of preference, samples per pixel, an image's density, palette,
dithering, GPU latency and readback, and what to do when the backend fails. `build` settles them
for a `TargetCapabilities`, and `report()` says what was chosen, what was not, and why.

- **Outputs.** `Output::Auto` takes pixels where the presenter draws them itself, else the finest
  blocks the terminal is known to draw. It leaves out kitty, sixel and iTerm2 images, which send
  the whole view every frame, and the report says so where there is one. To use the best of them,
  ask first: `.output(Output::Pixels).or_output(Output::Auto)`.
- **Glyphs.** `TerminalGlyphs` (`bmux_tui`) tells what a terminal draws from what it may draw and
  from what is not known. Only the first is chosen unasked, so an unknown terminal keeps half
  blocks. `BMUX_TERMINAL_GLYPHS` overrides it.
- **Encoding.** A cell gets the glyph and the two colours of the least squared error over its
  pixels. Everything is whole numbers with one answer, so a GPU can match it bit for bit;
  `CellEncoder` documents each step. Half blocks have the same bits as before.
- **Samples** are averaged into a pixel before that. What has a size in pixels keeps it, so more
  samples only make edges smoother.
- **An image is a second drawing**, over cells that stay for viewers without pixels.
- **GPUs** come in through `BackendProvider`, from a crate that links one.

The `city_racer` example has a flag for each of these, and `--report`. `city_racer_gpu` in
`packages/raster3d-gpu` is the same with the GPU. How sixel images get their colours is in
[image performance](../image-performance.md#sixel-colours).

`encode_tests::encoding_times`, one scene, on the same machine at a load of 14 to 32, five runs: the
least of all and the middle run's median, in ms. The runs' medians differ by up to 1.8 times, and
once by 2.3. A frame is drawn, shaded and encoded with AVX2, at the encoding's own density; the
encoder runs on one thread in the first two columns.

| 200 x 60 | Encode, portable | Encode, AVX2 | Frame, 1 thread | Frame, 8 threads | Frame, 8 threads, 4 samples |
| --- | ---: | ---: | ---: | ---: | ---: |
| half-blocks | 0.15 / 0.21 | 0.15 / 0.19 | 0.90 / 1.05 | 0.90 / 1.02 | 1.75 / 2.25 |
| quadrants | 0.37 / 0.43 | 0.35 / 0.42 | 1.97 / 2.34 | 1.95 / 2.34 | 2.92 / 3.50 |
| sextants | 0.93 / 1.14 | 0.75 / 0.97 | 3.15 / 3.92 | 3.19 / 3.87 | 3.08 / 3.97 |
| octants | 3.24 / 3.49 | 1.65 / 1.89 | 5.14 / 6.17 | 2.87 / 3.67 | 2.99 / 3.63 |
| braille | 2.90 / 3.48 | 1.45 / 1.73 | 4.65 / 5.58 | 2.84 / 3.43 | 3.11 / 3.78 |

| 400 x 120 | Encode, portable | Encode, AVX2 | Frame, 1 thread | Frame, 8 threads | Frame, 8 threads, 4 samples |
| --- | ---: | ---: | ---: | ---: | ---: |
| half-blocks | 0.63 / 0.73 | 0.67 / 0.75 | 3.38 / 3.79 | 1.98 / 2.18 | 2.98 / 3.44 |
| quadrants | 1.47 / 1.77 | 1.42 / 1.61 | 7.65 / 8.68 | 3.17 / 3.81 | 4.64 / 6.30 |
| sextants | 3.81 / 4.35 | 3.35 / 3.86 | 13.17 / 14.03 | 3.78 / 4.22 | 7.54 / 9.22 |
| octants | 10.78 / 12.04 | 5.58 / 6.28 | 17.56 / 19.26 | 3.96 / 4.52 | 8.87 / 10.93 |
| braille | 10.77 / 12.08 | 5.57 / 6.29 | 17.60 / 19.41 | 3.69 / 4.48 | 7.89 / 11.55 |

- Octants and braille have four times the pixels of half blocks. A frame of them takes about
  5 to 6 times as long on one thread, and 2 to 3 times on eight.
- AVX2 halves the time to encode octants and braille. Sextants gain
  10% to 20% from it, the others little or nothing.
- Small views stay on one thread, so half blocks and quadrants at 200 x 60 gain nothing from
  eight.

### Cells on the GPU

One compute pass makes the cells of all five encodings and all palettes, without a dither or with
the ordered one, as `CellEncoder` does, bit for bit. Error diffusion stays on the CPU: each pixel
waits for the one before it. `AutoBackend::report` says so for such a view.

`tests/racer.rs` (`bench_cells`), 12 frames in a row of the racer at 30 a second, median ms the caller
waits for a frame of cells, **CPU on 8 threads / Radeon 610M / Radeon 610M a frame late** (which
reads only the changes), at a load of 9 to 15:

| 200 x 60 | day, 1 sample | 4 | 8 | night, 1 sample | 4 | 8 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| half-blocks | 1.0 / 2.0 / 1.1 | 1.5 / 2.1 / 0.9 | 1.1 / 2.4 / 0.8 | 1.1 / 2.0 / 0.8 | 1.2 / 2.5 / 0.9 | 1.4 / 2.7 / 0.8 |
| quadrants | 1.3 / 2.3 / 0.8 | 1.3 / 2.4 / 0.8 | 1.5 / 3.1 / 1.0 | 1.4 / 2.1 / 0.8 | 1.4 / 2.5 / 0.6 | 2.1 / 3.1 / 0.7 |
| sextants | 1.4 / 2.3 / 0.9 | 1.7 / 2.9 / 1.2 | 2.5 / 3.2 / 1.2 | 1.6 / 2.6 / 0.7 | 1.8 / 2.9 / 0.9 | 2.5 / 3.0 / 0.7 |
| octants | 1.6 / 3.1 / 1.2 | 2.8 / 3.6 / 1.2 | 4.2 / 4.0 / 1.3 | 1.4 / 2.8 / 0.7 | 2.1 / 3.0 / 0.7 | 2.6 / 3.7 / 0.8 |
| braille | 2.1 / 3.0 / 1.1 | 2.1 / 3.3 / 1.2 | 2.9 / 3.5 / 0.6 | 1.5 / 3.0 / 0.8 | 2.1 / 3.0 / 0.9 | 3.1 / 3.6 / 0.9 |

| 400 x 120 | day, 1 sample | 4 | 8 | night, 1 sample | 4 | 8 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| half-blocks | 1.1 / 2.3 / 1.0 | 1.6 / 2.6 / 1.0 | 2.1 / 3.3 / 0.8 | 1.5 / 2.9 / 1.2 | 2.6 / 3.6 / 1.2 | 3.6 / 3.5 / 0.9 |
| quadrants | 1.3 / 2.8 / 1.1 | 2.1 / 3.1 / 0.8 | 15.2 / 5.5 / 1.2 | 1.8 / 2.9 / 1.0 | 3.6 / 3.9 / 0.9 | 5.2 / 5.0 / 1.0 |
| sextants | 2.2 / 3.2 / 1.0 | 3.0 / 4.3 / 1.1 | 4.8 / 5.2 / 1.0 | 2.2 / 3.4 / 1.2 | 4.7 / 4.1 / 0.8 | 8.3 / 5.9 / 1.2 |
| octants | 1.7 / 3.6 / 1.0 | 3.2 / 4.4 / 0.8 | 4.7 / 6.3 / 1.0 | 3.1 / 4.4 / 1.3 | 6.6 / 5.9 / 1.3 | 11.0 / 7.8 / 1.0 |
| braille | 1.9 / 3.9 / 0.9 | 4.3 / 5.0 / 1.0 | 6.0 / 6.5 / 1.1 | 2.8 / 4.3 / 1.0 | 6.4 / 5.7 / 1.3 | 11.0 / 8.0 / 0.8 |

- **The crossover** is at 400 x 120 by night with 4 samples or more. Two runs of 120 kinds of view
  agree that the GPU is faster by a tenth for sextants with 4 and 8 samples, and octants and braille
  with 8. Quadrants, octants and braille with 4 and quadrants with 8 are about even.
- **The GPU never won at 40 x 12, 80 x 24 or 200 x 60**, whatever the encoding, the time of day and
  the samples: it typically takes 1.6 to 1.9 times as long as the CPU. Nor with one sample at any
  size.
- **`AutoBackend` keeps the CPU there** because it measures. It picked what the benchmark then found
  faster in 237 of the 240 cases. There is no rule by size, which another GPU would make wrong.
- **Frame after frame the GPU looks better than it is.** Without rests it won all 90 kinds up to
  200 x 60. `AutoBackend`'s trial did the same until this was measured, and chose the GPU where it
  was slower in use.
- **lavapipe never won** one of 120 kinds.
- **Reading only the changes does not pay here**, so `diff_readback` stays off unless asked for. The
  racer's changes are 29% to 99% of the bytes of whole frames, and on this GPU, which shares the
  CPU's memory, a frame takes 2% to 4% longer. Whether it pays across a bus was not measured.
- **A frame late** (`frame_latency(1)`) the caller waits less than for the CPU: 0.7 of it for small
  views, 0.3 at 400 x 120. `AutoBackend` compares frames wanted at once and does not know that a
  view is drawn late, so ask for the GPU to have this.
- Measured again, four runs at a load of 14 to 36 (two on lavapipe): too uneven to replace the
  tables, but the crossover was in the same place. By the runs' medians the GPU took about 1.5 times
  as long as the CPU up to 200 x 60, and at best 0.7 of its time at 400 x 120. In one run the GPU
  won at 80 x 24 too, probably because other work held up the CPU. `AutoBackend` picked what that
  run found faster in 452 of 480 cases.

## HW8: bterm's renderer

`packages/bterm-native-renderer`. How it paces and when it draws nothing is in
[bterm performance](../bterm-performance.md#presentation-path).

- **Adapter.** `[rendering]`, `[rendering.bterm]` and the environment choose it, through
  `bmux_gpu`'s shared context. bterm prints what it draws with. A lost GPU is asked for again
  after the wait `bmux_gpu` names, and after three losses in a row a software adapter takes over.
- **GPU times.** With `BTERM_RENDER_TELEMETRY=1` the GPU times each pass (`gpu_timing.rs`). A
  frame's times arrive with the frame two after it, so nothing waits for them.
- **Images.** Each has a texture of its own, up to 256 textures and 256 MB of texels; the rest go
  through the glyph atlas, unfiltered. One on screen keeps its texture. One replaced by another of
  its size is overwritten in place. One shown smaller than it is gets mip levels.
- **Translucent images** are premultiplied in linear light on the CPU, because the sampler decodes
  sRGB before it filters. Opaque pixels are uploaded from where they are, RGB is widened straight
  into upload memory.
- **Scrolling.** When more than half of the window moves, it is copied once into a second
  texture, which takes over; smaller moves pass through that texture and back.
- **Pipelines** are kept compiled in `pipelines` under bterm's cache folder. Those that only
  pictures and images need are compiled on another thread after the first frame.
- **GPU layers** show another renderer's texture without a copy: next section.

Nothing here has been measured on a quiet machine yet, nor tried on NVIDIA, Intel, macOS or
Android.

## GPU layers: pictures without a copy

`bmux_tui::gpu_layer`, `bmux_raster3d_gpu::SceneTargets::share`,
`packages/bterm-native-renderer/src/layers.rs`.

A producer on the window's own GPU context pushes a texture as an opaque `Arc<dyn Any>` with a
key, a place, a generation and a fallback. `bmux_tui` knows no GPU: it stages the layer only for a
presenter that declared the same `GpuContextToken`.

- **Everyone else gets the fallback.** If it is an image, it is always contributed as one, so whatever
  copies a frame (recordings, attach, embedded surfaces, browsers) has it. If there is none, the
  cells painted below are the fallback. Layers and tokens have no serialized form.
- **The pointer never leaves its library.** A token holds an address of the `bmux_tui` copy that
  made it. A plugin in its own process, or in a library built apart, sees no token at all: the
  presentation stream's hello does not carry one.
- **A picture in use is not drawn into.** `SceneTargets` draws the next frame into another texture
  while someone holds the last one, and reuses up to four.
