//! Windows: `VirtualAlloc`, `VirtualFree` and `VirtualProtect`.
//!
//! A reservation is one `MEM_RESERVE` region of `PAGE_NOACCESS` pages. Windows charges
//! committed memory against the system commit limit, so uncommitted memory is always
//! protected (`protect_uncommitted(false)` is ignored). `MEM_DECOMMIT` returns the pages and a
//! later `MEM_COMMIT` reads zero, for both decommit policies. Large pages (`MEM_LARGE_PAGES`)
//! need a privilege and must be committed at reservation time, so the huge-page hint is
//! ignored.

use core::ffi::c_void;
use core::ptr::{NonNull, null};
use core::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_PROTECTION_FLAGS,
    PAGE_READONLY, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

use super::sealed::{Region, Request, Sealed};
use super::{Backend, Os, touch};
use crate::{Decommit, Error, Protection, Result};

static PAGE: AtomicUsize = AtomicUsize::new(0);
static GRANULARITY: AtomicUsize = AtomicUsize::new(0);

/// `ERROR_NOT_ENOUGH_MEMORY`, `ERROR_OUTOFMEMORY` and `ERROR_COMMITMENT_LIMIT`.
const OUT_OF_MEMORY: [i32; 3] = [8, 14, 1455];

#[cold]
fn query_system() -> (usize, usize) {
    // SAFETY: `SYSTEM_INFO` is plain data; `GetSystemInfo` fills it and cannot fail.
    let info = unsafe {
        let mut info: SYSTEM_INFO = core::mem::zeroed();
        GetSystemInfo(&raw mut info);
        info
    };
    let page = usize::try_from(info.dwPageSize)
        .ok()
        .filter(|p| p.is_power_of_two())
        .unwrap_or(4096);
    let granularity = usize::try_from(info.dwAllocationGranularity)
        .ok()
        .filter(|g| g.is_power_of_two() && *g >= page)
        .unwrap_or_else(|| page.max(65536));
    PAGE.store(page, Ordering::Relaxed);
    GRANULARITY.store(granularity, Ordering::Relaxed);
    (page, granularity)
}

#[cold]
fn last_error() -> Error {
    match std::io::Error::last_os_error().raw_os_error() {
        Some(code) if OUT_OF_MEMORY.contains(&code) => Error::OutOfMemory,
        Some(code) => Error::Os(code),
        None => Error::Os(0),
    }
}

#[inline]
fn check(ok: i32) -> Result<()> {
    if ok == 0 { Err(last_error()) } else { Ok(()) }
}

#[inline]
const fn addr(ptr: NonNull<u8>) -> *mut c_void {
    ptr.as_ptr().cast()
}

/// Reserve `len` bytes anywhere.
fn reserve_any(len: usize) -> Result<NonNull<u8>> {
    // SAFETY: reserving fresh address space has no preconditions.
    let p = unsafe { VirtualAlloc(null(), len, MEM_RESERVE, PAGE_NOACCESS) };
    NonNull::new(p.cast::<u8>()).ok_or_else(last_error)
}

impl Backend for Os {
    const NAME: &'static str = "windows";
    const VIRTUAL: bool = true;
}

impl Sealed for Os {
    #[inline]
    fn page_size() -> usize {
        match PAGE.load(Ordering::Relaxed) {
            0 => query_system().0,
            page => page,
        }
    }

    #[inline]
    fn allocation_granularity() -> usize {
        match GRANULARITY.load(Ordering::Relaxed) {
            0 => query_system().1,
            granularity => granularity,
        }
    }

    fn reserve(request: &Request) -> Result<Region> {
        let total = request
            .guard
            .checked_mul(2)
            .and_then(|guards| guards.checked_add(request.size))
            .ok_or(Error::InvalidSize)?;
        // Try an exact reservation first; it is aligned to the allocation granularity.
        let mut raw = reserve_any(total)?;
        let mut raw_len = total;
        if !(raw.addr().get() + request.guard).is_multiple_of(request.align) {
            // A region can only be released whole, so instead of trimming, over-reserve by
            // the alignment and keep the slack (address space only).
            // SAFETY: the region just reserved, released once.
            unsafe { VirtualFree(addr(raw), 0, MEM_RELEASE) };
            raw_len = total.checked_add(request.align).ok_or(Error::InvalidSize)?;
            raw = reserve_any(raw_len)?;
        }
        let base_addr = (raw.addr().get() + request.guard).next_multiple_of(request.align);
        // SAFETY: `base_addr - raw + size + guard <= raw_len`, inside the region.
        let base = unsafe { raw.add(base_addr - raw.addr().get()) };
        Ok(Region {
            raw,
            raw_len,
            raw_align: Self::page_size(),
            base,
            guard: request.guard,
            protected: true,
        })
    }

    unsafe fn release(region: &Region) {
        // SAFETY: the caller guarantees this is our live region, released once.
        unsafe { VirtualFree(addr(region.raw), 0, MEM_RELEASE) };
    }

    #[inline]
    unsafe fn commit(ptr: NonNull<u8>, len: usize) -> Result<()> {
        // SAFETY: forwarded from the caller: inside our reservation.
        let p = unsafe { VirtualAlloc(addr(ptr), len, MEM_COMMIT, PAGE_READWRITE) };
        if p.is_null() {
            Err(last_error())
        } else {
            Ok(())
        }
    }

    #[inline]
    unsafe fn decommit(
        ptr: NonNull<u8>,
        len: usize,
        _policy: Decommit,
        _protected: bool,
    ) -> Result<()> {
        // SAFETY: forwarded from the caller: inside our reservation, unreferenced.
        check(unsafe { VirtualFree(addr(ptr), len, MEM_DECOMMIT) })
    }

    unsafe fn discard(ptr: NonNull<u8>, len: usize, protected: bool) -> Result<()> {
        // SAFETY: forwarded from the caller: committed and unreferenced.
        unsafe {
            Self::decommit(ptr, len, Decommit::Release, protected)?;
            Self::commit(ptr, len)
        }
    }

    unsafe fn populate(ptr: NonNull<u8>, len: usize) -> Result<()> {
        // SAFETY: forwarded from the caller: committed and read-write.
        unsafe { touch(ptr, len, Self::page_size()) };
        Ok(())
    }

    unsafe fn protect(ptr: NonNull<u8>, len: usize, protection: Protection) -> Result<()> {
        let new: PAGE_PROTECTION_FLAGS = match protection {
            Protection::None => PAGE_NOACCESS,
            Protection::ReadOnly => PAGE_READONLY,
            Protection::ReadWrite => PAGE_READWRITE,
        };
        let mut old: PAGE_PROTECTION_FLAGS = 0;
        // SAFETY: forwarded from the caller: committed pages of our reservation.
        check(unsafe { VirtualProtect(addr(ptr), len, new, &raw mut old) })
    }
}
