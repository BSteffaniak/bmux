# bmux_vmem

Reserve a contiguous range of address space once, then commit, decommit and discard
granule-aligned parts of it on demand. Built for garbage-collected heaps with compressed
pointers (a 4–32 GiB cage where a 32-bit offset from the base is a pointer), arenas, large
growable buffers and ring buffers. No dependencies beyond `libc` (Unix) and `windows-sys`
(Windows).

```rust
use bmux_vmem::{Decommit, Reservation, ReservationOptions};

let options = ReservationOptions::new(32 << 30) // 32 GiB of address space, no memory
    .alignment(4 << 30)
    .granule(256 * 1024)                          // unit of commit and of state tracking
    .decommit(Decommit::Lazy);
let mut cage = Reservation::with_options(&options)?;
cage.commit(0, 1 << 20)?;                         // one mprotect for the whole run
let base = cage.as_ptr();                         // Gc(offset) -> base + offset
cage.decommit(0, 1 << 20)?;                       // one madvise (+ mprotect)
```

## API

- `Reservation::new(size)`, `Reservation::with_options(&ReservationOptions)`, or
  `Reservation::<B>::reserve(&options)` for an explicit backend.
- `ReservationOptions`: `alignment` (any power of two; beyond the allocation granularity it
  over-reserves and trims), `granule` (power of two ≥ page size), `guard_size` (inaccessible
  pages on each side), `decommit` (`Release` or `Lazy`), `protect_uncommitted`, `huge_pages`.
- `commit(offset, len)`, `decommit(offset, len)`, `discard(offset, len)` (zero and return the
  memory, staying committed), `populate(offset, len)` (fault in now), `unsafe protect(offset,
  len, Protection)`. Ranges are byte offsets from `base()`, multiples of the granule.
- Queries: `base`, `as_ptr`, `size`, `granule`, `page_size`, `guard_size`, `committed_bytes`,
  `is_committed(offset, len)`, `committed_runs()`, `protects_uncommitted`,
  `recommit_reads_zero`.
- Safe access: `slice(offset, len)` / `slice_mut(offset, len)` return `None` unless every byte
  is committed.
- `page_size()` and `allocation_granularity()`, queried once and cached.
- Drop releases the address range.

Every operation skips granules already in the wanted state using a one-bit-per-granule
bitset (no system call), and makes one system call per remaining contiguous run.

## Backends and semantics

`Reservation<B = Native>`; `Native` is `Os` on Unix and Windows and `Heap` elsewhere
(WebAssembly, unknown systems) and under Miri, so consumers need no `cfg`s.

| | Linux / Android | macOS, BSDs, other Unix | Windows | `Heap` (`std::alloc`) |
| --- | --- | --- | --- | --- |
| reserve | `mmap(PROT_NONE, MAP_NORESERVE)`, trim for alignment | same | `VirtualAlloc(MEM_RESERVE)`, over-reserve for alignment | `alloc_zeroed` of the whole size |
| commit | `mprotect(RW)` | same | `VirtualAlloc(MEM_COMMIT)` | bookkeeping |
| decommit `Release` | `madvise(DONTNEED)` + `mprotect(NONE)` | `mmap(MAP_FIXED, PROT_NONE)` | `VirtualFree(MEM_DECOMMIT)` | zero the range |
| decommit `Lazy` | `madvise(FREE)` + `mprotect(NONE)` | same | as `Release` | nothing |
| discard | `madvise(DONTNEED)` | `mmap(MAP_FIXED, RW)` | decommit + commit | zero the range |
| populate | `madvise(POPULATE_WRITE)` (5.14+), else one write per page | one write per page | one write per page | nothing |
| huge pages | `madvise(HUGEPAGE)` | ignored | ignored (large pages need a privilege and up-front commit) | ignored |
| core dumps | left out: `madvise(DONTDUMP)` | in them | as Windows is set | as other memory |
| uncommitted access | faults | faults | faults | allowed (not trapped) |
| decommit returns memory | yes | yes | yes | no (only on drop) |

Zeroing promises, identical on every backend: memory reads zero the first time it is
committed; after `Decommit::Release` it reads zero when recommitted; after `Decommit::Lazy`
it reads either its old contents or zero (the kernel reclaims `MADV_FREE` pages only under
pressure); `discard` always leaves zeros. Never zero memory the crate already promises is zero.

With `protect_uncommitted(false)` (Unix), the whole range is mapped read-write up front, still
charging no memory until touched: commit becomes pure bookkeeping, decommit one `madvise`, and
the mapping never splits into many kernel areas (Linux caps a process at
`vm.max_map_count`, 65 530 by default; a protected reservation whose committed and
uncommitted granules alternate uses one area per run). Uncommitted access is then not trapped.
Under strict overcommit accounting (`vm.overcommit_memory = 2`) the kernel refuses this and
the reservation stays protected; `protects_uncommitted()` tells. Windows always protects.

## Performance

`cargo bench -p bmux_vmem --bench throughput` on Linux 6.12, x86-64, 4 KiB pages (mean per
operation; "touch" writes one byte per page, faulting every page in, which dominates):

