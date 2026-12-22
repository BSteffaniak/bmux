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
- The terminal parser takes non-ASCII text at half the speed of ASCII.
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
