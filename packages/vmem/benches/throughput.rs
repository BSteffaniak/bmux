//! Reserve, commit, decommit and touch throughput, against `std::alloc` aligned allocation.
//!
//! `cargo bench -p bmux_vmem --bench throughput`
//!
//! "touch" writes one byte per page, so every page is faulted in: the cost a heap pays the
//! first time it uses a region.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::hint::black_box;
use std::time::{Duration, Instant};

use bmux_vmem::{Backend, Decommit, Heap, Native, Reservation, ReservationOptions};

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;
const REGION: usize = 256 * KIB;

/// Run `f` repeatedly for about half a second and return the mean time per call.
fn measure(mut f: impl FnMut()) -> Duration {
    f();
    let start = Instant::now();
    let mut runs = 0u32;
    while start.elapsed() < Duration::from_millis(500) {
        f();
        runs += 1;
    }
    start.elapsed() / runs
}

fn report(name: &str, per_op: Duration, bytes: usize) {
    if bytes == 0 {
        println!("{name:<58} {:>10.1} ns", per_op.as_secs_f64() * 1e9);
    } else {
        #[allow(clippy::cast_precision_loss)] // Benchmark arithmetic.
        let gib_per_s = bytes as f64 / per_op.as_secs_f64() / f64::from(1u32 << 30);
        println!(
            "{name:<58} {:>10.0} ns {gib_per_s:>7.2} GiB/s",
            per_op.as_secs_f64() * 1e9
        );
    }
}

/// Write one byte per page of `[ptr, ptr + len)`.
fn touch(ptr: *mut u8, len: usize) {
    let page = bmux_vmem::page_size();
    let mut offset = 0;
    while offset < len {
        // SAFETY: callers pass committed, writable ranges.
        unsafe { ptr.add(offset).write_volatile(1) };
        offset += page;
    }
}

fn region_cycle<B: Backend>(name: &str, decommit: Decommit, protect: bool) {
    let options = ReservationOptions::new(64 * MIB)
        .granule(REGION)
        .decommit(decommit)
        .protect_uncommitted(protect);
    let mut r = Reservation::<B>::reserve(&options).unwrap();
    let base = r.as_ptr();
    let mut next = 0;
    let per_op = measure(|| {
        r.commit(next, REGION).unwrap();
        // SAFETY: inside the reservation.
        touch(unsafe { base.add(next) }, REGION);
        r.decommit(next, REGION).unwrap();
        next = (next + REGION) % r.size();
    });
    report(name, per_op, REGION);
}

fn populate_cycle() {
    let options = ReservationOptions::new(64 * MIB).granule(REGION);
    let mut r = Reservation::<Native>::reserve(&options).unwrap();
    let base = r.as_ptr();
    let per_op = measure(|| {
        r.commit(0, REGION).unwrap();
        r.populate(0, REGION).unwrap();
        touch(base, REGION);
        r.decommit(0, REGION).unwrap();
    });
    report(
        "os protected, release, populate before touch",
        per_op,
        REGION,
    );
}

fn std_region_cycle() {
    let layout = Layout::from_size_align(REGION, REGION).unwrap();
    let per_op = measure(|| {
        // SAFETY: a non-zero layout.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null());
        touch(ptr, REGION);
        // SAFETY: allocated above with `layout`.
        unsafe { dealloc(black_box(ptr), layout) };
    });
    report(
        "std alloc_zeroed 256 KiB (aligned) + touch + dealloc",
        per_op,
        REGION,
    );
}

fn bulk(size: usize) {
    let options = ReservationOptions::new(size).granule(REGION);
    let mut r = Reservation::<Native>::reserve(&options).unwrap();
    let base = r.as_ptr();
    let one_call = measure(|| {
        r.commit(0, size).unwrap();
        touch(base, size);
        r.decommit(0, size).unwrap();
    });
    report(
        &format!(
            "os {} MiB: commit + touch + decommit, one call each",
            size / MIB
        ),
        one_call,
        size,
    );
    let per_region = measure(|| {
        for offset in (0..size).step_by(REGION) {
            r.commit(offset, REGION).unwrap();
        }
        touch(base, size);
        for offset in (0..size).step_by(REGION) {
            r.decommit(offset, REGION).unwrap();
        }
    });
    report(
        &format!("os {} MiB: same, one call per 256 KiB region", size / MIB),
        per_region,
        size,
    );
    let populated = measure(|| {
        r.commit(0, size).unwrap();
        r.populate(0, size).unwrap();
        touch(base, size);
        r.decommit(0, size).unwrap();
    });
    report(
        &format!(
            "os {} MiB: commit + populate + touch + decommit",
            size / MIB
        ),
        populated,
        size,
    );
    drop(r);
    let huge = ReservationOptions::new(size)
        .granule(REGION)
        .alignment(2 * MIB)
        .huge_pages(true);
    let mut r = Reservation::<Native>::reserve(&huge).unwrap();
    let base = r.as_ptr();
    let huge_pages = measure(|| {
        r.commit(0, size).unwrap();
        touch(base, size);
        r.decommit(0, size).unwrap();
    });
    report(
        &format!(
            "os {} MiB, huge pages: commit + touch + decommit",
            size / MIB
        ),
        huge_pages,
        size,
    );
    let layout = Layout::from_size_align(size, REGION).unwrap();
    let std = measure(|| {
        // SAFETY: a non-zero layout.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null());
        touch(ptr, size);
        // SAFETY: allocated above with `layout`.
        unsafe { dealloc(black_box(ptr), layout) };
    });
    report(
        &format!("std {} MiB: alloc_zeroed + touch + dealloc", size / MIB),
        std,
        size,
    );
}