| one 256 KiB region: commit + touch + decommit | time | throughput |
| --- | ---: | ---: |
| `Os`, protected, `Release` | 104 µs | 2.4 GiB/s |
| `Os`, protected, `Lazy` | 21 µs | 11.5 GiB/s |
| `Os`, unprotected, `Release` | 98 µs | 2.5 GiB/s |
| `Os`, unprotected, `Lazy` | 6.8 µs | 35.8 GiB/s |
| `Os`, protected, `Release`, `populate` before touch | 80 µs | 3.1 GiB/s |
| `Heap` backend, `Release` (memset on decommit) | 12.6 µs | 19.3 GiB/s |
| `std::alloc::alloc_zeroed` (256 KiB-aligned) + `dealloc` | 114 µs | 2.1 GiB/s |
| raw `mprotect` + `madvise` + `mprotect` (no bookkeeping) | 98 µs | 2.5 GiB/s |
| raw `mprotect` + `mmap(MAP_FIXED)` | 102 µs | 2.4 GiB/s |

| 64 MiB | time | throughput |
| --- | ---: | ---: |
| commit + touch + decommit, one call each | 37 ms | 1.7 GiB/s |
| same, one call per 256 KiB region | 38 ms | 1.6 GiB/s |
| commit + `populate` + touch + decommit | 31 ms | 2.0 GiB/s |
| huge pages (2 MiB-aligned), commit + touch + decommit | 54 ms | 1.2 GiB/s |
| `std::alloc::alloc_zeroed` + touch + `dealloc` | 43 ms | 1.5 GiB/s |

| region reuse after a sweep (256 KiB, committed) | time |
| --- | ---: |
| `discard` + touch | 103 µs |
| `decommit` + `commit` + touch | 100 µs |
| keep committed, `memset` zero | 3.4 µs |

| bookkeeping (no system call) | time |
| --- | ---: |
| redundant commit of a committed 256 KiB region | 5 ns |
| redundant commit of 64 MiB (256 granules) | 6 ns |
| redundant decommit of an uncommitted region | 5 ns |
| `is_committed` | 2 ns |
| reserve + release a 32 GiB cage (16 KiB bitset) | 10.7 µs |
| reserve + release a 32 GiB cage aligned to 4 GiB | 15.6 µs |

What the numbers say:

- The wrapper costs nothing measurable over raw system calls; page faults (about 1.5 µs per
  4 KiB page on this machine) dominate any path that returns memory and touches it again.
- `Lazy` decommit is 5–15× cheaper to cycle than `Release` when memory is reused soon, since
  `MADV_FREE` pages that were not reclaimed come back without a fault.
- Keeping a free region committed and clearing it with `memset` is 30× cheaper than returning
  it to the system and faulting it back. Return memory only for regions that stay free (with
  hysteresis), and prefer `Lazy` for those.
- Transparent huge pages did not help this cycle (zeroing 2 MiB pages and splitting them on
  decommit cost more); they pay off for long-lived, densely used memory.

## Safety model

All `unsafe` code lives in the backends (`src/backend/{unix,windows,heap}.rs`) and in
`Reservation`'s slice accessors. Each `unsafe` block has a `SAFETY` comment; the invariants are:

- a `Region` is released exactly once, on drop, by the backend that made it;
- the backends only receive page-aligned ranges inside the usable range of a live region,
  validated by `Reservation` against the granule bitset;
- `slice` / `slice_mut` only cover committed granules, and decommit, discard and drop take
  `&mut self` or `self`, so no safe borrow can outlive the memory it points to;
- raw pointers from `as_ptr` are valid in committed granules until they are decommitted or the
  reservation is dropped (mutating calls do not invalidate them); `protect` is `unsafe` because
  a non-read-write protection would make the safe accessors fault.

`Reservation` is `Send` and `Sync` (exclusive ownership, no interior mutability) and has no
locks: callers that share one across threads wrap it themselves.

## Tests

- Unit tests run every operation on every backend the target has (`src/tests.rs`): zeroing
  promises per policy, alignment up to 4 GiB, guard pages, range validation, a 32 GiB cage, and
  protections. Faults are never provoked: on Unix, access is probed through a pipe, where the
  kernel reports `EFAULT` for an inaccessible buffer instead of raising a signal. On Linux,
  `mincore` checks that decommit and discard really return memory.
- `tests/stress.rs` runs random commit, decommit, discard and write sequences against a model of
  committed state and contents for every backend, policy and protection mode.
- The bitset and the `Heap` backend are safe Rust or plain `std::alloc`, and `Native` is `Heap`
  under Miri, so `cargo miri test -p bmux_vmem` runs the bookkeeping, the heap backend and the
  stress model (the `Os` cases are compiled out).

## Simulation

`runs = false` in `[package.metadata.switchy.simulation]`: the `Os` backend calls libc and
windows-sys, which the simulation rules forbid inside a run, and no simulation links the crate.
`Heap` is deterministic, so a simulated consumer should select `Reservation<Heap>`.
