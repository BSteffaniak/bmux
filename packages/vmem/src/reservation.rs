//! The reservation: a caller-owned range of address space with per-granule commit state.

use core::fmt;
use core::iter::FusedIterator;
use core::marker::PhantomData;
use core::ptr::NonNull;

use crate::backend::sealed::{Region, Request};
use crate::backend::{Backend, Native};
use crate::granules::Granules;
use crate::{Decommit, Error, Protection, ReservationOptions, Result};

/// A contiguous range of reserved address space, committed and decommitted in granules.
///
/// Ranges passed to [`commit`](Self::commit), [`decommit`](Self::decommit),
/// [`discard`](Self::discard), [`populate`](Self::populate) and [`protect`](Self::protect) are
/// byte offsets from [`base`](Self::base) and must be multiples of the
/// [`granule`](Self::granule). Each operation skips granules already in the wanted state and
/// makes one system call per remaining contiguous run, so batching a long range into one call
/// is always at least as cheap as granule-by-granule calls.
///
/// Memory reads zero the first time it is committed. After
/// [`Decommit::Release`] (the default) it reads zero again when recommitted; after
/// [`Decommit::Lazy`] it reads its old contents or zero. [`discard`](Self::discard) always
/// leaves zeros. These promises hold on every backend, so callers never zero memory
/// themselves when [`recommit_reads_zero`](Self::recommit_reads_zero) is true.
///
/// The reservation is released when dropped.
pub struct Reservation<B: Backend = Native> {
    region: Region,
    size: usize,
    /// `log2(granule)`.
    shift: u32,
    decommit: Decommit,
    committed: Granules,
    backend: PhantomData<B>,
}

// SAFETY: a reservation exclusively owns its mapping, like a `Vec<u8>` owns its buffer: no
// thread-affine state, no interior mutability (`&self` methods only read).
unsafe impl<B: Backend> Send for Reservation<B> {}
// SAFETY: as above; shared references only read the bookkeeping and hand out shared slices.
unsafe impl<B: Backend> Sync for Reservation<B> {}

impl Reservation {
    /// Reserve `size` bytes (rounded up to the page size) with the [`Native`] backend and
    /// default options.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidSize`] for a zero or overflowing size, [`Error::OutOfMemory`] when the
    /// address space is exhausted, or the system's error.
    pub fn new(size: usize) -> Result<Self> {
        Self::reserve(&ReservationOptions::new(size))
    }

    /// Reserve with the [`Native`] backend and `options`.
    ///
    /// # Errors
    ///
    /// As [`Reservation::reserve`].
    pub fn with_options(options: &ReservationOptions) -> Result<Self> {
        Self::reserve(options)
    }
}

impl<B: Backend> Reservation<B> {
    /// Reserve with backend `B` (for example `Reservation::<Heap>::reserve`) and `options`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidSize`] for a zero or overflowing size, [`Error::InvalidAlignment`],
    /// [`Error::InvalidGranule`], [`Error::OutOfMemory`] when the address space (or, for
    /// [`Heap`](crate::Heap), memory) is exhausted, or the system's error.
    pub fn reserve(options: &ReservationOptions) -> Result<Self> {
        let page = B::page_size();
        let granule = if options.granule == 0 {
            page
        } else {
            options.granule
        };
        if !granule.is_power_of_two() || granule < page {
            return Err(Error::InvalidGranule);
        }
        let align = if options.alignment == 0 {
            page
        } else {
            options.alignment
        };
        if !align.is_power_of_two() {
            return Err(Error::InvalidAlignment);
        }
        let size = options
            .size
            .checked_next_multiple_of(granule)
            .filter(|&size| size != 0 && isize::try_from(size).is_ok())
            .ok_or(Error::InvalidSize)?;
        let guard = options
            .guard
            .checked_next_multiple_of(page)
            .ok_or(Error::InvalidSize)?;
        let region = B::reserve(&Request {
            size,
            align: align.max(page),
            guard,
            protect_uncommitted: options.protect_uncommitted,
            huge_pages: options.huge_pages,
        })?;
        let shift = granule.trailing_zeros();
        Ok(Self {
            region,
            size,
            shift,
            decommit: options.decommit,
            committed: Granules::new(size >> shift),
            backend: PhantomData,
        })
    }

    /// The start of the usable range.
    #[inline]
    #[must_use]
    pub const fn base(&self) -> NonNull<u8> {
        self.region.base
    }

    /// The start of the usable range as a raw pointer.
    ///
    /// It may be read and written within committed granules, until they are decommitted and
    /// until the reservation is dropped. Mutating calls on the reservation do not invalidate it.
    #[inline]
    #[must_use]
    pub const fn as_ptr(&self) -> *mut u8 {
        self.region.base.as_ptr()
    }

    /// The usable size in bytes, a multiple of the granule.
    #[inline]
    #[must_use]
    pub const fn size(&self) -> usize {
        self.size
    }

    /// The unit of commit, in bytes.
    #[inline]
    #[must_use]
    pub const fn granule(&self) -> usize {
        1 << self.shift
    }

