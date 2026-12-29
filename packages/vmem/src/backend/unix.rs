//! Unix: `mmap`, `mprotect`, `madvise` and `munmap`.
//!
//! A reservation is one private anonymous `PROT_NONE` mapping with `MAP_NORESERVE` (no swap
//! or commit charge until written). Linux and the other systems differ only where the
//! semantics do, and both paths compile on every Unix:
//!
//! | operation | Linux / Android | macOS, BSDs, others |
//! |---|---|---|
//! | commit | `mprotect(RW)` | same |
//! | decommit `Release` | `madvise(DONTNEED)` (+ `mprotect(NONE)`) | `mmap(MAP_FIXED)` fresh pages |
//! | decommit `Lazy` | `madvise(FREE)` (+ `mprotect(NONE)`) | same |
//! | discard | `madvise(DONTNEED)` | `mmap(MAP_FIXED, RW)` |
//! | populate | `madvise(POPULATE_WRITE)`, else touch | touch |
//!
//! `MADV_DONTNEED` on a private anonymous mapping zero-fills on the next touch on Linux; on
//! macOS and the BSDs it only hints, so those replace the pages with a new mapping instead.
//!
//! On Linux and Android a reservation is not in core dumps: the kernel would go through all of
//! it, untouched pages too, which takes a crashed program with 32 GiB many seconds.

use core::ffi::c_int;
use core::ptr::{NonNull, null_mut};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use libc::{
    MAP_ANON, MAP_FAILED, MAP_FIXED, MAP_PRIVATE, PROT_NONE, PROT_READ, PROT_WRITE, c_void,
};

use super::sealed::{Region, Request, Sealed};
use super::{Backend, Os, touch};
use crate::{Decommit, Error, Protection, Result};

/// Linux semantics (`MADV_DONTNEED` zero-fills private anonymous pages).
const LINUX: bool = cfg!(any(target_os = "linux", target_os = "android"));

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
const NORESERVE: c_int = libc::MAP_NORESERVE;
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
const NORESERVE: c_int = 0;

/// `MADV_FREE`, where the system has it.
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
const MADV_LAZY: Option<c_int> = Some(libc::MADV_FREE);
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)))]
const MADV_LAZY: Option<c_int> = None;

const FLAGS: c_int = MAP_PRIVATE | MAP_ANON | NORESERVE;
const RW: c_int = PROT_READ | PROT_WRITE;

static PAGE: AtomicUsize = AtomicUsize::new(0);
/// Set once `MADV_FREE` was refused (Linux before 4.5), so later calls go straight to
/// `MADV_DONTNEED`.
static NO_MADV_FREE: AtomicBool = AtomicBool::new(false);
/// Set once `MADV_POPULATE_WRITE` was refused (Linux before 5.14).
#[cfg(any(target_os = "linux", target_os = "android"))]
static NO_POPULATE: AtomicBool = AtomicBool::new(false);

#[cold]
fn query_page_size() -> usize {
    // SAFETY: `sysconf` has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page = usize::try_from(page)
        .ok()
        .filter(|p| p.is_power_of_two())
        .unwrap_or(4096);
    PAGE.store(page, Ordering::Relaxed);
    page
}

#[cold]
fn last_error() -> Error {
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ENOMEM) => Error::OutOfMemory,
        Some(code) => Error::Os(code),
        None => Error::Os(0),
    }
}

#[inline]
fn check(result: c_int) -> Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

#[inline]
const fn addr(ptr: NonNull<u8>) -> *mut c_void {
    ptr.as_ptr().cast()
}

/// # Safety
/// The range is page-aligned and inside a live reservation.
#[inline]
unsafe fn mprotect(ptr: NonNull<u8>, len: usize, prot: c_int) -> Result<()> {
    // SAFETY: per the caller, the range belongs to our own mapping.
    check(unsafe { libc::mprotect(addr(ptr), len, prot) })
}

/// # Safety
/// The range is page-aligned, inside a live reservation and unreferenced.
#[inline]
unsafe fn madvise(ptr: NonNull<u8>, len: usize, advice: c_int) -> Result<()> {
    // SAFETY: per the caller, the range belongs to our own mapping and dropping its contents
    // is allowed.
    check(unsafe { libc::madvise(addr(ptr), len, advice) })
}

