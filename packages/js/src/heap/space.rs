//! Cell space: variable-size cells in segregated size classes over 256 KiB regions.
//!
//! Every cell starts with an 8-byte [`Header`] (a 4-byte kind word, later the shape, and a
//! 4-byte flags word holding the mark bit, or the next free cell while the cell is free),
//! followed by its payload. A region holds cells of one size class, laid out back to back from
//! byte 8; a cell larger than the largest class gets a region of its own. Allocation pops the
//! class's free list (threaded through free cells' headers, so it costs no memory) and
//! otherwise bumps through the class's current region.
//!
//! A [`Gc`] is a 32-bit cell address: the region index in the top 17 bits and the cell's
//! 8-byte granule within the region in the low 15 (granule 0 is never a cell, so no handle is
//! zero). That addresses 2^17 regions of 256 KiB, 32 GiB in all, through one table lookup, and
//! needs no address-space reservation from the operating system.
//!
//! # Safety invariants
//!
//! This module is the only place that touches cell memory. It upholds:
//!
//! 1. A region's memory is one live allocation from the global allocator of `region.bytes`
//!    bytes, aligned to 8, while `region.base` is `Some`.
//! 2. Every cell boundary of a region (byte `8 + i * cell_bytes` for `i` below the bump count)
//!    holds an initialized [`Header`]; its kind says whether an initialized payload of that
//!    type follows ([`KIND_OBJECT`], [`KIND_ENV`]) or the cell is free ([`KIND_FREE`]).
//! 3. A region index keeps its size class for the life of the space (an emptied region is
//!    released and later refilled only by the same class, and single-cell regions only ever hold
//!    one cell at byte 8). So any handle this space ever returned, even one an engine bug kept
//!    past its cell's death, still points at a cell boundary or past the region's bump count or
//!    into a released region, all of which [`Space::header`] detects: a stale handle can read a
//!    free or reused cell, never the middle of one.
//! 4. Payload references are created only from `&self` (shared) or `&mut self` (exclusive), so
//!    Rust's borrow rules on the space carry over to the cells.

use std::alloc::Layout;
use std::ptr::NonNull;

use crate::heap::Env;
use crate::object::Object;
use crate::value::Gc;

/// Bytes in an ordinary region.
pub const REGION_BYTES: usize = 256 << 10;
const GRANULE: usize = 8;
const GRANULE_BITS: u32 = 15;
const GRANULE_MASK: u32 = (1 << GRANULE_BITS) - 1;
const MAX_REGIONS: usize = 1 << (32 - GRANULE_BITS);
/// Byte offset of a region's first cell (granule 0 is never a cell).
const FIRST_CELL: usize = GRANULE;

/// The kind word of a free cell.
pub const KIND_FREE: u32 = 0;
/// The kind word of an object cell.
pub const KIND_OBJECT: u32 = 1;
/// The kind word of an environment cell.
pub const KIND_ENV: u32 = 2;

const MARK: u32 = 1;

/// A cell header.
#[repr(C)]
struct Header {
    /// [`KIND_FREE`], [`KIND_OBJECT`] or [`KIND_ENV`].
    kind: u32,
    /// Bit 0: marked (live cells); the next free cell's raw handle (free cells, 0 ends).
    flags: u32,
}

const HEADER: usize = std::mem::size_of::<Header>();

/// Cell sizes in bytes (header included), one per size class: steps of 8 to 64, then four
/// steps per doubling up to 2 KiB. Larger cells get a region of their own.
const CLASSES: [u32; 27] = [
    16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 640, 768,
    896, 1024, 1280, 1536, 1792, 2048,
];
const LARGE: u8 = u8::MAX;
const MAX_CLASS_BYTES: usize = 2048;

/// The class index of every granule count up to the largest class.
const CLASS_OF_GRANULES: [u8; MAX_CLASS_BYTES / GRANULE + 1] = {
    let mut table = [0_u8; MAX_CLASS_BYTES / GRANULE + 1];
    let mut granules = 0;
    while granules < table.len() {
        let bytes = granules * GRANULE;
        let mut class = 0;
        while (CLASSES[class] as usize) < bytes {
            class += 1;
        }
        #[allow(clippy::cast_possible_truncation)] // 27 classes.
        {
            table[granules] = class as u8;
        }
        granules += 1;
    }
    table
};