    /// The backend's page size in bytes.
    #[inline]
    #[must_use]
    pub fn page_size(&self) -> usize {
        B::page_size()
    }

    /// The never-accessible guard on each side of the usable range, in bytes (0 for
    /// [`Heap`](crate::Heap)).
    #[inline]
    #[must_use]
    pub const fn guard_size(&self) -> usize {
        self.region.guard
    }

    /// The number of committed bytes.
    #[inline]
    #[must_use]
    pub const fn committed_bytes(&self) -> usize {
        self.committed.count() << self.shift
    }

    /// Whether uncommitted memory faults on access.
    #[inline]
    #[must_use]
    pub const fn protects_uncommitted(&self) -> bool {
        self.region.protected
    }

    /// The decommit policy.
    #[inline]
    #[must_use]
    pub const fn decommit_policy(&self) -> Decommit {
        self.decommit
    }

    /// Whether memory reads zero when committed again after a decommit.
    #[inline]
    #[must_use]
    pub fn recommit_reads_zero(&self) -> bool {
        self.decommit == Decommit::Release
    }

    /// Validate a granule-aligned range and return its granule indices.
    #[inline]
    fn granules(&self, offset: usize, len: usize) -> Result<(usize, usize)> {
        if (offset | len) & (self.granule() - 1) != 0 {
            return Err(Error::Misaligned);
        }
        let end = offset.checked_add(len).ok_or(Error::OutOfRange)?;
        if end > self.size {
            return Err(Error::OutOfRange);
        }
        Ok((offset >> self.shift, end >> self.shift))
    }

    /// The address of granule `index` (`index <= granule count`).
    #[inline]
    fn at(&self, index: usize) -> NonNull<u8> {
        debug_assert!(index << self.shift <= self.size);
        // SAFETY: the offset is at most `size`, within (or one past) the usable range.
        unsafe { self.region.base.add(index << self.shift) }
    }

    /// Apply `op` to each run of granules in `[first, last)` whose state is `state`, then set
    /// them to `to`.
    #[inline]
    fn for_runs(
        &mut self,
        (first, last): (usize, usize),
        state: bool,
        to: bool,
        mut op: impl FnMut(NonNull<u8>, usize) -> Result<()>,
    ) -> Result<()> {
        let mut at = first;
        while let Some(run) = self.committed.next_run(at, last, state) {
            op(self.at(run.start), (run.end - run.start) << self.shift)?;
            self.committed.set(run.start, run.end, to);
            at = run.end;
        }
        Ok(())
    }

    /// Commit `[offset, offset + len)`: make it readable and writable. Granules already
    /// committed are left as they are, with no system call.
    ///
    /// # Errors
    ///
    /// [`Error::Misaligned`], [`Error::OutOfRange`], [`Error::OutOfMemory`] when the system
    /// cannot back it, or the system's error. Runs committed before a failure stay committed.
    #[inline]
    pub fn commit(&mut self, offset: usize, len: usize) -> Result<()> {
        let range = self.granules(offset, len)?;
        if self.region.protected {
            // SAFETY: each run lies within the usable range of our live region.
            self.for_runs(range, false, true, |ptr, len| unsafe {
                B::commit(ptr, len)
            })
        } else {
            // Unprotected memory is already accessible; committing is bookkeeping.
            self.committed.set(range.0, range.1, true);
            Ok(())
        }
    }

    /// Decommit `[offset, offset + len)` by the [decommit policy](Decommit), making it
    /// inaccessible (where uncommitted memory is protected). Granules not committed are left
    /// as they are, with no system call.
    ///
    /// Any raw pointer into the range must not be dereferenced afterwards.
    ///
    /// # Errors
    ///
    /// [`Error::Misaligned`], [`Error::OutOfRange`], or the system's error.
    #[inline]
    pub fn decommit(&mut self, offset: usize, len: usize) -> Result<()> {
        let range = self.granules(offset, len)?;
        let (policy, protected) = (self.decommit, self.region.protected);
        // SAFETY: each run is committed memory of our live region; `&mut self` rules out live
        // slices into it.
        self.for_runs(range, true, false, |ptr, len| unsafe {
            B::decommit(ptr, len, policy, protected)
        })
    }

    /// Zero the committed granules of `[offset, offset + len)` and return their memory to the
    /// system, keeping them committed (one `madvise` on Linux). Uncommitted granules are left
    /// as they are.
    ///
    /// # Errors
    ///
    /// [`Error::Misaligned`], [`Error::OutOfRange`], or the system's error.
    pub fn discard(&mut self, offset: usize, len: usize) -> Result<()> {
        let range = self.granules(offset, len)?;
        let protected = self.region.protected;
        // SAFETY: each run is committed memory of our live region, unreferenced (`&mut self`).
        self.for_runs(range, true, true, |ptr, len| unsafe {
            B::discard(ptr, len, protected)
        })
    }

