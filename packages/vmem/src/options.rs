//! Reservation options and policies.

/// What [`Reservation::decommit`](crate::Reservation::decommit) does with the memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Decommit {
    /// Return the memory to the system now. A later commit reads zero on every backend.
    ///
    /// Linux: `madvise(MADV_DONTNEED)`; other Unix: a fresh `mmap(MAP_FIXED)` over the range;
    /// Windows: `VirtualFree(MEM_DECOMMIT)`; [`Heap`](crate::Heap): the range is zeroed.
    #[default]
    Release,
    /// Let the system reclaim the memory when it needs to (`MADV_FREE`), which is cheaper when
    /// the range is committed again soon. A later commit reads either the old contents or
    /// zero, so the caller must initialize recommitted memory itself.
    ///
    /// Linux before 4.5 falls back to `MADV_DONTNEED`; Windows decommits as with `Release`;
    /// [`Heap`](crate::Heap) does nothing.
    Lazy,
}

/// Access protection for [`Reservation::protect`](crate::Reservation::protect).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Protection {
    /// Any access faults.
    None,
    /// Reads only.
    ReadOnly,
    /// Reads and writes (the protection of committed memory).
    ReadWrite,
}

/// How to create a [`Reservation`](crate::Reservation).
///
/// Defaults: page-size alignment and granule, no guard pages, [`Decommit::Release`],
/// uncommitted memory protected, no huge pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReservationOptions {
    pub(crate) size: usize,
    pub(crate) alignment: usize,
    pub(crate) granule: usize,
    pub(crate) guard: usize,
    pub(crate) decommit: Decommit,
    pub(crate) protect_uncommitted: bool,
    pub(crate) huge_pages: bool,
}

impl ReservationOptions {
    /// Options for a reservation of `size` bytes (rounded up to the granule).
    #[must_use]
    pub const fn new(size: usize) -> Self {
        Self {
            size,
            alignment: 0,
            granule: 0,
            guard: 0,
            decommit: Decommit::Release,
            protect_uncommitted: true,
            huge_pages: false,
        }
    }

    /// Align the start of the usable range to `alignment` bytes (a power of two). Alignments
    /// beyond the allocation granularity over-reserve and trim (Unix) or over-reserve (Windows,
    /// costing `alignment` bytes of address space and no memory).
    #[must_use]
    pub const fn alignment(mut self, alignment: usize) -> Self {
        self.alignment = alignment;
        self
    }

    /// The unit of commit and decommit, and of committed-state tracking: a power of two at
    /// least the page size (the default). Coarser granules mean a smaller state bitset (one
    /// bit per granule) and fewer, larger system calls.
    #[must_use]
    pub const fn granule(mut self, granule: usize) -> Self {
        self.granule = granule;
        self
    }

    /// Reserve `guard` bytes (rounded up to the page size) of never-accessible address space
    /// before and after the usable range, so overruns fault. Address space only; ignored by
    /// [`Heap`](crate::Heap).
    #[must_use]
    pub const fn guard_size(mut self, guard: usize) -> Self {
        self.guard = guard;
        self
    }

    /// What decommit does with the memory.
    #[must_use]
    pub const fn decommit(mut self, decommit: Decommit) -> Self {
        self.decommit = decommit;
        self
    }

    /// Whether uncommitted memory faults on access (the default). Turning it off (Unix only;
    /// Windows always protects, since it charges commit) maps the whole range readable and
    /// writable up front without charging memory, so commit is pure bookkeeping and decommit
    /// one `madvise`, and the mapping never splits. Accessing uncommitted memory is then a
    /// silent logic error instead of a fault. If the system refuses (strict overcommit
    /// accounting), the reservation falls back to protecting;
    /// [`Reservation::protects_uncommitted`](crate::Reservation::protects_uncommitted) tells.
    #[must_use]
    pub const fn protect_uncommitted(mut self, protect: bool) -> Self {
        self.protect_uncommitted = protect;
        self
    }

    /// Ask for transparent huge pages (Linux `MADV_HUGEPAGE`); a hint, ignored elsewhere.
    /// Align the reservation to 2 MiB to benefit fully. Windows large pages need privileges
    /// and must be committed at reservation, so they are not used.
    #[must_use]
    pub const fn huge_pages(mut self, huge_pages: bool) -> Self {
        self.huge_pages = huge_pages;
        self
    }
}