/// Replace the range with fresh zero pages of protection `prot`, atomically.
///
/// # Safety
/// The range is page-aligned, inside a live reservation and unreferenced.
unsafe fn remap(ptr: NonNull<u8>, len: usize, prot: c_int) -> Result<()> {
    // SAFETY: `MAP_FIXED` over a range of our own mapping replaces exactly those pages.
    let p = unsafe { libc::mmap(addr(ptr), len, prot, FLAGS | MAP_FIXED, -1, 0) };
    if p == MAP_FAILED {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Drop contents lazily where the system can.
///
/// # Safety
/// As for [`madvise`].
unsafe fn advise_lazy(ptr: NonNull<u8>, len: usize) -> Result<()> {
    if let Some(free) = MADV_LAZY
        && !NO_MADV_FREE.load(Ordering::Relaxed)
    {
        // SAFETY: forwarded from the caller.
        match unsafe { madvise(ptr, len, free) } {
            Err(Error::Os(libc::EINVAL)) => NO_MADV_FREE.store(true, Ordering::Relaxed),
            result => return result,
        }
    }
    if LINUX {
        // SAFETY: forwarded from the caller.
        unsafe { madvise(ptr, len, libc::MADV_DONTNEED) }
    } else {
        // Without `MADV_FREE`, freeing for real is the closest promise.
        // SAFETY: forwarded from the caller.
        unsafe { remap(ptr, len, RW) }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn advise_huge(ptr: NonNull<u8>, len: usize) {
    // A hint: kernels without transparent huge pages refuse it, which is fine.
    // SAFETY: the range is a fresh reservation; the advice changes no contents.
    let _ = unsafe { madvise(ptr, len, libc::MADV_HUGEPAGE) };
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
const fn advise_huge(_ptr: NonNull<u8>, _len: usize) {}

/// Leaves the range out of core dumps.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn leave_out_of_dumps(ptr: NonNull<u8>, len: usize) {
    // Nothing depends on it, so a refusal is fine.
    // SAFETY: the range is a fresh reservation; the advice changes no contents.
    let _ = unsafe { madvise(ptr, len, libc::MADV_DONTDUMP) };
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
const fn leave_out_of_dumps(_ptr: NonNull<u8>, _len: usize) {}

/// Populate with `MADV_POPULATE_WRITE`; `Ok(false)` if the kernel lacks it.
///
/// # Safety
/// The range is committed and read-write.
#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe fn populate_write(ptr: NonNull<u8>, len: usize) -> Result<bool> {
    if NO_POPULATE.load(Ordering::Relaxed) {
        return Ok(false);
    }
    // SAFETY: forwarded from the caller; populating changes no contents.
    match unsafe { madvise(ptr, len, libc::MADV_POPULATE_WRITE) } {
        Ok(()) => Ok(true),
        Err(Error::Os(libc::EINVAL)) => {
            NO_POPULATE.store(true, Ordering::Relaxed);
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[allow(clippy::unnecessary_wraps)] // Same signature as the Linux version.
const unsafe fn populate_write(_ptr: NonNull<u8>, _len: usize) -> Result<bool> {
    Ok(false)
}

impl Backend for Os {
    const NAME: &'static str = "unix";
    const VIRTUAL: bool = true;
}

impl Sealed for Os {
    #[inline]
    fn page_size() -> usize {
        match PAGE.load(Ordering::Relaxed) {
            0 => query_page_size(),
            page => page,
        }
    }

    #[inline]
    fn allocation_granularity() -> usize {
        Self::page_size()
    }

    fn reserve(request: &Request) -> Result<Region> {
        let page = Self::page_size();
        let total = request
            .guard
            .checked_mul(2)
            .and_then(|guards| guards.checked_add(request.size))
            .ok_or(Error::InvalidSize)?;
        // Mappings are page-aligned; over-reserve by the rest of the alignment and trim.
        let map_len = total
            .checked_add(request.align - page)
            .ok_or(Error::InvalidSize)?;
        // SAFETY: a fresh anonymous mapping at an address of the kernel's choosing.
        let start = unsafe { libc::mmap(null_mut(), map_len, PROT_NONE, FLAGS, -1, 0) };
        if start == MAP_FAILED {
            return Err(last_error());
        }
        let start = start.cast::<u8>();
        let base_addr = (start.addr() + request.guard).next_multiple_of(request.align);
        let head = base_addr - request.guard - start.addr();
        let tail = map_len - head - total;
        // SAFETY: `head + total + tail == map_len`, so both offsets stay within the mapping.
        let (raw, end) = unsafe { (start.add(head), start.add(head + total)) };
        // SAFETY: the trimmed pieces are page-aligned parts of the mapping just made, which
        // nothing references. Failure would only leave address space reserved.
        unsafe {
            if head > 0 {
                libc::munmap(start.cast(), head);
            }
            if tail > 0 {
                libc::munmap(end.cast(), tail);
            }
        }
        // SAFETY: `raw` is non-null (inside a successful mapping) and `raw + guard` is inside
        // the kept range.
        let raw = unsafe { NonNull::new_unchecked(raw) };
        let base = unsafe { raw.add(request.guard) };
        // All at once and while it is one mapping, so that it splits none.
        leave_out_of_dumps(raw, total);
        // Unprotected: open the usable range up front. Under strict overcommit accounting
        // this charges the whole range and may be refused; then stay protected.
        // SAFETY: the usable range of the mapping just made.
        let protected =
            request.protect_uncommitted || unsafe { mprotect(base, request.size, RW) }.is_err();
        if request.huge_pages {
            advise_huge(base, request.size);
        }
        Ok(Region {
            raw,
            raw_len: total,
            raw_align: page,
            base,
            guard: request.guard,
            protected,
        })
    }

    unsafe fn release(region: &Region) {
        // SAFETY: the caller guarantees this is our live mapping, released once. `munmap`
        // only fails for invalid arguments, which a valid region rules out.
        unsafe { libc::munmap(addr(region.raw), region.raw_len) };
    }

    #[inline]
    unsafe fn commit(ptr: NonNull<u8>, len: usize) -> Result<()> {
        // SAFETY: forwarded from the caller.
        unsafe { mprotect(ptr, len, RW) }
    }

    #[inline]
    unsafe fn decommit(
        ptr: NonNull<u8>,
        len: usize,
        policy: Decommit,
        protected: bool,
    ) -> Result<()> {
        // SAFETY (all calls): forwarded from the caller: inside the reservation, unreferenced.
        unsafe {
            match policy {
                Decommit::Release if !LINUX => {
                    return remap(ptr, len, if protected { PROT_NONE } else { RW });
                }
                Decommit::Release => madvise(ptr, len, libc::MADV_DONTNEED)?,
                Decommit::Lazy => advise_lazy(ptr, len)?,
            }
            if protected {
                mprotect(ptr, len, PROT_NONE)?;
            }
        }
        Ok(())
    }

    #[inline]
    unsafe fn discard(ptr: NonNull<u8>, len: usize, _protected: bool) -> Result<()> {
        // SAFETY (both): forwarded from the caller: committed and unreferenced.
        if LINUX {
            unsafe { madvise(ptr, len, libc::MADV_DONTNEED) }
        } else {
            unsafe { remap(ptr, len, RW) }
        }
    }

    unsafe fn populate(ptr: NonNull<u8>, len: usize) -> Result<()> {
        // SAFETY (both): forwarded from the caller: committed and read-write.
        if !unsafe { populate_write(ptr, len) }? {
            unsafe { touch(ptr, len, Self::page_size()) };
        }
        Ok(())
    }

    unsafe fn protect(ptr: NonNull<u8>, len: usize, protection: Protection) -> Result<()> {
        let prot = match protection {
            Protection::None => PROT_NONE,
            Protection::ReadOnly => PROT_READ,
            Protection::ReadWrite => RW,
        };
        // SAFETY: forwarded from the caller.
        unsafe { mprotect(ptr, len, prot) }
    }
}