    /// Fault the committed granules of `[offset, offset + len)` in now, so first touches do
    /// not fault (`MADV_POPULATE_WRITE` on Linux 5.14+, else one write per page).
    ///
    /// # Errors
    ///
    /// [`Error::Misaligned`], [`Error::OutOfRange`], [`Error::OutOfMemory`], or the system's
    /// error.
    pub fn populate(&mut self, offset: usize, len: usize) -> Result<()> {
        let range = self.granules(offset, len)?;
        // SAFETY: each run is committed, read-write memory of our live region (`protect`'s
        // contract requires read-write protection to be restored before such calls).
        self.for_runs(range, true, true, |ptr, len| unsafe {
            B::populate(ptr, len)
        })
    }

    /// Change the protection of the committed range `[offset, offset + len)`. A no-op for
    /// [`Heap`](crate::Heap).
    ///
    /// # Errors
    ///
    /// [`Error::Misaligned`], [`Error::OutOfRange`], [`Error::NotCommitted`] if any granule
    /// is not committed, or the system's error.
    ///
    /// # Safety
    ///
    /// While any part of the range is not [`Protection::ReadWrite`], the caller must not
    /// access it in ways the protection forbids: through [`slice`](Self::slice) or
    /// [`slice_mut`](Self::slice_mut), raw pointers, [`populate`](Self::populate), or
    /// [`discard`](Self::discard) of a read-only range (which may leave it writable). Decommit
    /// and commit restore the default protections.
    pub unsafe fn protect(
        &mut self,
        offset: usize,
        len: usize,
        protection: Protection,
    ) -> Result<()> {
        let (first, last) = self.granules(offset, len)?;
        if !self.committed.all(first, last, true) {
            return Err(Error::NotCommitted);
        }
        if first == last {
            return Ok(());
        }
        // SAFETY: committed memory of our live region; the caller upholds the contract.
        unsafe { B::protect(self.at(first), (last - first) << self.shift, protection) }
    }

    /// Whether every byte of `[offset, offset + len)` is committed (any alignment; false if
    /// the range leaves the reservation, true if empty and inside).
    #[inline]
    #[must_use]
    pub fn is_committed(&self, offset: usize, len: usize) -> bool {
        let Some(end) = offset.checked_add(len) else {
            return false;
        };
        if end > self.size {
            return false;
        }
        if len == 0 {
            return true;
        }
        self.committed
            .all(offset >> self.shift, ((end - 1) >> self.shift) + 1, true)
    }

    /// The bytes `[offset, offset + len)` if every one is committed.
    #[inline]
    #[must_use]
    pub fn slice(&self, offset: usize, len: usize) -> Option<&[u8]> {
        if !self.is_committed(offset, len) {
            return None;
        }
        // SAFETY: the range is committed (readable, per `protect`'s contract), inside the
        // reservation, and stays so while `self` is borrowed: decommit needs `&mut self`.
        Some(unsafe { core::slice::from_raw_parts(self.as_ptr().add(offset), len) })
    }

    /// The bytes `[offset, offset + len)`, mutably, if every one is committed.
    #[inline]
    #[must_use]
    pub fn slice_mut(&mut self, offset: usize, len: usize) -> Option<&mut [u8]> {
        if !self.is_committed(offset, len) {
            return None;
        }
        // SAFETY: as in `slice`, and `&mut self` makes the borrow exclusive.
        Some(unsafe { core::slice::from_raw_parts_mut(self.as_ptr().add(offset), len) })
    }

    /// The committed runs, in order, as `(offset, len)` byte ranges.
    #[must_use]
    pub const fn committed_runs(&self) -> CommittedRuns<'_> {
        CommittedRuns {
            granules: &self.committed,
            at: 0,
            end: self.size >> self.shift,
            shift: self.shift,
        }
    }
}

impl<B: Backend> Drop for Reservation<B> {
    fn drop(&mut self) {
        // SAFETY: the region came from `B::reserve` and is released exactly once, here; no
        // borrow of its memory can outlive `self`.
        unsafe { B::release(&self.region) };
    }
}

impl<B: Backend> fmt::Debug for Reservation<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reservation")
            .field("backend", &B::NAME)
            .field("base", &self.region.base)
            .field("size", &self.size)
            .field("granule", &self.granule())
            .field("committed_bytes", &self.committed_bytes())
            .field("protects_uncommitted", &self.region.protected)
            .field("decommit", &self.decommit)
            .finish_non_exhaustive()
    }
}

/// The committed runs of a [`Reservation`], as `(offset, len)` byte ranges.
#[derive(Clone, Debug)]
pub struct CommittedRuns<'a> {
    granules: &'a Granules,
    at: usize,
    end: usize,
    shift: u32,
}

impl Iterator for CommittedRuns<'_> {
    type Item = (usize, usize);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let run = self.granules.next_run(self.at, self.end, true)?;
        self.at = run.end;
        Some((run.start << self.shift, (run.end - run.start) << self.shift))
    }
}

impl FusedIterator for CommittedRuns<'_> {}