struct Region {
    /// The memory, while the region is in use.
    base: Option<NonNull<u8>>,
    /// Size of the memory in bytes.
    bytes: usize,
    /// The size class, or [`LARGE`] for a single-cell region.
    class: u8,
    /// Bytes per cell.
    cell_bytes: u32,
    /// Byte offset past the last cell handed out since the region was (re)filled.
    bump: u32,
    /// Live cells after the last sweep plus cells allocated since.
    live: u32,
}

/// Which payload a live cell holds.
pub enum CellMut<'a> {
    /// An object.
    Object(&'a mut Object),
    /// An environment.
    Env(&'a mut Env),
}

/// The cell space.
pub struct Space {
    regions: Vec<Region>,
    /// Free-list head per class (a raw handle, 0 for none).
    free: [u32; CLASSES.len()],
    /// The region each class bumps through.
    bump_region: [Option<u32>; CLASSES.len()],
    /// Released region indexes per class, for reuse by that class only (invariant 3).
    released: [Vec<u32>; CLASSES.len()],
    /// Released single-cell region indexes.
    released_large: Vec<u32>,
    live: usize,
    committed: usize,
}

/// The cell size for a payload of type `T`.
const fn cell_bytes_of<T>() -> usize {
    assert!(
        std::mem::align_of::<T>() <= GRANULE,
        "cell payloads are 8-byte aligned"
    );
    (HEADER + std::mem::size_of::<T>()).div_ceil(GRANULE) * GRANULE
}

impl Space {
    /// An empty space.
    pub const fn new() -> Self {
        Self {
            regions: Vec::new(),
            free: [0; CLASSES.len()],
            bump_region: [None; CLASSES.len()],
            released: [const { Vec::new() }; CLASSES.len()],
            released_large: Vec::new(),
            live: 0,
            committed: 0,
        }
    }

    /// Live cells.
    pub const fn live_cells(&self) -> usize {
        self.live
    }

    /// Bytes of region memory held.
    pub const fn committed_bytes(&self) -> usize {
        self.committed
    }

    /// Allocates an object cell.
    pub fn alloc_object(&mut self, o: Object) -> Gc {
        self.alloc(KIND_OBJECT, o)
    }

    /// Allocates an environment cell.
    pub fn alloc_env(&mut self, e: Env) -> Gc {
        self.alloc(KIND_ENV, e)
    }

    fn alloc<T>(&mut self, kind: u32, value: T) -> Gc {
        let bytes = const { cell_bytes_of::<T>() };
        let (g, header) = self.alloc_cell(bytes);
        // SAFETY: `alloc_cell` returned an exclusive, in-bounds cell of at least `bytes` bytes
        // at an 8-aligned address (invariants 1 and 2); `T` fits after the header and is at
        // most 8-aligned (`cell_bytes_of`). Writing the payload, then the header kind, keeps
        // invariant 2.
        unsafe {
            header
                .as_ptr()
                .cast::<u8>()
                .add(HEADER)
                .cast::<T>()
                .write(value);
            header.as_ptr().write(Header { kind, flags: 0 });
        }
        g
    }

    /// Reserves a cell of `bytes` bytes (its header still says free).
    fn alloc_cell(&mut self, bytes: usize) -> (Gc, NonNull<Header>) {
        self.live += 1;
        if bytes > MAX_CLASS_BYTES {
            return self.alloc_large(bytes);
        }
        let class = CLASS_OF_GRANULES[bytes / GRANULE] as usize;
        let head = self.free[class];
        if head != 0 {
            let g = Gc::from_raw(head);
            let header = self.header(g).expect("free-list cells are in live regions");
            // SAFETY: free-list cells are cell boundaries of live regions with initialized
            // headers (invariant 2).
            self.free[class] = unsafe { header.as_ref().flags };
            self.region_of(g).live += 1;
            return (g, header);
        }
        let cell_bytes = CLASSES[class];
        let index = match self.bump_region[class] {
            Some(r)
                if self.regions[r as usize].bump as usize + cell_bytes as usize <= REGION_BYTES =>
            {
                r
            }
            _ => {
                let r = self.new_region(
                    u8::try_from(class).unwrap_or(LARGE),
                    REGION_BYTES,
                    cell_bytes,
                );
                self.bump_region[class] = Some(r);
                r
            }
        };
        let region = &mut self.regions[index as usize];
        let offset = region.bump as usize;
        region.bump += cell_bytes;
        region.live += 1;
        let base = region.base.expect("bump regions are live");
        // SAFETY: `offset + cell_bytes <= region.bytes` (checked above), so the cell lies in
        // the region's allocation (invariant 1).
        let header = unsafe { base.add(offset) }.cast::<Header>();
        // SAFETY: as above; initializing the new cell's header as free keeps invariant 2 until
        // the caller writes the payload.
        unsafe {
            header.as_ptr().write(Header {
                kind: KIND_FREE,
                flags: 0,
            });
        }
        (Self::handle(index, offset), header)
    }

    fn alloc_large(&mut self, bytes: usize) -> (Gc, NonNull<Header>) {
        let total = FIRST_CELL + bytes;
        let cell_bytes = u32::try_from(bytes).expect("cell under 4 GiB");
        let index = if let Some(r) = self.released_large.pop() {
            self.fill_region(r, total, cell_bytes);
            r
        } else {
            self.new_region(LARGE, total, cell_bytes)
        };
        let region = &mut self.regions[index as usize];
        region.bump = u32::try_from(total).expect("cell under 4 GiB");
        region.live = 1;
        let base = region.base.expect("just filled");
        // SAFETY: the region holds `total` bytes, so its one cell at `FIRST_CELL` is in bounds.
        let header = unsafe { base.add(FIRST_CELL) }.cast::<Header>();
        // SAFETY: as above (invariant 2 until the caller writes the payload).
        unsafe {
            header.as_ptr().write(Header {
                kind: KIND_FREE,
                flags: 0,
            });
        }
        (Self::handle(index, FIRST_CELL), header)
    }

    /// A region for `class` (reusing a released index of that class).
    fn new_region(&mut self, class: u8, bytes: usize, cell_bytes: u32) -> u32 {
        if class != LARGE
            && let Some(r) = self.released[class as usize].pop()
        {
            self.fill_region(r, bytes, cell_bytes);
            return r;
        }
        let index = self.regions.len();
        assert!(
            index < MAX_REGIONS,
            "JavaScript heap address space exhausted"
        );
        self.regions.push(Region {
            base: None,
            bytes: 0,
            class,
            cell_bytes,
            bump: 0,
            live: 0,
        });
        #[allow(clippy::cast_possible_truncation)] // Below MAX_REGIONS.
        let index = index as u32;
        self.fill_region(index, bytes, cell_bytes);
        index
    }

    fn fill_region(&mut self, index: u32, bytes: usize, cell_bytes: u32) {
        let layout = Layout::from_size_align(bytes, GRANULE).expect("region layout");
        // SAFETY: `layout` has a non-zero size.
        let base = NonNull::new(unsafe { std::alloc::alloc(layout) })
            .unwrap_or_else(|| std::alloc::handle_alloc_error(layout));
        let region = &mut self.regions[index as usize];
        debug_assert!(region.base.is_none());
        region.base = Some(base);
        region.bytes = bytes;
        region.cell_bytes = cell_bytes;
        region.bump = u32::try_from(FIRST_CELL).unwrap_or(8);
        region.live = 0;
        self.committed += bytes;
    }

    fn release_region(&mut self, index: u32) {
        let region = &mut self.regions[index as usize];
        if let Some(base) = region.base.take() {
            let layout = Layout::from_size_align(region.bytes, GRANULE).expect("region layout");
            // SAFETY: `base` came from `alloc` with this layout (invariant 1) and is no longer
            // reachable from the region.
            unsafe { std::alloc::dealloc(base.as_ptr(), layout) };
            self.committed -= region.bytes;
        }
        region.bump = 0;
        region.live = 0;
        if region.class == LARGE {
            self.released_large.push(index);
        } else {
            self.released[region.class as usize].push(index);
        }
    }

    const fn handle(region: u32, offset: usize) -> Gc {
        #[allow(clippy::cast_possible_truncation)] // Offsets are below 2^18 in class regions.
        let granule = (offset / GRANULE) as u32;
        Gc::from_raw(region << GRANULE_BITS | granule)
    }

    fn region_of(&mut self, g: Gc) -> &mut Region {
        &mut self.regions[(g.raw() >> GRANULE_BITS) as usize]
    }

    /// The header of the cell `g` names, if `g` names a cell boundary of a live region
    /// (invariant 3 makes every in-bounds handle a boundary).
    #[inline]
    fn header(&self, g: Gc) -> Option<NonNull<Header>> {
        let raw = g.raw();
        let region = self.regions.get((raw >> GRANULE_BITS) as usize)?;
        let base = region.base?;
        let offset = (raw & GRANULE_MASK) as usize * GRANULE;
        if offset < FIRST_CELL || offset + region.cell_bytes as usize > region.bump as usize {
            return None;
        }
        // SAFETY: `offset + cell_bytes <= bump <= bytes`, inside the allocation (invariant 1).
        Some(unsafe { base.add(offset) }.cast())
    }

    #[inline]
    fn payload<T>(&self, g: Gc, kind: u32) -> Option<NonNull<T>> {
        let header = self.header(g)?;
        // SAFETY: `header` is a cell boundary of a live region, whose header is initialized
        // (invariants 2 and 3).
        if unsafe { header.as_ref().kind } != kind {
            return None;
        }
        // SAFETY: a cell of this kind holds an initialized `T` right after its header.
        Some(unsafe { header.cast::<u8>().add(HEADER) }.cast())
    }

    /// The object `g` names.
    #[inline]
    pub fn object(&self, g: Gc) -> Option<&Object> {
        // SAFETY: an initialized `Object` (`payload`); the shared borrow of `self` covers it
        // (invariant 4).
        self.payload::<Object>(g, KIND_OBJECT)
            .map(|p| unsafe { p.as_ref() })
    }

    /// The object `g` names, mutably.
    #[inline]
    #[allow(clippy::needless_pass_by_ref_mut)] // The exclusive borrow is what makes `&mut` sound.
    pub fn object_mut(&mut self, g: Gc) -> Option<&mut Object> {
        // SAFETY: an initialized `Object` (`payload`); the exclusive borrow of `self` makes this
        // the only reference into the space (invariant 4).
        self.payload::<Object>(g, KIND_OBJECT)
            .map(|mut p| unsafe { p.as_mut() })
    }

    /// The environment `g` names.
    #[inline]
    pub fn env(&self, g: Gc) -> Option<&Env> {
        // SAFETY: as for `object`.
        self.payload::<Env>(g, KIND_ENV)
            .map(|p| unsafe { p.as_ref() })
    }

    /// The environment `g` names, mutably.
    #[inline]
    #[allow(clippy::needless_pass_by_ref_mut)] // The exclusive borrow is what makes `&mut` sound.
    pub fn env_mut(&mut self, g: Gc) -> Option<&mut Env> {
        // SAFETY: as for `object_mut`.
        self.payload::<Env>(g, KIND_ENV)
            .map(|mut p| unsafe { p.as_mut() })
    }

    /// Whether `g` names a live cell that is marked.
    #[inline]
    pub fn is_marked(&self, g: Gc) -> bool {
        // SAFETY: an initialized header (invariants 2 and 3).
        self.header(g).is_some_and(|h| unsafe {
            h.as_ref().kind != KIND_FREE && h.as_ref().flags & MARK != 0
        })
    }

    /// Marks the live cell `g` names; returns whether it was not marked before.
    #[inline]
    #[allow(clippy::needless_pass_by_ref_mut)] // Writes cell memory: needs the exclusive borrow.
    pub fn mark(&mut self, g: Gc) -> bool {
        let Some(mut header) = self.header(g) else {
            return false;
        };
        // SAFETY: an initialized header (invariants 2 and 3); `&mut self` is exclusive.
        let header = unsafe { header.as_mut() };
        if header.kind == KIND_FREE || header.flags & MARK != 0 {
            return false;
        }
        header.flags |= MARK;
        true
    }

    /// Every live cell's handle and kind, region by region.
    fn live_handles(&self) -> impl Iterator<Item = (Gc, NonNull<Header>)> + '_ {
        self.regions.iter().enumerate().flat_map(|(index, region)| {
            let cells = match region.base {
                Some(_) if region.bump as usize > FIRST_CELL => {
                    (region.bump as usize - FIRST_CELL) / region.cell_bytes as usize
                }
                _ => 0,
            };
            #[allow(clippy::cast_possible_truncation)] // Below MAX_REGIONS.
            let index = index as u32;
            (0..cells).filter_map(move |i| {
                let offset = FIRST_CELL + i * region.cell_bytes as usize;
                let base = region.base?;
                // SAFETY: a cell boundary below the bump offset (invariants 1 and 2).
                let header = unsafe { base.add(offset) }.cast::<Header>();
                // SAFETY: as above.
                (unsafe { header.as_ref().kind } != KIND_FREE)
                    .then(|| (Self::handle(index, offset), header))
            })
        })
    }

    /// Every live object with its handle.
    pub fn objects(&self) -> impl Iterator<Item = (Gc, &Object)> + '_ {
        self.live_handles().filter_map(|(g, header)| {
            // SAFETY: live headers are initialized; an object cell's payload is an `Object`
            // borrowed for as long as `self` (invariants 2 and 4).
            unsafe {
                (header.as_ref().kind == KIND_OBJECT)
                    .then(|| header.cast::<u8>().add(HEADER).cast::<Object>().as_ref())
                    .map(|o| (g, o))
            }
        })
    }

    /// Sweeps: unmarked cells are dropped and freed, marked cells are unmarked and passed to
    /// `survivor`, whose results are summed. Regions left empty are released (one per class is
    /// kept for allocation). Returns (freed cells, survivor sum).
    pub fn sweep(&mut self, mut survivor: impl FnMut(CellMut<'_>) -> usize) -> (usize, usize) {
        self.free = [0; CLASSES.len()];
        let mut freed = 0;
        let mut kept = 0;
        for index in 0..self.regions.len() {
            let region = &self.regions[index];
            let Some(base) = region.base else { continue };
            let cell_bytes = region.cell_bytes as usize;
            let cells = (region.bump as usize).saturating_sub(FIRST_CELL) / cell_bytes;
            let class = region.class;
            let mut live = 0_u32;
            // The region's free cells, threaded as a chain to splice into the class list.
            let (mut head, mut tail) = (0_u32, None::<NonNull<Header>>);
            #[allow(clippy::cast_possible_truncation)] // Below MAX_REGIONS.
            let region_index = index as u32;
            for i in 0..cells {
                let offset = FIRST_CELL + i * cell_bytes;
                // SAFETY: a cell boundary below the bump offset (invariants 1 and 2).
                let mut header = unsafe { base.add(offset) }.cast::<Header>();
                // SAFETY: as above; no reference into the space is alive (`&mut self`).
                let h = unsafe { header.as_mut() };
                if h.kind != KIND_FREE && h.flags & MARK != 0 {
                    h.flags &= !MARK;
                    live += 1;
                    // SAFETY: a live cell of this kind holds an initialized payload; the
                    // reference ends before the next cell is visited.
                    let payload = unsafe { header.cast::<u8>().add(HEADER) };
                    kept += survivor(match h.kind {
                        KIND_OBJECT => CellMut::Object(unsafe { payload.cast().as_mut() }),
                        _ => CellMut::Env(unsafe { payload.cast().as_mut() }),
                    });
                    continue;
                }
                if h.kind != KIND_FREE {
                    let kind = h.kind;
                    h.kind = KIND_FREE;
                    freed += 1;
                    // SAFETY: the cell held an initialized payload of `kind`, now marked free
                    // in its header, so it is dropped exactly once.
                    unsafe {
                        let payload = header.cast::<u8>().add(HEADER);
                        match kind {
                            KIND_OBJECT => payload.cast::<Object>().drop_in_place(),
                            _ => payload.cast::<Env>().drop_in_place(),
                        }
                    }
                }
                // Thread the free cell onto the region's chain.
                // SAFETY: as above.
                unsafe { header.as_mut().flags = head };
                head = Self::handle(region_index, offset).raw();
                if tail.is_none() {
                    tail = Some(header);
                }
            }
            self.regions[index].live = live;
            if live == 0 {
                if class != LARGE
                    && self.bump_region[class as usize].is_none_or(|r| r == region_index)
                {
                    // Keep one empty region per class to allocate from.
                    self.regions[index].bump = u32::try_from(FIRST_CELL).unwrap_or(8);
                    self.bump_region[class as usize] = Some(region_index);
                } else {
                    if self.bump_region.get(class as usize) == Some(&Some(region_index)) {
                        self.bump_region[class as usize] = None;
                    }
                    self.release_region(region_index);
                }
                continue;
            }
            if let Some(mut tail) = tail {
                // SAFETY: `tail` is a free cell boundary of this live region.
                unsafe { tail.as_mut().flags = self.free[class as usize] };
                self.free[class as usize] = head;
            }
        }
        self.live = self.regions.iter().map(|r| r.live as usize).sum();
        (freed, kept)
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        let mut live = Vec::new();
        live.extend(self.live_handles().map(|(_, h)| h));
        for header in live {
            // SAFETY: each live cell's payload is initialized and dropped exactly once here,
            // before its region is freed below.
            unsafe {
                let kind = header.as_ref().kind;
                let payload = header.cast::<u8>().add(HEADER);
                match kind {
                    KIND_OBJECT => payload.cast::<Object>().drop_in_place(),
                    _ => payload.cast::<Env>().drop_in_place(),
                }
            }
        }
        for index in 0..self.regions.len() {
            #[allow(clippy::cast_possible_truncation)] // Below MAX_REGIONS.
            self.release_region(index as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Safe-wrapper tests, small enough for Miri (`cargo miri test -p bmux_js heap::space`).

    use super::{CLASS_OF_GRANULES, CLASSES, CellMut, GRANULE, Space};
    use crate::heap::Env;
    use crate::object::{Object, ObjectKind};

    fn env(n: usize) -> Env {
        Env {
            slots: vec![crate::value::Val::number(1.0); n],
            parent: None,
            names: None,
            with_object: None,
            extra_vars: None,
            consts: None,
            var_scope: false,
            module: None,
        }
    }

    #[test]
    fn classes_cover_every_size() {
        for (granules, class) in CLASS_OF_GRANULES.iter().enumerate() {
            let bytes = granules * GRANULE;
            let size = CLASSES[*class as usize] as usize;
            assert!(size >= bytes);
            if *class > 0 {
                assert!((CLASSES[*class as usize - 1] as usize) < bytes);
            }
        }
    }

    #[test]
    fn alloc_read_write_and_kinds() {
        let mut space = Space::new();
        let o = space.alloc_object(Object::new(None, ObjectKind::Ordinary));
        let e = space.alloc_env(env(3));
        assert!(space.object(o).is_some());
        assert!(space.env(o).is_none(), "kind is checked");
        assert!(space.object(e).is_none());
        space
            .env_mut(e)
            .unwrap()
            .slots
            .push(crate::value::Val::TRUE);
        assert_eq!(space.env(e).unwrap().slots.len(), 4);
        space.object_mut(o).unwrap().set_extensible(false);
        assert!(!space.object(o).unwrap().extensible());
        assert_eq!(space.live_cells(), 2);
        assert_ne!(o, e);
    }

    #[test]
    fn sweep_frees_unmarked_and_reuses_cells() {
        let mut space = Space::new();
        let keep = space.alloc_env(env(1));
        let lose: Vec<_> = (0..10).map(|_| space.alloc_env(env(2))).collect();
        assert!(space.mark(keep));
        assert!(!space.mark(keep), "already marked");
        let mut survivors = 0;
        let (freed, kept) = space.sweep(|cell| {
            survivors += 1;
            match cell {
                CellMut::Env(e) => e.slots.len(),
                CellMut::Object(_) => 0,
            }
        });
        assert_eq!((freed, kept, survivors), (10, 1, 1));
        assert_eq!(space.live_cells(), 1);
        assert!(!space.is_marked(keep), "sweep unmarks");
        for g in &lose {
            assert!(space.env(*g).is_none(), "freed cells read as free");
            assert!(!space.mark(*g));
        }
        let again = space.alloc_env(env(4));
        assert!(lose.contains(&again), "a freed cell is reused");
        assert_eq!(space.env(again).unwrap().slots.len(), 4);
    }

    #[test]
    fn empty_regions_are_released() {
        let mut space = Space::new();
        let cells: Vec<_> = (0..5000).map(|_| space.alloc_env(env(0))).collect();
        let committed = space.committed_bytes();
        assert!(committed > super::REGION_BYTES, "several regions");
        let _ = space.sweep(|_| 0);
        assert!(space.committed_bytes() < committed);
        assert_eq!(space.live_cells(), 0);
        for g in cells {
            assert!(space.env(g).is_none(), "released regions read as free");
        }
        let g = space.alloc_env(env(1));
        assert!(space.env(g).is_some());
    }

    #[test]
    fn cells_stay_small() {
        // An object cell is the 8-byte header plus an 80-byte object; growing it costs every
        // object on every page.
        assert_eq!(super::cell_bytes_of::<Object>(), 88);
        assert!(super::cell_bytes_of::<Env>() <= 88);
    }

    #[test]
    fn objects_iterates_live_objects() {
        let mut space = Space::new();
        let a = space.alloc_object(Object::new(None, ObjectKind::Ordinary));
        let _e = space.alloc_env(env(0));
        let b = space.alloc_object(Object::new(None, ObjectKind::Ordinary));
        let seen: Vec<_> = space.objects().map(|(g, _)| g).collect();
        assert_eq!(seen, vec![a, b]);
    }
}