fn bookkeeping() {
    let options = ReservationOptions::new(32 << 30).granule(REGION);
    let mut r = Reservation::<Native>::reserve(&options).unwrap();
    r.commit(0, 64 * MIB).unwrap();
    let redundant = measure(|| {
        for _ in 0..1000 {
            r.commit(black_box(MIB), REGION).unwrap();
        }
    });
    report(
        "redundant commit of a committed region (no syscall)",
        redundant / 1000,
        0,
    );
    let redundant_large = measure(|| {
        for _ in 0..1000 {
            r.commit(black_box(0), 64 * MIB).unwrap();
        }
    });
    report(
        "redundant commit of 64 MiB (256 granules)",
        redundant_large / 1000,
        0,
    );
    let redundant_decommit = measure(|| {
        for _ in 0..1000 {
            r.decommit(black_box(128 * MIB), REGION).unwrap();
        }
    });
    report(
        "redundant decommit of an uncommitted region",
        redundant_decommit / 1000,
        0,
    );
    let query = measure(|| {
        for _ in 0..1000 {
            black_box(r.is_committed(black_box(3 * MIB), 4096));
        }
    });
    report("is_committed query", query / 1000, 0);
}

fn reserve_release() {
    let cage = ReservationOptions::new(32 << 30).granule(REGION);
    let per_op = measure(|| {
        black_box(Reservation::<Native>::reserve(&cage).unwrap());
    });
    report(
        "reserve + release a 32 GiB cage (256 KiB granules)",
        per_op,
        0,
    );
    let aligned = cage.alignment(4 << 30);
    let per_op = measure(|| {
        black_box(Reservation::<Native>::reserve(&aligned).unwrap());
    });
    report(
        "reserve + release a 32 GiB cage aligned to 4 GiB",
        per_op,
        0,
    );
}

fn reuse() {
    let options = ReservationOptions::new(64 * MIB).granule(REGION);
    let mut r = Reservation::<Native>::reserve(&options).unwrap();
    let base = r.as_ptr();
    r.commit(0, REGION).unwrap();
    let discard = measure(|| {
        r.discard(0, REGION).unwrap();
        touch(base, REGION);
    });
    report(
        "region reuse: discard + touch (stays committed)",
        discard,
        REGION,
    );
    let recycle = measure(|| {
        r.decommit(0, REGION).unwrap();
        r.commit(0, REGION).unwrap();
        touch(base, REGION);
    });
    report("region reuse: decommit + commit + touch", recycle, REGION);
    let keep = measure(|| {
        // SAFETY: committed above.
        unsafe { base.write_bytes(0, REGION) };
    });
    report("region reuse: keep committed, memset zero", keep, REGION);
}

/// The Linux decommit strategies `Decommit::Release` could use, measured raw.
#[cfg(target_os = "linux")]
fn linux_strategies() {
    use libc::{
        MADV_DONTNEED, MAP_ANON, MAP_FIXED, MAP_NORESERVE, MAP_PRIVATE, PROT_NONE, PROT_READ,
        PROT_WRITE,
    };
    let r = Reservation::<Native>::reserve(&ReservationOptions::new(REGION)).unwrap();
    let ptr = r.as_ptr();
    let rw = PROT_READ | PROT_WRITE;
    let flags = MAP_PRIVATE | MAP_ANON | MAP_NORESERVE | MAP_FIXED;
    // SAFETY (all below): `ptr..ptr + REGION` is our reservation, touched only while
    // read-write; `r` keeps it mapped until the end of this function.
    let madvise = measure(|| unsafe {
        libc::mprotect(ptr.cast(), REGION, rw);
        touch(ptr, REGION);
        libc::madvise(ptr.cast(), REGION, MADV_DONTNEED);
        libc::mprotect(ptr.cast(), REGION, PROT_NONE);
    });
    report(
        "raw linux: mprotect + touch + madvise + mprotect",
        madvise,
        REGION,
    );
    let remap = measure(|| unsafe {
        libc::mprotect(ptr.cast(), REGION, rw);
        touch(ptr, REGION);
        libc::mmap(ptr.cast(), REGION, PROT_NONE, flags, -1, 0);
    });
    report(
        "raw linux: mprotect + touch + mmap(MAP_FIXED)",
        remap,
        REGION,
    );
    drop(r);
}

fn main() {
    println!(
        "page size {} KiB, allocation granularity {} KiB, native backend {}",
        bmux_vmem::page_size() / KIB,
        bmux_vmem::allocation_granularity() / KIB,
        <Native as Backend>::NAME
    );
    println!("\n-- one 256 KiB region: commit + touch + decommit --");
    region_cycle::<Native>("os protected, release", Decommit::Release, true);
    region_cycle::<Native>("os protected, lazy", Decommit::Lazy, true);
    region_cycle::<Native>("os unprotected, release", Decommit::Release, false);
    region_cycle::<Native>("os unprotected, lazy", Decommit::Lazy, false);
    populate_cycle();
    region_cycle::<Heap>("heap backend, release (zeroes)", Decommit::Release, true);
    std_region_cycle();
    #[cfg(target_os = "linux")]
    linux_strategies();
    println!("\n-- bulk --");
    bulk(64 * MIB);
    println!("\n-- region reuse after a sweep --");
    reuse();
    println!("\n-- bookkeeping --");
    bookkeeping();
    println!("\n-- reservations --");
    reserve_release();
}
