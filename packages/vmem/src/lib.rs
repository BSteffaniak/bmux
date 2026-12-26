#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Virtual memory: reserve a contiguous address range once, then commit, decommit and
//! discard parts of it on demand.
//!
//! A [`Reservation`] owns a range of address space with no memory behind it. Committing a
//! granule-aligned range makes it readable and writable; decommitting returns its memory to
//! the operating system; dropping the reservation releases the address range. The typical
//! users are garbage-collected heaps with compressed pointers (reserve a 4–32 GiB cage, so a
//! 32-bit offset from the base is a pointer), arenas, large growable buffers and ring buffers.
//!
//! ```
//! use bmux_vmem::{Reservation, ReservationOptions};
//!
//! let options = ReservationOptions::new(1 << 30).granule(256 * 1024);
//! let mut cage = Reservation::with_options(&options)?;
//! cage.commit(0, 512 * 1024)?;
//! cage.slice_mut(0, 4).unwrap().copy_from_slice(b"heap");
//! cage.decommit(0, 512 * 1024)?;
//! # Ok::<(), bmux_vmem::Error>(())
//! ```
//!
//! # Performance model
//!
//! - Every operation is a thin, inlined wrapper over one system call per contiguous run, with
//!   no allocation, no locks (the reservation is caller-owned: mutation takes `&mut self`) and
//!   no zeroing the kernel already guarantees.
//! - Each reservation keeps one bit per granule of committed state, so redundant commits and
//!   decommits cost a few word operations and no system call, and a commit of a range that is
//!   partly committed issues one call per uncommitted run.
//! - With [`ReservationOptions::protect_uncommitted`] off (Unix only), the range is mapped
//!   readable and writable up front with no memory charged: commit is pure bookkeeping, and
//!   decommit is a single `madvise`. This also avoids splitting the mapping into one kernel
//!   area per commit boundary (Linux limits a process to about 65 000 of them).
//!
//! # Backends
//!
//! [`Os`] uses `mmap`/`mprotect`/`madvise` on Unix and `VirtualAlloc`/`VirtualFree` on Windows.
//! [`Heap`] runs anywhere with `std::alloc`: the same API and the same zeroing promises, but
//! memory is allocated for the whole reservation up front, is not returned to the system on
//! decommit, and uncommitted access is not trapped. [`Native`] (the default type parameter of
//! [`Reservation`]) is [`Os`] where it exists and [`Heap`] otherwise (and under Miri), so
//! consumers never need `cfg`s.
//!
//! # Safety model
//!
//! All `unsafe` code lives in the backends (`backend/unix.rs`, `backend/windows.rs`,
//! `backend/heap.rs`) and in the few accessors of [`Reservation`] that turn committed memory
//! into slices. The safe API guarantees that a slice only covers committed granules, and the
//! borrow checker prevents decommitting or dropping while a slice is alive. Raw pointers from
//! [`Reservation::as_ptr`] are the caller's responsibility: they may be dereferenced only within
//! committed granules, before those are decommitted and before the reservation is dropped.

mod backend;
mod error;
mod granules;
mod options;
mod reservation;
#[cfg(test)]
mod tests;

#[cfg(all(any(unix, windows), not(miri), not(target_os = "emscripten")))]
pub use backend::Os;
pub use backend::{Backend, Heap, Native};
pub use error::{Error, Result};
pub use options::{Decommit, Protection, ReservationOptions};
pub use reservation::{CommittedRuns, Reservation};

/// Gives the memory `malloc` holds free back to the operating system, where it can.
///
/// glibc keeps freed blocks of a large heap for the process otherwise. For after a large heap
/// was freed as a whole: it walks every free block.
pub fn release_free_memory() {
    backend::release_free_memory();
}

/// Has `malloc` keep at most `bytes` free at the end of each of its heaps, for the whole
/// process.
///
/// glibc has a heap for every few threads and starts with a low limit, but raises it, up to
/// 64 MiB a heap, when a large block is freed; [`release_free_memory`] does not shrink the
/// heaps of threads. Blocks larger than `bytes` that no free block has room for get mappings
/// of their own, which end with them. A heap shrinks down to its last block in use; a small
/// freed one that the thread's cache holds counts as such until the thread ends. Limits set in
/// the environment stay.
///
/// Small blocks join the free memory around them as soon as they are freed, which makes
/// allocating many of them somewhat slower.
pub fn limit_free_memory(bytes: usize) {
    backend::limit_free_memory(bytes);
}

/// [`release_free_memory`] at the end of a thread that used a lot of memory and freed it.
///
/// That is one that touched 64 MiB or more, or any in a process that takes 256 MiB. A no-op
/// for others: their memory is soon used again.
pub fn release_thread_memory() {
    if backend::thread_touched().is_some_and(|bytes| bytes >= HEAVY_THREAD)
        || backend::resident().is_some_and(|bytes| bytes >= HEAVY_PROCESS)
    {
        release_free_memory();
    }
}

/// See [`release_thread_memory`].
const HEAVY_THREAD: usize = 64 << 20;
/// See [`release_thread_memory`].
const HEAVY_PROCESS: usize = 256 << 20;

/// The [`Native`] backend's page size in bytes: the unit of protection and of commit.
///
/// Queried from the operating system once and cached.
#[inline]
#[must_use]
pub fn page_size() -> usize {
    <Native as backend::sealed::Sealed>::page_size()
}

/// The [`Native`] backend's allocation granularity in bytes: the alignment every reservation
/// gets for free (the page size on Unix, 64 KiB on Windows).
///
/// Queried from the operating system once and cached.
#[inline]
#[must_use]
pub fn allocation_granularity() -> usize {
    <Native as backend::sealed::Sealed>::allocation_granularity()
}
