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
