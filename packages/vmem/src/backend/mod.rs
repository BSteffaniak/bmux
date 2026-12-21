//! Backends: the operating system's virtual memory, or `std::alloc` anywhere.

mod heap;
#[cfg(all(unix, not(miri), not(target_os = "emscripten")))]
mod unix;
#[cfg(all(windows, not(miri)))]
mod windows;

pub use heap::Heap;

/// The operating system's virtual memory: `mmap` on Unix, `VirtualAlloc` on Windows.
#[cfg(all(any(unix, windows), not(miri), not(target_os = "emscripten")))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Os;

/// The best backend for this target: [`Os`] where it exists, [`Heap`] otherwise and under Miri.
#[cfg(all(any(unix, windows), not(miri), not(target_os = "emscripten")))]
pub type Native = Os;

/// The best backend for this target: [`Os`] where it exists, [`Heap`] otherwise and under Miri.
#[cfg(not(all(any(unix, windows), not(miri), not(target_os = "emscripten"))))]
pub type Native = Heap;

/// A source of reservations. Sealed: [`Os`] and [`Heap`] are the implementations.
pub trait Backend: sealed::Sealed {
    /// A short name for diagnostics (`"unix"`, `"windows"` or `"heap"`).
    const NAME: &'static str;
    /// Whether decommit returns memory to the system and uncommitted access can fault.
    const VIRTUAL: bool;
}

pub mod sealed {
    use core::ptr::NonNull;

    use crate::{Decommit, Protection, Result};

    /// What to reserve: all sizes already validated and rounded.
    #[derive(Clone, Copy, Debug)]
    pub struct Request {
        /// Usable bytes, a multiple of the page size.
        pub size: usize,
        /// Alignment of the usable base, a power of two at least the page size.
        pub align: usize,
        /// Guard bytes on each side, a multiple of the page size.
        pub guard: usize,
        pub protect_uncommitted: bool,
        pub huge_pages: bool,
    }

    /// A live reservation as the backend made it.
    #[derive(Clone, Copy, Debug)]
    pub struct Region {
        /// What to hand back to `release`.
        pub raw: NonNull<u8>,
        pub raw_len: usize,
        pub raw_align: usize,
        /// The usable base, aligned as requested.
        pub base: NonNull<u8>,
        /// The guard actually in place on each side.
        pub guard: usize,
        /// Whether uncommitted memory is inaccessible (else it is mapped read-write).
        pub protected: bool,
    }

    /// The raw operations. Every pointer and length passed to them lies within a live
    /// region's usable range and is page-aligned; `commit`, `decommit`, `discard`, `populate`
    /// and `protect` are only called as their documentation in `Reservation` says.
    pub trait Sealed {
        fn page_size() -> usize;
        fn allocation_granularity() -> usize;
        /// Reserve address space as `request` says.
        fn reserve(request: &Request) -> Result<Region>;
        /// Release a region `reserve` returned.
        ///
        /// # Safety
        /// `region` came from `reserve` of this backend and is released once; nothing accesses
        /// it afterwards.
        unsafe fn release(region: &Region);
        /// Make uncommitted pages of a protected region readable and writable (they read
        /// zero if never committed or decommitted with `Release`).
        ///
        /// # Safety
        /// The range is in a live region's usable range.
        unsafe fn commit(ptr: NonNull<u8>, len: usize) -> Result<()>;
        /// Decommit committed pages.
        ///
        /// # Safety
        /// The range is in a live region's usable range and nothing references it.
        unsafe fn decommit(
            ptr: NonNull<u8>,
            len: usize,
            policy: Decommit,
            protected: bool,
        ) -> Result<()>;
        /// Zero committed pages, returning their memory, keeping them committed.
        ///
        /// # Safety
        /// The range is committed and nothing references it.
        unsafe fn discard(ptr: NonNull<u8>, len: usize, protected: bool) -> Result<()>;
        /// Fault committed pages in writable now.
        ///
        /// # Safety
        /// The range is committed and read-write.
        unsafe fn populate(ptr: NonNull<u8>, len: usize) -> Result<()>;
        /// Change the protection of committed pages.
        ///
        /// # Safety
        /// The range is committed and the caller upholds `Reservation::protect`'s contract.
        unsafe fn protect(ptr: NonNull<u8>, len: usize, protection: Protection) -> Result<()>;
    }
}

/// Write to every page of `[ptr, ptr + len)` so it is faulted in writable, without changing
/// its contents (an atomic add of zero, so concurrent writers are not a data race).
///
/// # Safety
/// The range is committed, read-write and page-aligned.
#[cfg(all(any(unix, windows), not(miri), not(target_os = "emscripten")))]
pub unsafe fn touch(ptr: core::ptr::NonNull<u8>, len: usize, page: usize) {
    use core::sync::atomic::{AtomicU8, Ordering};
    let mut offset = 0;
    while offset < len {
        // SAFETY: `offset < len`, so the byte is within the committed read-write range, which
        // stays valid for this call; `AtomicU8` has alignment 1.
        unsafe { AtomicU8::from_ptr(ptr.as_ptr().add(offset)) }.fetch_add(0, Ordering::Relaxed);
        offset += page;
    }
}
