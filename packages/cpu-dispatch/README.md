# BMUX CPU dispatch

Runs the fastest version of a kernel the CPU offers. bmux ships one portable
binary per architecture, so code compiled for newer instructions (AVX2, FMA,
PCLMUL, the ARM extensions) must be chosen while it runs. `dispatch!` compiles a
kernel once per instruction tier, picks one per call, and keeps the choice
sound: a tier's code is only reachable on a CPU that has its features.

- `dispatch!`: a function whose body is compiled for each listed tier, or
  replaced on a tier by a hand-written version.
- `Tier`, `Tiers`: what the CPU offers and what may be used.
- `set_process_limit`, `BMUX_CPU_TIER` and `with_limit`: use less than that, for a
  whole process, one run, or one piece of work.
- `testing::assert_tiers_equal`: every tier must give the same bits.

The features `force-portable` and `simulator` compile every choice down to the
portable version. See `docs/development/hardware-acceleration.md` for how to
write a kernel.
