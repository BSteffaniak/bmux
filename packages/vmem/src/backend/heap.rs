//! A portable backend over `std::alloc`, for targets without virtual memory (WebAssembly,
//! unknown systems) and for Miri.
//!
//! The whole reservation is allocated zeroed up front (lazily zeroed by the system allocator
//! where it can). Commit is bookkeeping; decommit with [`Decommit::Release`] and discard zero
//! the range so the zeroing promises match [`Os`](super::Os); nothing is returned to the system
//! before drop, uncommitted access does not fault, guard pages and protection are not
//! available. Deterministic: no system calls beyond the allocator.

use core::ptr::NonNull;
use std::alloc::{Layout, alloc_zeroed, dealloc};

use super::Backend;
use super::sealed::{Region, Request, Sealed};
use crate::{Decommit, Error, Protection, Result};

/// A backend over `std::alloc`: available everywhere, with weaker semantics (see the crate
/// documentation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Heap;

/// The nominal page size: the granule unit and minimum alignment.
const PAGE: usize = 4096;

impl Backend for Heap {
    const NAME: &'static str = "heap";
    const VIRTUAL: bool = false;
}

impl Sealed for Heap {
    #[inline]
    fn page_size() -> usize {
        PAGE
    }

    #[inline]
    fn allocation_granularity() -> usize {
        PAGE
    }

    fn reserve(request: &Request) -> Result<Region> {
        let layout =
            Layout::from_size_align(request.size, request.align).map_err(|_| Error::InvalidSize)?;
        // SAFETY: `layout` has a non-zero size (the reservation validated `size > 0`).
        let ptr = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(ptr).ok_or(Error::OutOfMemory)?;
        Ok(Region {
            raw: ptr,
            raw_len: request.size,
            raw_align: request.align,
            base: ptr,
            guard: 0,
            protected: false,
        })
    }

    unsafe fn release(region: &Region) {
        // SAFETY: `reserve` allocated `region.raw` with exactly this layout, which was valid.
        unsafe {
            dealloc(
                region.raw.as_ptr(),
                Layout::from_size_align_unchecked(region.raw_len, region.raw_align),
            );
        }
    }

    #[inline]
    unsafe fn commit(_ptr: NonNull<u8>, _len: usize) -> Result<()> {
        // Never protected, so never called; committing is bookkeeping.
        Ok(())
    }

    #[inline]
    unsafe fn decommit(
        ptr: NonNull<u8>,
        len: usize,
        policy: Decommit,
        _protected: bool,
    ) -> Result<()> {
        if policy == Decommit::Release {
            // SAFETY: the caller guarantees the range is inside the live allocation and
            // unreferenced.
            unsafe { ptr.as_ptr().write_bytes(0, len) };
        }
        Ok(())
    }

    #[inline]
    unsafe fn discard(ptr: NonNull<u8>, len: usize, _protected: bool) -> Result<()> {
        // SAFETY: as for `decommit`.
        unsafe { ptr.as_ptr().write_bytes(0, len) };
        Ok(())
    }

    #[inline]
    unsafe fn populate(_ptr: NonNull<u8>, _len: usize) -> Result<()> {
        Ok(())
    }

    #[inline]
    unsafe fn protect(_ptr: NonNull<u8>, _len: usize, _protection: Protection) -> Result<()> {
        Ok(())
    }
}
