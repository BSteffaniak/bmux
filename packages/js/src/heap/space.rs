//! Cell space: variable-size cells in segregated size classes over 256 KiB regions of one
//! virtual-memory cage.
//!
//! The space reserves one contiguous range of address space (a [`Reservation`], 32 GiB on
//! 64-bit systems) and commits 256 KiB regions of it as the heap grows. A [`Gc`] is the cell's
//! offset from the cage base in 8-byte units, so a dereference is `base + gc * 8`: no table
//! lookup, no bounds check.
//!
//! Every cell starts with an 8-byte [`Header`] (a 4-byte kind word, later the shape, and a
//! 4-byte flags word holding the mark bit, or the next free cell while the cell is free),
//! followed by its payload. A region holds cells of one size class back to back from byte 8; a
//! cell larger than the largest class gets a span of whole regions of its own. Allocation pops
//! the class's free list (threaded through free cells' headers) and otherwise bumps through the
//! class's current region; new regions come from a pool of empty committed regions of the
//! class, then from decommitted regions of the class, then from the never-used frontier.
//!
//! After a sweep, regions left empty join their class's committed pool; the space decommits
//! only the pooled memory beyond a retention budget, returning it to the system at once
//! (`Decommit::Release`: memory freed lazily with `MADV_FREE` stays in the resident set until
//! the kernel needs it, which made freed garbage count against the process's peak).
//!
//! # Safety invariants
//!
//! This module is the only place that touches cell memory. It upholds:
//!
//! 1. Every cell this space ever handed out starts at a *cell boundary*: byte
//!    `8 + i * cell_bytes` of a region of that size class, or byte 8 of a large span's first
//!    region. A region keeps its size class for the life of the space and a large span's first
//!    region stays a span start (a freed span is reused only by a cell that fits it), so every
//!    handle ever returned keeps naming a cell boundary, even one an engine bug kept past its
//!    cell's death.
//! 2. A cell boundary of a committed region below its bump offset holds an initialized
//!    [`Header`]; its kind says whether an initialized payload of that type follows
//!    ([`KIND_OBJECT`], [`KIND_ENV`], [`KIND_STR16`], [`KIND_STR8`], [`KIND_ROPE`], [`KIND_BIGINT`]) or the
//!    cell is free ([`KIND_FREE`]). A region is
//!    decommitted only when every cell in it is free, and decommitted memory reads zeros (a
//!    free header) or, under a lazy policy, its old contents (free headers too), so a boundary
//!    in a decommitted region never reads as live.
//! 3. Unless the cage protects uncommitted memory, the whole cage is mapped readable and
//!    writable, so reading any boundary is defined; with protection, touching an uncommitted
//!    region faults (a crash, never undefined behavior), which is the point of that mode for
//!    debug and GC-stress runs.
//! 4. Payload references are created only from `&self` (shared) or `&mut self` (exclusive), so
//!    Rust's borrow rules on the space carry over to the cells; the cage memory is never
//!    accessed through references to the reservation, only through raw pointers from its base.
//!    Allocation takes `&self` (the allocator's bookkeeping sits in a `RefCell`, so a rope can
//!    be flattened while other cells are borrowed): it only writes free cells, which no
//!    reference points into, and never moves or rewrites a live cell. The parts of a live cell
//!    that change through `&self` (a rope's links, a string's cached hash) are `Cell`s.

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;

use bmux_vmem::{Backend, Decommit, Native, Reservation, ReservationOptions};

use crate::bigint::BigInt;
use crate::heap::Env;
use crate::object::Object;
use crate::value::{Gc, Val};

/// Bytes in a region (the cage's commit granule).
pub const REGION_BYTES: usize = 256 << 10;
const GRANULE: usize = 8;
/// Byte offset of a region's first cell (offset 0 of the cage is never a cell, so no handle is
/// zero).
const FIRST_CELL: usize = GRANULE;
/// The largest cage: 2^32 granules of 8 bytes, everything a 32-bit handle can address.
const MAX_CAGE: usize = 32 << 30;
/// The smallest cage tried before giving up.
const MIN_CAGE: usize = 64 << 20;

/// The kind word of a free cell.
pub const KIND_FREE: u32 = 0;
/// The kind word of an object cell.
pub const KIND_OBJECT: u32 = 1;
/// The kind word of an environment cell.
pub const KIND_ENV: u32 = 2;
/// The kind word of a flat UTF-16 string cell ([`StrHead`] then the code units).
pub const KIND_STR16: u32 = 3;
/// The kind word of a rope string cell ([`RopeCell`]).
pub const KIND_ROPE: u32 = 4;
/// The kind word of a `BigInt` cell.
pub const KIND_BIGINT: u32 = 5;
/// The kind word of a slots cell (an object's shaped property values, see `heap::slots`).
pub const KIND_SLOTS: u32 = 6;
/// A flat string whose code units all fit one byte (Latin-1), stored one byte each.
pub const KIND_STR8: u32 = 7;

/// The head of a flat string cell; the code units follow it.
#[repr(C)]
pub struct StrHead {
    /// Length in code units.
    pub len: u32,
    /// The cached hash (0 until computed).
    pub hash: Cell<u32>,
}

/// A rope: the lazy concatenation of two strings, flattened on first read.
#[repr(C)]
pub struct RopeCell {
    /// Length in code units.
    pub len: u32,
    /// The cached hash (0 until computed).
    pub hash: Cell<u32>,
    /// The left part's raw handle (0 once flattened).
    pub left: Cell<u32>,
    /// The right part's raw handle (0 once flattened).
    pub right: Cell<u32>,
    /// The flat string's raw handle (0 until flattened).
    pub flat: Cell<u32>,
}

/// A flat string's code units in either of its two forms.
#[derive(Clone, Copy, Debug)]
pub enum StrUnits<'a> {
    /// Units below 256, one byte each.
    Latin1(&'a [u8]),
    /// UTF-16 code units.
    Utf16(&'a [u16]),
}

impl<'a> StrUnits<'a> {
    /// Length in code units.
    #[inline]
    #[must_use]
    pub const fn len(self) -> usize {
        match self {
            Self::Latin1(b) => b.len(),
            Self::Utf16(u) => u.len(),
        }
    }

    /// Whether there are no units.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// The unit at `i`.
    #[inline]
    #[must_use]
    pub fn get(self, i: usize) -> Option<u16> {
        match self {
            Self::Latin1(b) => b.get(i).map(|&b| u16::from(b)),
            Self::Utf16(u) => u.get(i).copied(),
        }
    }

    /// Units `start..end`.
    #[must_use]
    pub fn slice(self, start: usize, end: usize) -> Self {
        match self {
            Self::Latin1(b) => Self::Latin1(&b[start..end]),
            Self::Utf16(u) => Self::Utf16(&u[start..end]),
        }
    }

    /// Iterates the units.
    pub fn iter(self) -> impl Iterator<Item = u16> + 'a {
        let (bytes, units): (&'a [u8], &'a [u16]) = match self {
            Self::Latin1(b) => (b, &[]),
            Self::Utf16(u) => (&[], u),
        };
        bytes
            .iter()
            .map(|&b| u16::from(b))
            .chain(units.iter().copied())
    }

    /// Whether both hold the same units (in whichever forms).
    #[must_use]
    pub fn same_units(self, other: Self) -> bool {
        match (self, other) {
            (Self::Latin1(a), Self::Latin1(b)) => a == b,
            (Self::Utf16(a), Self::Utf16(b)) => a == b,
            _ => self.len() == other.len() && self.iter().eq(other.iter()),
        }
    }

    /// Compares by code units.
    #[must_use]
    pub fn cmp_units(self, other: Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Latin1(a), Self::Latin1(b)) => a.cmp(b),
            (Self::Utf16(a), Self::Utf16(b)) => a.cmp(b),
            _ => self.iter().cmp(other.iter()),
        }
    }
}

/// A region taken over by [`Space::adopt_regions`].
#[derive(Clone, Copy, Debug)]
pub enum AdoptRegion {
    /// An unused region (left decommitted).
    Empty,
    /// Cells of one size class, bumped up to `bump` (a byte offset in the region), `live`
    /// of them.
    Class {
        /// The class's cell size in bytes.
        cell_bytes: u32,
        /// Where the region's cells end.
        bump: u32,
        /// The cells.
        live: u32,
    },
    /// One large cell spanning `regions` regions.
    Large {
        /// The span, in regions.
        regions: u32,
        /// The cell's size in bytes.
        cell_bytes: u32,
    },
}

/// A region's bytes as an image keeps them (padding may be uninitialized).
pub type RegionBytes = Box<[std::mem::MaybeUninit<u8>]>;

/// A space's regions as a realm image keeps them ([`Space::export_regions`]).
#[derive(Debug)]
pub struct ExportedRegions {
    /// The exporting space's cage base: the copied cells' raw addresses point into it.
    pub base: usize,
    /// Every region in order, as [`Space::adopt_regions`] takes them.
    pub regions: Box<[AdoptRegion]>,
    /// The regions holding cells: their index and bytes (from the region's start).
    pub copies: Box<[(u32, RegionBytes)]>,
}

/// The kind of collection an [`OwnedField::Collection`] holds the entries of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collection {
    /// A Map.
    Map,
    /// A Set.
    Set,
    /// A `WeakMap`.
    WeakMap,
    /// A `WeakSet`.
    WeakSet,
}

impl Collection {
    /// The object kind holding `data` as this collection's entries.
    #[must_use]
    pub const fn kind(self, data: Box<crate::object::MapData>) -> crate::object::ObjectKind {
        use crate::object::ObjectKind;
        match self {
            Self::Map => ObjectKind::Map(data),
            Self::Set => ObjectKind::Set(data),
            Self::WeakMap => ObjectKind::WeakMap(data),
            Self::WeakSet => ObjectKind::WeakSet(data),
        }
    }
}

/// A field of an image cell that owns memory outside the cage, written fresh into each
/// copy ([`Space::adopt_image`]).
#[derive(Debug, Clone)]
pub enum OwnedField {
    /// An object's dictionary-mode properties.
    Dict(Box<crate::object::Dict>),
    /// A native function's captured values.
    NativeData(Vec<crate::value::Value>),
    /// An object's elements.
    Elements(crate::heap::Elements),
    /// A closure's class elements; its code is the next of the codes the restore is given
    /// (see [`Space::adopt_image`]).
    Closure(Option<Box<crate::object::ClassElements>>),
    /// An environment's layout: the next of the layouts the restore is given.
    EnvLayout,
    /// A Map's, Set's, `WeakMap`'s or `WeakSet`'s entries.
    Collection(Box<crate::object::MapData>, Collection),
    /// A `WeakRef`'s target.
    WeakRef(crate::value::Value),
    /// A `FinalizationRegistry`'s cleanup callback and registered cells.
    Registry(Box<crate::object::RegistryData>),
    /// A bound function's bound arguments.
    BoundArgs(Vec<crate::value::Value>),
    /// A promise's state (its reaction lists).
    Promise(crate::object::PromiseState),
    /// A regular expression, compiled again from its source and flags in each copy (compiled
    /// patterns stay with their runtime): its source and flags strings (cells of the image),
    /// the source's code units and the parsed flags.
    RegExp {
        /// `[[OriginalSource]]`.
        source: crate::string::JsStr,
        /// `[[OriginalFlags]]`.
        flags: crate::string::JsStr,
        /// The source's code units.
        units: Box<[u16]>,
        /// The parsed flags.
        flag_set: crate::regexp::FlagSet,
    },
}

impl OwnedField {
    /// Whether the field's cell is a weak container (a copy lists it as one).
    #[must_use]
    pub const fn is_weak(&self) -> bool {
        matches!(
            self,
            Self::Collection(_, Collection::WeakMap | Collection::WeakSet)
                | Self::WeakRef(_)
                | Self::Registry(_)
        )
    }
}

#[cfg(test)]
thread_local! {
    /// Makes the next [`Space::adopt_image`] panic after copying and relocating the cells,
    /// before their owned fields are written (unwind-safety tests).
    pub static FAIL_MID_RESTORE: Cell<bool> = const { Cell::new(false) };
}

/// A cell as the tracer sees it (see [`Space::traced`]).
pub enum Traced<'a> {
    /// An object.
    Object(&'a Object),
    /// An environment.
    Env(&'a Env),
    /// A rope.
    Rope(&'a RopeCell),
    /// A cell without children (flat string, `BigInt`, slots cell, free).
    Leaf,
}

/// A string cell's representation.
pub enum StrCell<'a> {
    /// Flat code units.
    Flat(&'a StrHead, StrUnits<'a>),
    /// A rope.
    Rope(&'a RopeCell),
}

const MARK: u32 = 1;
/// The cell survived a collection before (set by the sweep): an old cell.
const SURVIVED: u32 = 2;
/// The write barrier recorded the old cell since the last collection.
const REMEMBERED: u32 = 4;
/// The cell is immortal (an adopted realm image's): never marked, never swept; a major
/// collection traces its children as roots (see `Space::adopt_regions`).
pub const IMMORTAL: u32 = 8;

/// A cell header.
#[repr(C)]
struct Header {
    /// [`KIND_FREE`] or one of the payload kinds.
    kind: u32,
    /// Bit 0: marked, bit 1: survived a collection (live cells); the next free cell's raw
    /// handle (free cells, 0 ends).
    flags: u32,
}

const HEADER: usize = std::mem::size_of::<Header>();

/// Where a live cell's flags keep its size in granules (above the GC bits; 0 for a large
/// cell, whose size is in its region).
const SIZE_SHIFT: u32 = 8;

#[allow(clippy::cast_possible_truncation)] // 8.
const GRANULE_U32: u32 = GRANULE as u32;

/// Gives a cell `alloc_cell` reserved its kind, keeping the flags it wrote (the size).
///
/// # Safety
///
/// `header` must be the header of a cell `alloc_cell` returned whose payload is now written.
unsafe fn set_kind(header: NonNull<Header>, kind: u32) {
    // SAFETY: the caller's cell header; the kind is its first field (`repr(C)`).
    unsafe { (*header.as_ptr()).kind = kind };
}

/// Cell sizes in bytes (header included), one per size class: steps of 8 to 128 (object cells
/// grow by one 8-byte slot at a time), then four steps per doubling up to 2 KiB. Larger cells
/// get a span of their own.
const CLASSES: [u32; 31] = [
    16, 24, 32, 40, 48, 56, 64, 72, 80, 88, 96, 104, 112, 120, 128, 160, 192, 224, 256, 320, 384,
    448, 512, 640, 768, 896, 1024, 1280, 1536, 1792, 2048,
];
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
        #[allow(clippy::cast_possible_truncation)] // 31 classes.
        {
            table[granules] = class as u8;
        }
        granules += 1;
    }
    table
};

/// What a region is used for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Use {
    /// Cells of one size class.
    Class(u8),
    /// The first region of a large cell's span of this many regions.
    Large(u32),
    /// A later region of a large span (or not yet assigned).
    Interior,
}

/// Where a region is in its life.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RegionState {
    /// Committed and holding (or bumping out) cells.
    Active,
    /// Committed and empty, in its class's pool (or the large-span pool).
    Pooled,
    /// Decommitted and empty, waiting to be recommitted by its class.
    Decommitted,
}

#[derive(Clone, Copy, Debug)]
#[allow(clippy::struct_excessive_bools)] // Independent per-region states, read one at a time.
struct Region {
    used: Use,
    state: RegionState,
    /// Bytes per cell.
    cell_bytes: u32,
    /// Byte offset (within the region) past the last cell handed out since it was filled.
    bump: u32,
    /// Live cells after the last sweep plus cells allocated since.
    live: u32,
    /// Not swept since the last collection: its live cells still carry their mark, its dead
    /// ones still hold their payloads (see `Space::begin_sweep`).
    unswept: bool,
    /// The region's free-cell chain (a raw handle, 0 for none): free lists are per region, so
    /// a minor collection can rebuild the young regions' chains and leave the others' alone.
    free_head: u32,
    /// Cells were allocated here since the last collection (a minor collection sweeps only
    /// such regions).
    young: bool,
    /// Listed in its class's `free_regions` (possibly stale; checked when taken).
    listed: bool,
    /// Holds immortal cells (an adopted image): never swept, pooled or decommitted.
    immortal: bool,
}

/// How a space reserves its cage.
#[derive(Clone, Copy, Debug)]
pub struct SpaceOptions {
    /// Make uncommitted memory inaccessible, so a stale handle into a released region faults
    /// (debug and GC-stress runs).
    pub protect_uncommitted: bool,
    /// The cage size to try first (rounded to whole regions, at most 32 GiB); smaller sizes
    /// are tried when the system refuses it.
    pub max_bytes: usize,
}

impl Default for SpaceOptions {
    fn default() -> Self {
        Self {
            protect_uncommitted: cfg!(debug_assertions),
            max_bytes: if <Native as Backend>::VIRTUAL && cfg!(target_pointer_width = "64") {
                MAX_CAGE
            } else {
                // Without virtual memory the whole cage is allocated up front.
                256 << 20
            },
        }
    }
}

/// The cell space.
pub struct Space {
    /// The cage base, cached (it never moves).
    base: NonNull<u8>,
    state: RefCell<State>,
    /// Bytes of cells allocated since [`Space::take_allocated`] (collection pacing).
    allocated: std::cell::Cell<usize>,
}

/// The allocator's bookkeeping.
struct State {
    cage: Reservation,
    regions: Vec<Region>,
    /// The region each class takes free cells from.
    alloc_region: [Option<u32>; CLASSES.len()],
    /// Regions per class with free cells (entries may be stale: checked when taken).
    free_regions: [Vec<u32>; CLASSES.len()],
    /// The current (or last) collection was a minor one: cells that survived an earlier
    /// collection are live without a mark (see `Space::begin_sweep`).
    minor: bool,
    /// The region each class bumps through.
    bump_region: [Option<u32>; CLASSES.len()],
    /// Empty committed regions per class.
    pooled: [Vec<u32>; CLASSES.len()],
    /// Decommitted regions per class, recommitted only by that class (invariant 1).
    decommitted: [Vec<u32>; CLASSES.len()],
    /// Free large spans (first region index), committed or not.
    large_free: Vec<u32>,
    /// Regions per class waiting for the lazy sweep.
    unswept: [Vec<u32>; CLASSES.len()],
    /// Large spans waiting for the lazy sweep.
    unswept_large: Vec<u32>,
    live: usize,
}

/// The cell size for a payload of type `T`.
const fn cell_bytes_of<T>() -> usize {
    assert!(
        std::mem::align_of::<T>() <= GRANULE,
        "cell payloads are 8-byte aligned"
    );
    (HEADER + std::mem::size_of::<T>()).div_ceil(GRANULE) * GRANULE
}

/// Whether the system grants the address space that a heap needs at least, for those who want an
/// error: a [`Runtime`](crate::Runtime) without it panics.
///
/// # Errors
///
/// * It does not; the error says why.
pub fn try_reserve() -> Result<(), String> {
    let reservation = ReservationOptions::new(MIN_CAGE)
        .granule(REGION_BYTES)
        .alignment(REGION_BYTES);
    let cage: Result<Reservation, _> = Reservation::with_options(&reservation);
    cage.map(drop).map_err(|error| error.to_string())
}

/// Reserves the largest cage the system grants, from `options.max_bytes` down to 64 MiB.
fn reserve(options: SpaceOptions) -> Reservation {
    let mut size = options.max_bytes.clamp(MIN_CAGE, MAX_CAGE) / REGION_BYTES * REGION_BYTES;
    loop {
        let reservation = ReservationOptions::new(size)
            .granule(REGION_BYTES)
            .alignment(REGION_BYTES)
            .protect_uncommitted(options.protect_uncommitted)
            .decommit(Decommit::Release);
        match Reservation::with_options(&reservation) {
            Ok(cage) => return cage,
            Err(error) if size <= MIN_CAGE => {
                panic!("cannot reserve the JavaScript heap ({size} bytes): {error}")
            }
            // 32-bit systems, address-space limits, eager backends: try smaller.
            Err(_) => size = (size / 4).max(MIN_CAGE),
        }
    }
}

impl State {
    const fn handle(region: u32, offset: usize) -> Gc {
        let byte = region as usize * REGION_BYTES + offset;
        #[allow(clippy::cast_possible_truncation)] // The cage is at most 2^35 bytes.
        Gc::from_raw((byte / GRANULE) as u32)
    }

    const fn region_index(g: Gc) -> usize {
        g.raw() as usize * GRANULE / REGION_BYTES
    }

    /// Reserves a cell of `bytes` bytes and marks it free (the caller writes it).
    fn alloc_cell(&mut self, base: NonNull<u8>, bytes: usize) -> Gc {
        self.live += 1;
        let (g, size_bits) = if bytes > MAX_CLASS_BYTES {
            (self.alloc_large(base, bytes), 0)
        } else {
            let class = CLASS_OF_GRANULES[bytes.div_ceil(GRANULE)] as usize;
            let size_bits = (CLASSES[class] / GRANULE_U32) << SIZE_SHIFT;
            let g = loop {
                if let Some(r) = self.alloc_region[class] {
                    let head = self.regions[r as usize].free_head;
                    if head != 0 {
                        break self.pop_free(base, r, head);
                    }
                    self.alloc_region[class] = None;
                }
                if let Some(r) = self.free_regions[class].pop() {
                    let region = &mut self.regions[r as usize];
                    region.listed = false;
                    #[allow(clippy::cast_possible_truncation)] // 31 classes.
                    if region.state == RegionState::Active
                        && !region.unswept
                        && region.free_head != 0
                        && region.used == Use::Class(class as u8)
                    {
                        self.alloc_region[class] = Some(r);
                    }
                    continue;
                }
                // Sweep the class's regions lazily until one yields free cells.
                if let Some(r) = self.unswept[class].pop() {
                    self.sweep_region(base, r as usize);
                    continue;
                }
                break self.bump(class);
            };
            (g, size_bits)
        };
        // SAFETY: the cell lies inside committed memory (`bump` / `alloc_large` / a free
        // chain); marking it free keeps invariant 2 until the caller sets its kind. The flags
        // carry the cell's size in granules (0 for a large cell), which collections read
        // instead of the region table.
        unsafe {
            header_at(base, g).as_ptr().write(Header {
                kind: KIND_FREE,
                flags: size_bits,
            });
        }
        g
    }

    fn pop_free(&mut self, base: NonNull<u8>, region: u32, head: u32) -> Gc {
        let g = Gc::from_raw(head);
        let region = &mut self.regions[region as usize];
        // SAFETY: free-list cells are boundaries of committed regions with initialized headers
        // (invariant 2); nothing references a free cell.
        region.free_head = unsafe { header_at(base, g).as_ref().flags };
        region.live += 1;
        region.young = true;
        g
    }

    /// Sweeps one region: unmarked cells are dropped and freed, marked cells are unmarked
    /// (objects that survived before give back spare element capacity). Free cells join the
    /// class's free list; a region left empty goes to its pool. Returns the cells freed.
    fn sweep_region(&mut self, base: NonNull<u8>, index: usize) -> usize {
        let region = self.regions[index];
        if region.state != RegionState::Active || region.used == Use::Interior {
            self.regions[index].unswept = false;
            return 0;
        }
        let minor = self.minor;
        let mut freed = 0;
        let mut live = 0_u32;
        // The region's free cells, threaded as its chain (rebuilt whole).
        let mut head = 0_u32;
        for g in self.boundaries(index) {
            let mut header = header_at(base, g);
            // SAFETY: a boundary below the bump offset of a committed region (invariant 2). Only
            // dead cells' payloads are touched, which nothing references, and a live cell's
            // payload reference ends before the next cell is visited; the allocator runs with no
            // reference into a cell it sweeps (invariant 4).
            let h = unsafe { header.as_mut() };
            if h.kind != KIND_FREE && h.flags & MARK != 0 {
                let old = h.flags & SURVIVED != 0;
                h.flags = (h.flags & !MARK) | SURVIVED;
                live += 1;
                if old && !minor && h.kind == KIND_OBJECT {
                    // SAFETY: a live object cell's initialized payload, borrowed exclusively for
                    // the call (no reference into a live cell exists while the allocator runs).
                    unsafe {
                        header
                            .cast::<u8>()
                            .add(HEADER)
                            .cast::<Object>()
                            .as_mut()
                            .trim();
                    }
                }
                continue;
            }
            // A minor collection marks only young cells: older ones live on unmarked.
            if minor && h.kind != KIND_FREE && h.flags & SURVIVED != 0 {
                live += 1;
                continue;
            }
            if h.kind != KIND_FREE {
                let kind = h.kind;
                h.kind = KIND_FREE;
                freed += 1;
                // SAFETY: the cell held an initialized payload of `kind`, now marked free in its
                // header, so it is dropped exactly once.
                unsafe { drop_payload(kind, header.cast::<u8>().add(HEADER)) };
            }
            // SAFETY: as above.
            unsafe { header.as_mut().flags = head };
            head = g.raw();
        }
        self.regions[index].live = live;
        self.regions[index].unswept = false;
        self.regions[index].young = false;
        #[allow(clippy::cast_possible_truncation)] // Region indexes fit 32 bits.
        let region_index = index as u32;
        match region.used {
            Use::Large(_) => {
                if live == 0 {
                    self.regions[index].state = RegionState::Pooled;
                    self.large_free.push(region_index);
                }
            }
            Use::Class(class) => {
                let class = class as usize;
                let region = &mut self.regions[index];
                if live == 0
                    && self.bump_region[class] != Some(region_index)
                    && self.alloc_region[class] != Some(region_index)
                {
                    region.state = RegionState::Pooled;
                    region.bump = u32::try_from(FIRST_CELL).unwrap_or(8);
                    region.free_head = 0;
                    self.pooled[class].push(region_index);
                } else {
                    region.free_head = head;
                    if head != 0 && !region.listed && self.alloc_region[class] != Some(region_index)
                    {
                        region.listed = true;
                        self.free_regions[class].push(region_index);
                    }
                }
            }
            Use::Interior => {}
        }
        freed
    }

    fn bump(&mut self, class: usize) -> Gc {
        let cell_bytes = CLASSES[class];
        let index = match self.bump_region[class] {
            Some(r)
                if self.regions[r as usize].bump as usize + cell_bytes as usize <= REGION_BYTES =>
            {
                r
            }
            _ => {
                #[allow(clippy::cast_possible_truncation)] // 31 classes.
                let r = self.class_region(class as u8);
                self.bump_region[class] = Some(r);
                r
            }
        };
        let region = &mut self.regions[index as usize];
        debug_assert!(!region.unswept, "bumping out of an unswept region");
        let offset = region.bump as usize;
        region.bump += cell_bytes;
        region.live += 1;
        region.young = true;
        Self::handle(index, offset)
    }

    /// An empty committed region for `class`: pooled, then decommitted, then new.
    fn class_region(&mut self, class: u8) -> u32 {
        let index = if let Some(r) = self.pooled[class as usize].pop() {
            r
        } else if let Some(r) = self.decommitted[class as usize].pop() {
            self.commit(r, 1);
            r
        } else {
            let r = self.frontier(1);
            self.commit(r, 1);
            r
        };
        self.regions[index as usize] = Region {
            used: Use::Class(class),
            state: RegionState::Active,
            cell_bytes: CLASSES[class as usize],
            bump: u32::try_from(FIRST_CELL).unwrap_or(8),
            live: 0,
            unswept: false,
            free_head: 0,
            young: false,
            listed: false,
            immortal: false,
        };
        index
    }

    fn alloc_large(&mut self, base: NonNull<u8>, bytes: usize) -> Gc {
        // Dead large cells are swept first, so their spans can be reused.
        if !self.unswept_large.is_empty() {
            for r in std::mem::take(&mut self.unswept_large) {
                self.sweep_region(base, r as usize);
            }
        }
        let span_bytes = (FIRST_CELL + bytes).div_ceil(REGION_BYTES) * REGION_BYTES;
        let span = u32::try_from(span_bytes / REGION_BYTES).expect("large cell under 1 TiB");
        let span_of = |region: &Region| match region.used {
            Use::Large(n) => n,
            _ => 0,
        };
        // The smallest free span that fits (its first region stays a span start, invariant 1).
        let reuse = self
            .large_free
            .iter()
            .enumerate()
            .filter(|(_, r)| span_of(&self.regions[**r as usize]) >= span)
            .min_by_key(|(_, r)| span_of(&self.regions[**r as usize]))
            .map(|(i, _)| i);
        let (index, total) = if let Some(i) = reuse {
            let r = self.large_free.swap_remove(i);
            (r, span_of(&self.regions[r as usize]))
        } else {
            (self.frontier(span), span)
        };
        self.commit(index, span);
        let cell_bytes = u32::try_from(bytes).expect("large cell under 4 GiB");
        self.regions[index as usize] = Region {
            used: Use::Large(total),
            state: RegionState::Active,
            cell_bytes,
            bump: u32::try_from(FIRST_CELL + bytes).expect("large cell under 4 GiB"),
            live: 1,
            unswept: false,
            free_head: 0,
            young: true,
            listed: false,
            immortal: false,
        };
        for interior in index + 1..index + total {
            self.regions[interior as usize].used = Use::Interior;
        }
        Self::handle(index, FIRST_CELL)
    }

    /// Takes `count` never-used regions from the frontier.
    fn frontier(&mut self, count: u32) -> u32 {
        let index = self.regions.len();
        assert!(
            (index + count as usize) * REGION_BYTES <= self.cage.size(),
            "JavaScript heap address space exhausted"
        );
        self.regions.extend(std::iter::repeat_n(
            Region {
                used: Use::Interior,
                state: RegionState::Decommitted,
                cell_bytes: 0,
                bump: 0,
                live: 0,
                unswept: false,
                free_head: 0,
                young: false,
                listed: false,
                immortal: false,
            },
            count as usize,
        ));
        u32::try_from(index).expect("region index fits 32 bits")
    }

    fn commit(&mut self, index: u32, count: u32) {
        let offset = index as usize * REGION_BYTES;
        let len = count as usize * REGION_BYTES;
        if self.cage.commit(offset, len).is_err() {
            // The system's commit limit: what a failed `malloc` means for Rust allocations.
            std::alloc::handle_alloc_error(
                std::alloc::Layout::from_size_align(len, GRANULE)
                    .unwrap_or_else(|_| std::alloc::Layout::new::<u64>()),
            );
        }
        for r in index..index + count {
            self.regions[r as usize].state = RegionState::Active;
        }
    }

    fn decommit(&mut self, index: u32, count: u32) {
        // Only empty regions are decommitted (invariant 2); a failure leaves them committed,
        // which is harmless.
        let _ = self
            .cage
            .decommit(index as usize * REGION_BYTES, count as usize * REGION_BYTES);
        for r in index..index + count {
            self.regions[r as usize].state = RegionState::Decommitted;
        }
    }

    /// The cell boundaries below an active region's bump offset.
    fn boundaries(&self, index: usize) -> impl Iterator<Item = Gc> + use<> {
        let region = self.regions[index];
        let cells = if region.state == RegionState::Active && region.used != Use::Interior {
            (region.bump as usize).saturating_sub(FIRST_CELL) / (region.cell_bytes.max(1) as usize)
        } else {
            0
        };
        #[allow(clippy::cast_possible_truncation)] // Region indexes fit 32 bits.
        let index = index as u32;
        let step = region.cell_bytes as usize;
        (0..cells).map(move |i| Self::handle(index, FIRST_CELL + i * step))
    }
}

/// The header at cell boundary `g` of the cage at `base` (invariant 1).
#[inline]
const fn header_at(base: NonNull<u8>, g: Gc) -> NonNull<Header> {
    // SAFETY: every handle a space hands out lies inside its cage, so the offset stays within
    // the reservation.
    unsafe { base.add(g.raw() as usize * GRANULE) }.cast()
}

impl Space {
    /// An empty space with its cage reserved (no memory committed yet).
    pub fn new(options: SpaceOptions) -> Self {
        let cage = reserve(options);
        let base = cage.base();
        Self {
            base,
            state: RefCell::new(State {
                cage,
                regions: Vec::new(),
                alloc_region: [None; CLASSES.len()],
                free_regions: [const { Vec::new() }; CLASSES.len()],
                minor: false,
                bump_region: [None; CLASSES.len()],
                pooled: [const { Vec::new() }; CLASSES.len()],
                decommitted: [const { Vec::new() }; CLASSES.len()],
                large_free: Vec::new(),
                unswept: [const { Vec::new() }; CLASSES.len()],
                unswept_large: Vec::new(),
                live: 0,
            }),
            allocated: std::cell::Cell::new(0),
        }
    }

    /// Bytes of cells allocated since the last [`Space::take_allocated`].
    #[inline]
    pub const fn allocated(&self) -> usize {
        self.allocated.get()
    }

    /// Returns [`Space::allocated`] and starts counting again.
    pub const fn take_allocated(&self) -> usize {
        self.allocated.replace(0)
    }

    /// A free cell of at least `bytes` bytes, counted for pacing.
    fn cell(&self, bytes: usize) -> Gc {
        self.allocated.set(self.allocated.get() + bytes);
        self.state.borrow_mut().alloc_cell(self.base, bytes)
    }

    /// Live cells.
    pub fn live_cells(&self) -> usize {
        self.state.borrow().live
    }

    /// Bytes of cage memory committed.
    pub fn committed_bytes(&self) -> usize {
        self.state.borrow().cage.committed_bytes()
    }

    /// The cell whose payload starts at `payload` (a pointer `alloc_slots` handed out).
    pub fn cell_of_payload(&self, payload: NonNull<u8>) -> Gc {
        let offset = payload.as_ptr() as usize - self.base.as_ptr() as usize - HEADER;
        Gc::from_raw(u32::try_from(offset / GRANULE).expect("inside the cage"))
    }

    /// Bytes of the cell `g` names (its size class, or its large cell size).
    #[inline]
    pub fn cell_bytes(&self, g: Gc) -> usize {
        // SAFETY: a readable, initialized header (invariants 1–3).
        let granules = unsafe { self.header(g).as_ref().flags } >> SIZE_SHIFT;
        if granules != 0 {
            return granules as usize * GRANULE;
        }
        let state = self.state.borrow();
        state.regions[State::region_index(g)].cell_bytes as usize
    }

    /// Bytes of address space the cage spans.
    pub fn capacity(&self) -> usize {
        self.state.borrow().cage.size()
    }

    /// Allocates an object cell.
    pub fn alloc_object(&self, o: Object) -> Gc {
        self.alloc(KIND_OBJECT, o)
    }

    /// Allocates an object cell with room for `inline` property slots after the object, which
    /// become its (empty) shaped property storage.
    pub fn alloc_object_inline(&self, mut o: Object, inline: usize) -> Gc {
        use crate::heap::PackedSlot as Slot;
        const OBJECT_BYTES: usize = cell_bytes_of::<Object>();
        debug_assert!(!o.has_storage(), "it would be lost");
        let bytes = OBJECT_BYTES + inline * std::mem::size_of::<Slot>();
        let g = self.cell(bytes);
        let header = self.header(g);
        // SAFETY: a free cell of at least `bytes` bytes (as in `alloc`): the object payload,
        // then `inline` 8-aligned slots starting `OBJECT_BYTES` into the cell, which only the
        // object's slot vector refers to (invariant 4 holds for it as for a slots cell).
        #[allow(clippy::cast_ptr_alignment)] // Cell payloads are 8-aligned.
        unsafe {
            let slots = header
                .as_ptr()
                .cast::<u8>()
                .add(OBJECT_BYTES)
                .cast::<Slot>();
            let cap = u32::try_from(inline).expect("few inline slots");
            o.props = crate::object::Props::Shaped(crate::heap::SlotVec::inline(
                NonNull::new_unchecked(slots),
                cap,
            ));
            header
                .as_ptr()
                .cast::<u8>()
                .add(HEADER)
                .cast::<Object>()
                .write(o);
            set_kind(header, KIND_OBJECT);
        }
        g
    }

    /// Allocates an object cell holding the object, `inline` slots, then `payload`, which
    /// becomes the object's kind through `wrap` (a kind payload without a `malloc`).
    pub fn alloc_object_payload<T>(
        &self,
        mut o: Object,
        inline: usize,
        payload: T,
        wrap: fn(crate::heap::CellBox<T>) -> crate::object::ObjectKind,
    ) -> Gc {
        use crate::heap::PackedSlot as Slot;
        const OBJECT_BYTES: usize = cell_bytes_of::<Object>();
        const { assert!(std::mem::align_of::<T>() <= GRANULE) };
        let payload_at = OBJECT_BYTES + inline * std::mem::size_of::<Slot>();
        let bytes = payload_at + std::mem::size_of::<T>();
        let g = self.cell(bytes);
        let header = self.header(g);
        // SAFETY: a free cell of at least `bytes` bytes (as in `alloc_object_inline`): the
        // object payload, `inline` slots, then the 8-aligned kind payload, which only the
        // object's kind refers to (invariant 4 holds for it as for the object).
        #[allow(clippy::cast_ptr_alignment)] // Cell payloads are 8-aligned.
        unsafe {
            let cell = header.as_ptr().cast::<u8>();
            let slots = cell.add(OBJECT_BYTES).cast::<Slot>();
            let cap = u32::try_from(inline).expect("few inline slots");
            o.props = crate::object::Props::Shaped(crate::heap::SlotVec::inline(
                NonNull::new_unchecked(slots),
                cap,
            ));
            let data = cell.add(payload_at).cast::<T>();
            data.write(payload);
            o.kind = wrap(crate::heap::CellBox::inline(NonNull::new_unchecked(data)));
            cell.add(HEADER).cast::<Object>().write(o);
            set_kind(header, KIND_OBJECT);
        }
        g
    }

    /// Allocates an environment cell.
    pub fn alloc_env(&self, e: Env, len: usize, mut init: impl FnMut(usize) -> Val) -> Gc {
        let (g, slots) = self.alloc_env_cell(e, len);
        for i in 0..len {
            // SAFETY: `len` values fit after the payload (`alloc_env_cell`).
            unsafe { slots.add(i).write(init(i)) };
        }
        self.finish_env(g, slots, len)
    }

    /// Allocates a copy of environment `from` whose payload is `e` (its slots are copied).
    pub fn alloc_env_copy(&self, e: Env, from: Gc) -> Gc {
        let len = self.env(from).map_or(0, |f| f.slots.len());
        let (g, slots) = self.alloc_env_cell(e, len);
        let src = self.env(from).expect("an environment");
        // SAFETY: `len` values fit after the new payload, and the source is a different, live
        // cell (allocation never frees a live cell).
        unsafe { std::ptr::copy_nonoverlapping(src.slots.as_ptr(), slots, len) };
        self.finish_env(g, slots, len)
    }

    /// A free cell for an environment of `len` bindings with `e` written as its payload (the
    /// header still says free); returns it and where its values go.
    fn alloc_env_cell(&self, e: Env, len: usize) -> (Gc, *mut Val) {
        const ENV_BYTES: usize = cell_bytes_of::<Env>();
        let bytes = ENV_BYTES + len * std::mem::size_of::<Val>();
        let g = self.cell(bytes);
        let header = self.header(g);
        // SAFETY: a free cell of at least `bytes` bytes (as in `alloc`): the payload, then
        // `len` 8-aligned values starting `ENV_BYTES` into the cell.
        #[allow(clippy::cast_ptr_alignment)] // Cell payloads are 8-aligned.
        unsafe {
            header
                .as_ptr()
                .cast::<u8>()
                .add(HEADER)
                .cast::<Env>()
                .write(e);
            (g, header.as_ptr().cast::<u8>().add(ENV_BYTES).cast::<Val>())
        }
    }

    /// Points a fresh environment cell's payload at its `len` initialized values and marks
    /// the cell live.
    fn finish_env(&self, g: Gc, slots: *mut Val, len: usize) -> Gc {
        let header = self.header(g);
        // SAFETY: the payload was written by `alloc_env_cell` and its `len` values since; only
        // the environment's slot vector refers to them (invariant 4 holds for them as for its
        // payload). Writing the kind last keeps invariant 2.
        #[allow(clippy::cast_ptr_alignment)] // Cell payloads are 8-aligned.
        unsafe {
            let env = header.as_ptr().cast::<u8>().add(HEADER).cast::<Env>();
            (*env).slots = crate::heap::EnvSlots::inline(
                NonNull::new_unchecked(slots),
                u32::try_from(len).expect("fewer than 2^32 bindings"),
            );
            set_kind(header, KIND_ENV);
        }
        g
    }

    /// Allocates a `BigInt` cell.
    pub fn alloc_bigint(&self, b: BigInt) -> Gc {
        self.alloc(KIND_BIGINT, b)
    }

    /// Allocates a slots cell of `cap` slots holding a copy of `slots` (at most `cap`).
    pub fn alloc_slots(
        &self,
        slots: &[crate::heap::PackedSlot],
        cap: usize,
    ) -> crate::heap::SlotVec {
        use crate::heap::PackedSlot;
        let cap = cap.max(slots.len()).max(1);
        let bytes = HEADER + cap * std::mem::size_of::<PackedSlot>();
        let g = self.cell(bytes);
        let header = self.header(g);
        // SAFETY: a free cell of at least `bytes` bytes (as in `alloc`); a packed slot is
        // 8-aligned and the slots follow the 8-byte header. The copies are plain data.
        #[allow(clippy::cast_ptr_alignment)] // Cell payloads are 8-aligned.
        unsafe {
            let data = header
                .as_ptr()
                .cast::<u8>()
                .add(HEADER)
                .cast::<PackedSlot>();
            std::ptr::copy_nonoverlapping(slots.as_ptr(), data, slots.len());
            set_kind(header, KIND_SLOTS);
            let len = u32::try_from(slots.len()).expect("fewer than 2^32 slots");
            let cap = u32::try_from(cap).expect("fewer than 2^32 slots");
            // SAFETY (from_cell): `cap` slots in a fresh slots cell nobody else owns, the first
            // `len` written above.
            crate::heap::SlotVec::from_cell(NonNull::new_unchecked(data), len, cap)
        }
    }

    /// Allocates an accessor pair cell (a slots-kind leaf: the collector marks the pair's
    /// functions through the slot that holds it) and returns the slot for it.
    pub fn alloc_accessor(&self, get: Option<Gc>, set: Option<Gc>) -> crate::heap::PackedSlot {
        type Pair = [Option<Gc>; 2];
        let bytes = const { cell_bytes_of::<Pair>() };
        let g = self.cell(bytes);
        let header = self.header(g);
        // SAFETY: a free cell with room for the pair after the header (as in `alloc`); the
        // pair is plain data, written before the kind word.
        #[allow(clippy::cast_ptr_alignment)] // Cell payloads are 8-aligned.
        unsafe {
            let data = header.as_ptr().cast::<u8>().add(HEADER).cast::<Pair>();
            data.write([get, set]);
            set_kind(header, KIND_SLOTS);
            // SAFETY (accessor): a live pair cell's payload, kept alive by the slot's tracing.
            crate::heap::PackedSlot::accessor(NonNull::new_unchecked(data))
        }
    }

    fn alloc<T>(&self, kind: u32, value: T) -> Gc {
        let bytes = const { cell_bytes_of::<T>() };
        let g = self.cell(bytes);
        let header = self.header(g);
        // SAFETY: `alloc_cell` returned a free cell boundary of committed memory with room for
        // `bytes` bytes, 8-aligned (invariants 1 and 2), that nothing references; `T` fits
        // after the header and is at most 8-aligned (`cell_bytes_of`). Writing the payload,
        // then the kind, keeps invariant 2.
        unsafe {
            header
                .as_ptr()
                .cast::<u8>()
                .add(HEADER)
                .cast::<T>()
                .write(value);
            set_kind(header, kind);
        }
        g
    }

    /// Allocates a flat string cell holding the concatenation of `parts` (no intermediate
    /// buffer: each part is copied into the cell once). The cell is one-byte when every part
    /// is.
    pub fn alloc_str_parts(&self, parts: &[StrUnits<'_>]) -> Gc {
        let total: usize = parts.iter().map(|p| p.len()).sum();
        let len = u32::try_from(total).expect("strings are shorter than 2^32 units");
        let narrow = parts.iter().all(|p| matches!(p, StrUnits::Latin1(_)));
        let unit = if narrow { 1 } else { 2 };
        let bytes = HEADER + std::mem::size_of::<StrHead>() + total * unit;
        let g = self.cell(bytes);
        let header = self.header(g);
        // SAFETY: as in `alloc_str16`: a free cell of at least `bytes` bytes, 8-aligned, holding
        // the head and then `total` units of `unit` bytes, written part by part within those
        // bounds. The parts live in other cells or outside the space, so they cannot overlap
        // the new cell.
        #[allow(clippy::cast_ptr_alignment)] // Cell payloads are 8-aligned (see above).
        unsafe {
            let head = header.as_ptr().cast::<u8>().add(HEADER);
            head.cast::<StrHead>().write(StrHead {
                len,
                hash: Cell::new(0),
            });
            let data = head.add(std::mem::size_of::<StrHead>());
            if narrow {
                let mut at = data;
                for part in parts {
                    if let StrUnits::Latin1(b) = part {
                        std::ptr::copy_nonoverlapping(b.as_ptr(), at, b.len());
                        at = at.add(b.len());
                    }
                }
            } else {
                let mut at = data.cast::<u16>();
                for part in parts {
                    match part {
                        StrUnits::Utf16(u) => {
                            std::ptr::copy_nonoverlapping(u.as_ptr(), at, u.len());
                            at = at.add(u.len());
                        }
                        StrUnits::Latin1(b) => {
                            let wide = std::slice::from_raw_parts_mut(at, b.len());
                            for (u, &byte) in wide.iter_mut().zip(*b) {
                                *u = u16::from(byte);
                            }
                            at = at.add(b.len());
                        }
                    }
                }
            }
            set_kind(header, if narrow { KIND_STR8 } else { KIND_STR16 });
        }
        g
    }

    /// Allocates a one-byte flat string cell holding `units`, which must all be below 256.
    pub fn alloc_str8_narrowing(&self, units: &[u16]) -> Gc {
        debug_assert!(units.iter().all(|&u| u < 0x100));
        let len = u32::try_from(units.len()).expect("strings are shorter than 2^32 units");
        let bytes = HEADER + std::mem::size_of::<StrHead>() + units.len();
        let g = self.cell(bytes);
        let header = self.header(g);
        // SAFETY: as in `alloc_str16`, with one byte per unit after the head.
        #[allow(clippy::cast_ptr_alignment)] // Cell payloads are 8-aligned (see above).
        unsafe {
            let head = header.as_ptr().cast::<u8>().add(HEADER);
            head.cast::<StrHead>().write(StrHead {
                len,
                hash: Cell::new(0),
            });
            let data = std::slice::from_raw_parts_mut(
                head.add(std::mem::size_of::<StrHead>()),
                units.len(),
            );
            for (b, &u) in data.iter_mut().zip(units) {
                #[allow(clippy::cast_possible_truncation)] // Every unit is below 256.
                let narrow = u as u8;
                *b = narrow;
            }
            set_kind(header, KIND_STR8);
        }
        g
    }

    /// Allocates a one-byte flat string cell holding `bytes` (Latin-1 code units).
    pub fn alloc_str8(&self, bytes: &[u8]) -> Gc {
        self.alloc_str_parts(&[StrUnits::Latin1(bytes)])
    }

    /// Allocates a flat string cell holding `units`.
    pub fn alloc_str16(&self, units: &[u16]) -> Gc {
        let len = u32::try_from(units.len()).expect("strings are shorter than 2^32 units");
        let bytes = HEADER + std::mem::size_of::<StrHead>() + units.len() * 2;
        let g = self.cell(bytes);
        let header = self.header(g);
        // SAFETY: as in `alloc`: a free cell of at least `bytes` bytes. The head is 8-aligned
        // (cells start at 8-byte granules) and the units (2-aligned) follow it.
        #[allow(clippy::cast_ptr_alignment)] // Cell payloads are 8-aligned (see above).
        unsafe {
            let head = header.as_ptr().cast::<u8>().add(HEADER);
            head.cast::<StrHead>().write(StrHead {
                len,
                hash: Cell::new(0),
            });
            let data = head.add(std::mem::size_of::<StrHead>()).cast::<u16>();
            std::ptr::copy_nonoverlapping(units.as_ptr(), data, units.len());
            set_kind(header, KIND_STR16);
        }
        g
    }

    /// Allocates a rope cell joining `left` and `right` (`len` code units in all).
    pub fn alloc_rope(&self, len: u32, left: Gc, right: Gc) -> Gc {
        self.alloc(
            KIND_ROPE,
            RopeCell {
                len,
                hash: Cell::new(0),
                left: Cell::new(left.raw()),
                right: Cell::new(right.raw()),
                flat: Cell::new(0),
            },
        )
    }

    /// The header at the cell boundary `g` names (invariant 1).
    #[inline]
    const fn header(&self, g: Gc) -> NonNull<Header> {
        header_at(self.base, g)
    }

    /// The kind word of the cell `g` names.
    #[inline]
    pub const fn kind(&self, g: Gc) -> u32 {
        // SAFETY: a readable, initialized header (invariants 1–3).
        unsafe { self.header(g).as_ref().kind }
    }

    #[inline]
    const fn payload<T>(&self, g: Gc, kind: u32) -> Option<NonNull<T>> {
        if self.kind(g) != kind {
            return None;
        }
        // SAFETY: a cell of this kind holds an initialized `T` right after its header.
        Some(unsafe { self.header(g).cast::<u8>().add(HEADER) }.cast())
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

    /// The `BigInt` `g` names.
    #[inline]
    pub fn bigint(&self, g: Gc) -> Option<&BigInt> {
        // SAFETY: as for `object`.
        self.payload::<BigInt>(g, KIND_BIGINT)
            .map(|p| unsafe { p.as_ref() })
    }

    /// The string `g` names.
    #[inline]
    pub fn string(&self, g: Gc) -> Option<StrCell<'_>> {
        match self.kind(g) {
            kind @ (KIND_STR16 | KIND_STR8) => {
                // SAFETY: a flat string cell: an initialized head, then `len` initialized code
                // units (two bytes each, or one in a one-byte cell), borrowed for as long as
                // `self` (invariant 4; the units never change).
                unsafe {
                    let head = self.header(g).cast::<u8>().add(HEADER).cast::<StrHead>();
                    let head = head.as_ref();
                    let data = NonNull::from(head)
                        .cast::<u8>()
                        .add(std::mem::size_of::<StrHead>());
                    let len = head.len as usize;
                    let units = if kind == KIND_STR8 {
                        StrUnits::Latin1(std::slice::from_raw_parts(data.as_ptr(), len))
                    } else {
                        StrUnits::Utf16(std::slice::from_raw_parts(
                            data.cast::<u16>().as_ptr(),
                            len,
                        ))
                    };
                    Some(StrCell::Flat(head, units))
                }
            }
            // SAFETY: as for `object`; a rope's mutable parts are `Cell`s.
            KIND_ROPE => self
                .payload::<RopeCell>(g, KIND_ROPE)
                .map(|p| StrCell::Rope(unsafe { p.as_ref() })),
            _ => None,
        }
    }

    /// Whether `g` names a cell the current (or last) collection found live: marked, or, after
    /// a minor collection, older than it.
    #[inline]
    pub fn is_live(&self, g: Gc) -> bool {
        // SAFETY: a readable, initialized header (invariants 1–3).
        let h = unsafe { self.header(g).as_ref() };
        h.kind != KIND_FREE
            && (h.flags & (MARK | IMMORTAL) != 0
                || (h.flags & SURVIVED != 0 && self.state.borrow().minor))
    }

    /// Whether `g` survived a collection (an old cell), or was marked by the last one and
    /// will be when its region is swept.
    #[inline]
    pub const fn is_old(&self, g: Gc) -> bool {
        // SAFETY: a readable, initialized header (invariants 1–3).
        let h = unsafe { self.header(g).as_ref() };
        h.kind != KIND_FREE && h.flags & (SURVIVED | MARK) != 0
    }

    /// The write barrier's test: `g` is old (or marked to become old) and not yet remembered.
    /// One header read; callers know `g` is a live cell.
    #[inline]
    pub const fn needs_remembering(&self, g: Gc) -> bool {
        // SAFETY: a readable, initialized header (invariants 1–3).
        let flags = unsafe { self.header(g).as_ref().flags } & (MARK | SURVIVED | REMEMBERED);
        // Old or marked, and not remembered: 1, 2 or 3 (MARK and SURVIVED are the two bits
        // below REMEMBERED), one comparison.
        flags.wrapping_sub(1) < MARK | SURVIVED
    }

    /// The write barrier's record: flags an old cell as remembered (it may now point at
    /// young cells); returns whether it was not remembered before.
    #[inline]
    #[allow(clippy::needless_pass_by_ref_mut)] // Writes cell memory: needs the exclusive borrow.
    pub const fn remember(&mut self, g: Gc) -> bool {
        // SAFETY: a readable, initialized header; `&mut self` is exclusive.
        let h = unsafe { self.header(g).as_mut() };
        if h.kind != KIND_FREE && h.flags & (SURVIVED | MARK) != 0 && h.flags & REMEMBERED == 0 {
            h.flags |= REMEMBERED;
            return true;
        }
        false
    }

    /// Clears a cell's remembered flag (after a collection traced it).
    #[inline]
    #[allow(clippy::needless_pass_by_ref_mut)] // Writes cell memory: needs the exclusive borrow.
    pub const fn forget(&mut self, g: Gc) {
        // SAFETY: as for `remember`.
        let h = unsafe { self.header(g).as_mut() };
        if h.kind != KIND_FREE {
            h.flags &= !REMEMBERED;
        }
    }

    /// Whether `g` names a live cell that is marked.
    #[cfg(test)]
    #[inline]
    pub const fn is_marked(&self, g: Gc) -> bool {
        // SAFETY: a readable, initialized header (invariants 1–3).
        let h = unsafe { self.header(g).as_ref() };
        h.kind != KIND_FREE && h.flags & MARK != 0
    }

    /// Marks the live cell `g` names; returns whether it was not marked before.
    #[cfg(test)]
    pub const fn mark(&self, g: Gc) -> bool {
        self.mark_shared(g, false) != KIND_FREE
    }

    /// The collector's mark: marks the live cell `g` names unless it is marked already,
    /// immortal, or (with `skip_old`, in a minor collection) old; returns its kind when it was
    /// marked now, [`KIND_FREE`] otherwise. One header read.
    ///
    /// It takes `&self` so the marker can mark a cell's children while it borrows the cell:
    /// it writes only the header, which no reference into the space covers (payload
    /// references start past it, and header references never outlive the call making them).
    #[inline]
    pub const fn mark_shared(&self, g: Gc, skip_old: bool) -> u32 {
        let header = self.header(g).as_ptr();
        let stop = if skip_old {
            MARK | IMMORTAL | SURVIVED
        } else {
            MARK | IMMORTAL
        };
        // SAFETY: a readable, initialized header (invariants 1–3), read and written through the
        // cage's raw pointer while no reference to it exists (see above).
        unsafe {
            let kind = (*header).kind;
            let flags = (*header).flags;
            if kind == KIND_FREE || flags & stop != 0 {
                return KIND_FREE;
            }
            (*header).flags = flags | MARK;
            kind
        }
    }

    /// The cell `g` names as the tracer sees it, with its size in bytes: one header read.
    #[inline]
    pub fn traced(&self, g: Gc) -> (Traced<'_>, usize) {
        let header = self.header(g);
        // SAFETY: a readable, initialized header (invariants 1–3); a payload of the kind the
        // header names follows it, borrowed for as long as `self` (as for `object`).
        unsafe {
            let (kind, flags) = {
                let h = header.as_ref();
                (h.kind, h.flags)
            };
            let granules = flags >> SIZE_SHIFT;
            let bytes = if granules != 0 {
                granules as usize * GRANULE
            } else {
                self.cell_bytes(g)
            };
            let payload = header.cast::<u8>().add(HEADER);
            let cell = match kind {
                KIND_OBJECT => Traced::Object(payload.cast::<Object>().as_ref()),
                KIND_ENV => Traced::Env(payload.cast::<Env>().as_ref()),
                KIND_ROPE => Traced::Rope(payload.cast::<RopeCell>().as_ref()),
                KIND_BIGINT => {
                    let digits = payload.cast::<BigInt>().as_ref().magnitude();
                    return (Traced::Leaf, bytes + size_of_val(digits));
                }
                _ => Traced::Leaf,
            };
            (cell, bytes)
        }
    }

    /// Takes over regions whose cells were copied in from elsewhere (a realm image), in
    /// region order from the cage's start, before this space allocated anything: each
    /// region's cells must have headers flagged `SURVIVED | IMMORTAL` with their size in
    /// granules above `SIZE_SHIFT` (0 for a large cell), and must be written to
    /// `base() + index * REGION_BYTES` after this call commits them.
    ///
    /// # Panics
    ///
    /// Panics if the space already holds regions, or a description is invalid.
    pub fn adopt_regions(&mut self, regions: &[AdoptRegion]) {
        let state = self.state.get_mut();
        assert!(state.regions.is_empty(), "adopt regions into a fresh space");
        let mut index = 0_u32;
        for r in regions {
            match *r {
                AdoptRegion::Empty => {
                    state.frontier(1);
                }
                AdoptRegion::Class {
                    cell_bytes,
                    bump,
                    live,
                } => {
                    let class = CLASSES
                        .iter()
                        .position(|&c| c == cell_bytes)
                        .expect("a size class");
                    assert!(bump as usize <= REGION_BYTES, "bump inside the region");
                    state.frontier(1);
                    state.commit(index, 1);
                    #[allow(clippy::cast_possible_truncation)] // 31 classes.
                    let used = Use::Class(class as u8);
                    state.regions[index as usize] = Region {
                        used,
                        state: RegionState::Active,
                        cell_bytes,
                        bump,
                        live,
                        unswept: false,
                        free_head: 0,
                        young: false,
                        listed: false,
                        immortal: true,
                    };
                }
                AdoptRegion::Large {
                    regions: span,
                    cell_bytes,
                } => {
                    state.frontier(span);
                    state.commit(index, span);
                    state.regions[index as usize] = Region {
                        used: Use::Large(span),
                        state: RegionState::Active,
                        cell_bytes,
                        bump: u32::try_from(FIRST_CELL + cell_bytes as usize)
                            .expect("large cell under 4 GiB"),
                        live: 1,
                        unswept: false,
                        free_head: 0,
                        young: false,
                        listed: false,
                        immortal: true,
                    };
                    for interior in index + 1..index + span {
                        state.regions[interior as usize].used = Use::Interior;
                        state.regions[interior as usize].immortal = true;
                    }
                    index += span;
                    continue;
                }
            }
            index += 1;
        }
        state.live = state.regions.iter().map(|r| r.live as usize).sum();
    }

    /// The live immortal cells (adopted image cells), whose children a major collection
    /// traces as roots.
    #[allow(clippy::needless_collect)] // The snapshot must not hold the state borrow.
    pub fn immortal_cells(&self) -> impl Iterator<Item = Gc> + use<> {
        let state = self.state.borrow();
        let cells: Vec<Gc> = (0..state.regions.len())
            .filter(|&i| state.regions[i].immortal && state.regions[i].used != Use::Interior)
            .flat_map(|i| state.boundaries(i))
            // Free cells an image kept in its regions (never reused) are skipped.
            // SAFETY: an adopted region's boundaries are initialized headers.
            .filter(|&g| unsafe { self.header(g).as_ref().kind } != KIND_FREE)
            .collect();
        drop(state);
        cells.into_iter()
    }

    /// The space's regions as a realm image keeps them (see [`Space::adopt_regions`]): each
    /// region's description, and the bytes of the regions holding cells (region index, bytes
    /// from the region's start to its last cell's end), with every live cell's header flagged
    /// `SURVIVED | IMMORTAL` (marks and barrier bits cleared, size kept). Free cells are copied
    /// as they are; an adopting space never reuses them. `None` while a sweep is pending.
    #[must_use]
    pub fn export_regions(&self) -> Option<ExportedRegions> {
        if !self.exportable() {
            return None;
        }
        let state = self.state.borrow();
        let mut regions = Vec::with_capacity(state.regions.len());
        let mut copies = Vec::new();
        let mut index = 0;
        while index < state.regions.len() {
            let region = state.regions[index];
            let (description, len, span) = match (region.state, region.used) {
                (RegionState::Active, Use::Class(_)) => (
                    AdoptRegion::Class {
                        cell_bytes: region.cell_bytes,
                        bump: region.bump,
                        live: region.live,
                    },
                    region.bump as usize,
                    1,
                ),
                (RegionState::Active, Use::Large(span)) => (
                    AdoptRegion::Large {
                        regions: span,
                        cell_bytes: region.cell_bytes,
                    },
                    FIRST_CELL + region.cell_bytes as usize,
                    span as usize,
                ),
                _ => (AdoptRegion::Empty, 0, 1),
            };
            regions.push(description);
            if len > 0 {
                // The region's bytes as they are (padding included, which may be
                // uninitialized: kept as `MaybeUninit`, never read as bytes).
                let mut bytes: RegionBytes = Box::new_uninit_slice(len);
                // SAFETY: an active region's bytes up to its bump are committed (invariants
                // 1–3), and nothing writes them while `state` is borrowed; `bytes` holds `len`.
                unsafe {
                    bytes.as_mut_ptr().copy_from_nonoverlapping(
                        self.base
                            .as_ptr()
                            .add(index * REGION_BYTES)
                            .cast_const()
                            .cast(),
                        len,
                    );
                }
                #[allow(clippy::cast_possible_truncation)] // Region indexes fit 32 bits.
                for g in state.boundaries(index) {
                    let at = g.raw() as usize * GRANULE - index * REGION_BYTES;
                    assert!(at + HEADER <= len, "a cell header inside its region");
                    #[allow(clippy::cast_ptr_alignment)] // Read and written unaligned.
                    let header = bytes.as_mut_ptr().wrapping_add(at).cast::<Header>();
                    // SAFETY: every cell boundary holds an initialized header (invariant 1),
                    // copied in whole above; unaligned access, as the buffer is bytes.
                    unsafe {
                        let mut h = header.read_unaligned();
                        if h.kind != KIND_FREE {
                            h.flags = (h.flags & !((1 << SIZE_SHIFT) - 1)) | SURVIVED | IMMORTAL;
                            header.write_unaligned(h);
                        }
                    }
                }
                #[allow(clippy::cast_possible_truncation)] // Region indexes fit 32 bits.
                copies.push((index as u32, bytes));
            }
            index += span;
        }
        Some(ExportedRegions {
            base: self.base.as_ptr() as usize,
            regions: regions.into_boxed_slice(),
            copies: copies.into_boxed_slice(),
        })
    }

    /// Whether [`Space::export_regions`] can export the space now: every sweep finished.
    ///
    /// A space holding adopted cells (a copy of an image) exports them too: they are never
    /// swept, so a dead one keeps its payload, and everything it names stays live (its
    /// children are roots of every major collection). Its regions are never allocated into,
    /// so their bytes are as the adoption and later writes left them.
    #[must_use]
    pub fn exportable(&self) -> bool {
        let state = self.state.borrow();
        let pending =
            state.unswept.iter().any(|u| !u.is_empty()) || !state.unswept_large.is_empty();
        !pending && !state.regions.iter().any(|r| r.unswept)
    }

    /// Takes over a realm image's regions ([`Space::export_regions`]) in this fresh space:
    /// copies their bytes in at the same region indices, rewrites the copied cells' raw
    /// addresses into the exporting cage to this one ([`Space::relocate_cell`]), and writes
    /// each owned field in `owned` fresh, without dropping the copied bits. The cells are
    /// immortal (see [`Space::adopt_regions`]).
    ///
    /// Until the last owned field is written, copied cells still name the exporter's
    /// allocations. If anything panics before then, the copied cells are forgotten (their
    /// kinds set free, so nothing drops their payloads): a failed restore leaks, it never
    /// frees what is not its own.
    ///
    /// # Safety
    ///
    /// `image` must come from [`Space::export_regions`] in this process, and `owned` must
    /// list every field of its live cells that owns memory outside the cage: every other
    /// payload byte must be plain data, a cell handle or an address into the exporting cage.
    pub unsafe fn adopt_image(
        &mut self,
        image: &ExportedRegions,
        owned: &[(Gc, OwnedField)],
        codes: &[crate::object::ClosureCode],
        layouts: &[std::sync::Arc<crate::bytecode::EnvLayout>],
    ) {
        /// Forgets the adopted cells unless disarmed.
        struct Forget<'a>(&'a mut Space, bool);
        impl Drop for Forget<'_> {
            fn drop(&mut self) {
                if !self.1 {
                    self.0.forget_immortal_cells();
                }
            }
        }
        self.adopt_regions(&image.regions);
        let mut guard = Forget(self, false);
        let space = &mut *guard.0;
        let base = space.base.as_ptr();
        let extent = space.state.get_mut().regions.len() * REGION_BYTES;
        for (index, bytes) in &image.copies {
            let at = *index as usize * REGION_BYTES;
            assert!(at + bytes.len() <= extent, "image bytes inside its regions");
            // SAFETY: `adopt_regions` committed the region (its bytes fit, checked above), and
            // nothing else refers to the fresh space's memory yet.
            unsafe {
                base.add(at)
                    .copy_from_nonoverlapping(bytes.as_ptr().cast(), bytes.len());
            }
        }
        let (old, new) = (image.base, base as usize);
        let map = move |a: usize| {
            if (old..old + extent).contains(&a) {
                a - old + new
            } else {
                a
            }
        };
        for g in space.immortal_cells() {
            // SAFETY: the copied cells are live at their new place, and `map` sends every
            // address into the exporting cage to the same offset in this one (the caller's
            // contract: those are the only raw addresses in the payloads).
            unsafe { space.relocate_cell(g, &map) };
        }
        #[cfg(test)]
        assert!(
            !FAIL_MID_RESTORE.with(Cell::get),
            "a failure injected in the middle of a restore"
        );
        let mut codes = codes.iter();
        let mut layouts = layouts.iter();
        for (g, field) in owned {
            if matches!(field, OwnedField::EnvLayout) {
                let Some(layout) = layouts.next() else {
                    panic!("an environment without its layout");
                };
                let Some(e) = space.env_mut(*g) else {
                    panic!("a layout of a cell that is not an environment");
                };
                let e: *mut crate::heap::Env = e;
                // SAFETY: `e` is an adopted environment whose layout holds copied bits naming
                // the exporter's `Arc`: overwritten without being read or dropped.
                unsafe {
                    std::ptr::addr_of_mut!((*e).layout).write(Some(std::sync::Arc::clone(layout)));
                }
                continue;
            }
            let Some(o) = space.object_mut(*g) else {
                panic!("an owned field of a cell that is not an object");
            };
            let o: *mut Object = o;
            // SAFETY: `o` is an adopted object whose field holds copied bits aliasing the
            // exporter's allocation: it is overwritten without being read or dropped.
            unsafe { write_object_field(o, field, &mut codes) };
        }
        guard.1 = true;
    }
}

/// Writes an adopted object's owned field fresh ([`Space::adopt_image`]), taking a closure's
/// code from `codes`.
///
/// # Safety
///
/// `o` must be an adopted object whose `field` holds copied bits aliasing the exporter's
/// allocation, which are overwritten without being read or dropped.
unsafe fn write_object_field(
    o: *mut Object,
    field: &OwnedField,
    codes: &mut std::slice::Iter<'_, crate::object::ClosureCode>,
) {
    // SAFETY: the caller's contract.
    unsafe {
        match field {
            OwnedField::Dict(d) => {
                std::ptr::addr_of_mut!((*o).props).write(crate::object::Props::Dict(d.clone()));
            }
            OwnedField::NativeData(values) => {
                if let crate::object::ObjectKind::Native(n) = &mut (*o).kind {
                    std::ptr::addr_of_mut!(n.data).write(values.clone());
                } else {
                    panic!("native data of an object that is not a native function");
                }
            }
            OwnedField::Elements(elements) => {
                std::ptr::addr_of_mut!((*o).elements).write(elements.clone());
            }
            OwnedField::EnvLayout => {}
            OwnedField::Closure(class) => {
                let Some(code) = codes.next() else {
                    panic!("a closure without its code");
                };
                if let crate::object::ObjectKind::Function(c) = &mut (*o).kind {
                    crate::object::Closure::write_code(std::ptr::from_mut(&mut **c), code);
                    std::ptr::addr_of_mut!(c.class).write(class.clone());
                } else {
                    panic!("closure fields of an object that is not a closure");
                }
            }
            OwnedField::Collection(data, collection) => {
                let kind = collection.kind(Box::new((**data).clone()));
                std::ptr::addr_of_mut!((*o).kind).write(kind);
            }
            OwnedField::WeakRef(target) => {
                std::ptr::addr_of_mut!((*o).kind)
                    .write(crate::object::ObjectKind::WeakRef(Box::new(target.clone())));
            }
            OwnedField::Registry(data) => {
                std::ptr::addr_of_mut!((*o).kind).write(
                    crate::object::ObjectKind::FinalizationRegistry(Box::new((**data).clone())),
                );
            }
            OwnedField::BoundArgs(args) => {
                if let crate::object::ObjectKind::Bound(b) = &mut (*o).kind {
                    std::ptr::addr_of_mut!(b.args).write(args.clone());
                } else {
                    panic!("bound arguments of an object that is not a bound function");
                }
            }
            OwnedField::Promise(state) => {
                if let crate::object::ObjectKind::Promise(p) = &mut (*o).kind {
                    std::ptr::addr_of_mut!(p.state).write(state.clone());
                } else {
                    panic!("promise state of an object that is not a promise");
                }
            }
            OwnedField::RegExp {
                source,
                flags,
                units,
                flag_set,
            } => {
                // It compiled when the image's realm made it, and does again when used.
                let source_units = crate::string::ConstStr::from_slice(units);
                let pattern = crate::regexp::Pattern::new(source_units, *flag_set);
                std::ptr::addr_of_mut!((*o).kind).write(crate::object::ObjectKind::RegExp(
                    Box::new(crate::regexp::RegExpObject {
                        source: *source,
                        flags: *flags,
                        pattern: std::rc::Rc::new(pattern),
                        flag_set: *flag_set,
                    }),
                ));
            }
        }
    }
}

impl Space {
    /// Sets every adopted cell's kind free, so the space never drops (or traces) their
    /// payloads.
    fn forget_immortal_cells(&mut self) {
        for g in self.immortal_cells() {
            // SAFETY: an adopted cell's initialized header; its kind is the first field.
            unsafe { set_kind(self.header(g), KIND_FREE) };
        }
    }

    /// The cage's first byte (cell `g` lives at `base + g * 8`).
    #[must_use]
    pub const fn base(&self) -> NonNull<u8> {
        self.base
    }

    /// Rewrites the raw addresses in cell `g`'s payload after cells moved (the cell itself,
    /// or the slots, pair and kind-payload storage it points at): slot vectors, accessor
    /// pairs, inline kind payloads and environment bindings. `Gc` handles are not touched
    /// (they are cage offsets).
    ///
    /// # Safety
    ///
    /// `g` must be a live cell at its new place, and `map` must send every old address its
    /// payload points at to where those bytes now are.
    pub unsafe fn relocate_cell(&mut self, g: Gc, map: crate::heap::Relocate<'_>) {
        use crate::object::{ObjectKind, Props};
        if let Some(o) = self.object_mut(g) {
            // SAFETY: the caller's map covers the object's storage.
            unsafe {
                if let Props::Shaped(slots) = &mut o.props {
                    slots.relocate(map);
                }
                match &mut o.kind {
                    ObjectKind::Function(b) => b.relocate(map),
                    ObjectKind::Native(b) => b.relocate(map),
                    ObjectKind::Bound(b) => b.relocate(map),
                    ObjectKind::Promise(b) => b.relocate(map),
                    ObjectKind::Generator(b) => b.relocate(map),
                    ObjectKind::ForIn(b) => b.relocate(map),
                    _ => {}
                }
            }
        } else if let Some(e) = self.env_mut(g) {
            // SAFETY: as above.
            unsafe { e.slots.relocate(map) };
        }
    }

    /// Every allocated cell (free cells and dead ones of unswept regions included; see
    /// `is_live`), for heap checks.
    pub fn all_cells(&self) -> impl Iterator<Item = Gc> + use<> {
        self.every_boundary()
    }

    /// Sets whether the collection starting now is a minor one (after the previous sweep
    /// finished): liveness checks during it count old cells as live.
    pub fn set_minor(&mut self, minor: bool) {
        self.state.get_mut().minor = minor;
    }

    /// Every cell boundary, dead cells of unswept regions included (a snapshot of the region
    /// table).
    #[allow(clippy::needless_collect)] // The snapshot must not hold the state borrow.
    fn every_boundary(&self) -> impl Iterator<Item = Gc> + use<> {
        let state = self.state.borrow();
        let iters: Vec<_> = (0..state.regions.len())
            .map(|i| state.boundaries(i))
            .collect();
        iters.into_iter().flatten()
    }

    /// Every live cell boundary: in a region the lazy sweep has not reached, only marked cells
    /// are live.
    #[allow(clippy::needless_collect)] // The snapshot must not hold the state borrow.
    fn all_boundaries(&self) -> impl Iterator<Item = Gc> + '_ {
        let state = self.state.borrow();
        let iters: Vec<_> = (0..state.regions.len())
            .map(|i| (state.regions[i].unswept, state.boundaries(i)))
            .collect();
        iters
            .into_iter()
            .flat_map(move |(unswept, cells)| cells.filter(move |g| !unswept || self.is_live(*g)))
    }

    /// Starts the lazy sweep after a collection marked every live cell: regions are swept
    /// when the allocator next needs cells of their class (or by `finish_sweep`), so the pause
    /// ends with marking.
    pub fn begin_sweep(&mut self, live_cells: usize, minor: bool) {
        let state = self.state.get_mut();
        state.minor = minor;
        // Bump regions stay: `alloc_cell` bumps only once its class has no unswept region
        // left, so a bump region is swept before cells are bumped out of it again, and its
        // untouched tail is not abandoned for a fresh region after every collection.
        if !minor {
            state.alloc_region = [None; CLASSES.len()];
            for list in &mut state.free_regions {
                list.clear();
            }
        }
        for index in 0..state.regions.len() {
            let region = &mut state.regions[index];
            if region.state != RegionState::Active
                || region.used == Use::Interior
                || region.immortal
            {
                continue;
            }
            // A minor collection marked only young cells: regions without any keep their
            // state (older cells live on unmarked, free chains stay valid).
            if minor && !region.young {
                continue;
            }
            region.unswept = true;
            region.listed = false;
            region.free_head = 0;
            #[allow(clippy::cast_possible_truncation)] // Region indexes fit 32 bits.
            let r = index as u32;
            match region.used {
                Use::Class(class) => {
                    let class = class as usize;
                    // Nothing may be allocated from a region's free cells before it is swept.
                    if state.alloc_region[class] == Some(r) {
                        state.alloc_region[class] = None;
                    }
                    state.unswept[class].push(r);
                }
                Use::Large(_) => state.unswept_large.push(r),
                Use::Interior => {}
            }
        }
        if !minor {
            state.live = live_cells;
        }
    }
    /// Sweeps every region the lazy sweep has not reached (before the next collection marks).
    /// Returns the cells freed.
    pub fn finish_sweep(&mut self) -> usize {
        let base = self.base;
        let state = self.state.get_mut();
        let mut freed = 0;
        for class in 0..CLASSES.len() {
            while let Some(r) = state.unswept[class].pop() {
                freed += state.sweep_region(base, r as usize);
            }
        }
        for r in std::mem::take(&mut state.unswept_large) {
            freed += state.sweep_region(base, r as usize);
        }
        state.live = state.regions.iter().map(|r| r.live as usize).sum();
        freed
    }

    /// Every live object with its handle.
    pub fn objects(&self) -> impl Iterator<Item = (Gc, &Object)> + '_ {
        self.all_boundaries()
            .filter_map(|g| self.object(g).map(|o| (g, o)))
    }

    /// Decommits pooled (empty) memory beyond `retain` bytes, highest addresses first.
    pub fn trim(&mut self, retain: usize) {
        let state = self.state.get_mut();
        let mut pooled: Vec<(u32, u32)> = state
            .pooled
            .iter()
            .flatten()
            .map(|r| (*r, 1))
            .chain(state.large_free.iter().filter_map(|r| {
                let region = &state.regions[*r as usize];
                match (region.used, region.state) {
                    (Use::Large(n), RegionState::Pooled) => Some((*r, n)),
                    _ => None,
                }
            }))
            .collect();
        let mut held: usize = pooled.iter().map(|(_, n)| *n as usize * REGION_BYTES).sum();
        if held <= retain {
            return;
        }
        pooled.sort_unstable();
        while held > retain {
            let Some((index, count)) = pooled.pop() else {
                break;
            };
            state.decommit(index, count);
            held -= count as usize * REGION_BYTES;
            if let Use::Class(class) = state.regions[index as usize].used {
                let class = class as usize;
                state.pooled[class].retain(|r| *r != index);
                state.decommitted[class].push(index);
            }
        }
    }
}

/// Drops the payload of a cell of `kind` (strings own nothing).
///
/// # Safety
///
/// `payload` must point at an initialized payload of `kind` that is never used again.
unsafe fn drop_payload(kind: u32, payload: NonNull<u8>) {
    // SAFETY: the caller guarantees the payload's type and that it is dropped once.
    unsafe {
        match kind {
            // Most dead objects own nothing outside their cell: skip the field-by-field drop.
            KIND_OBJECT if !payload.cast::<Object>().as_ref().owns_memory() => {}
            KIND_OBJECT => payload.cast::<Object>().drop_in_place(),
            KIND_ENV => payload.cast::<Env>().drop_in_place(),
            KIND_BIGINT => payload.cast::<BigInt>().drop_in_place(),
            _ => {}
        }
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        for g in self.every_boundary() {
            let header = self.header(g);
            // SAFETY: live payloads are initialized and dropped exactly once here, before the
            // cage is released with the space.
            unsafe {
                let kind = header.as_ref().kind;
                if kind != KIND_FREE {
                    drop_payload(kind, header.cast::<u8>().add(HEADER));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! Safe-wrapper tests, small enough for Miri (`cargo miri test -p bmux_js heap::space`,
    //! where the cage is the `Heap` backend).

    use super::{CLASS_OF_GRANULES, CLASSES, GRANULE, REGION_BYTES, Space, SpaceOptions, State};
    use crate::heap::Env;
    use crate::object::{Object, ObjectKind};
    use crate::value::Val;

    fn space() -> Space {
        Space::new(SpaceOptions {
            protect_uncommitted: true,
            max_bytes: 64 << 20,
        })
    }

    fn env() -> Env {
        Env {
            slots: crate::heap::EnvSlots::EMPTY,
            parent: None,
            layout: None,
            with_object: None,
            extra_vars: None,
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
        let mut space = space();
        let o = space.alloc_object(Object::new(None, ObjectKind::Ordinary));
        let e = space.alloc_env(env(), 3, |_| Val::number(1.0));
        assert!(space.object(o).is_some());
        assert!(space.env(o).is_none(), "kind is checked");
        assert!(space.object(e).is_none());
        space.env_mut(e).unwrap().slots[2] = Val::TRUE;
        assert_eq!(space.env(e).unwrap().slots.len(), 3);
        assert_eq!(space.env(e).unwrap().slots[2].truthy_fast(), Some(true));
        let copy = space.alloc_env_copy(env(), e);
        assert_eq!(space.env(copy).unwrap().slots.len(), 3);
        assert_eq!(space.env(copy).unwrap().slots[2].truthy_fast(), Some(true));
        space.object_mut(o).unwrap().set_extensible(false);
        assert!(!space.object(o).unwrap().extensible());
        assert_eq!(space.live_cells(), 3);
        assert_ne!(o, e);
    }

    #[test]
    fn sweep_frees_unmarked_and_reuses_cells() {
        let mut space = space();
        let keep = space.alloc_env(env(), 1, |_| Val::number(1.0));
        let lose: Vec<_> = (0..10)
            .map(|_| space.alloc_env(env(), 2, |_| Val::number(1.0)))
            .collect();
        assert!(space.mark(keep));
        assert!(!space.mark(keep), "already marked");
        space.begin_sweep(1, false);
        assert_eq!(space.live_cells(), 1);
        let freed = space.finish_sweep();
        assert_eq!(freed, 10);
        assert_eq!(space.live_cells(), 1);
        assert!(!space.is_marked(keep), "sweep unmarks");
        for g in &lose {
            assert!(space.env(*g).is_none(), "freed cells read as free");
            assert!(!space.mark(*g));
        }
        let again = space.alloc_env(env(), 2, |_| Val::number(1.0));
        assert!(lose.contains(&again), "a freed cell is reused");
        assert_eq!(space.env(again).unwrap().slots.len(), 2);
    }

    #[test]
    fn collections_keep_bumping_the_same_region() {
        let mut space = space();
        let first = space.alloc_env(env(), 1, |_| Val::number(1.0));
        let committed = space.committed_bytes();
        for minor in [false, true, false] {
            // Everything stays live: no free cell, so the next cell comes from the bump region.
            for g in space.all_cells() {
                if space.env(g).is_some() {
                    space.mark(g);
                }
            }
            space.set_minor(minor);
            space.begin_sweep(space.live_cells(), minor);
            let next = space.alloc_env(env(), 1, |_| Val::number(1.0));
            assert_eq!(
                State::region_index(next),
                State::region_index(first),
                "a collection does not abandon the bump region's untouched tail"
            );
            space.finish_sweep();
        }
        assert_eq!(space.committed_bytes(), committed, "no region was added");
    }

    #[test]
    fn empty_regions_are_pooled_then_trimmed() {
        let mut space = space();
        let _cells: Vec<_> = (0..10_000)
            .map(|_| space.alloc_env(env(), 0, |_| Val::number(1.0)))
            .collect();
        let regions = space.state.borrow().regions.len();
        let committed = space.committed_bytes();
        assert!(committed > 2 * REGION_BYTES, "several regions");
        space.begin_sweep(0, false);
        space.finish_sweep();
        assert_eq!(space.live_cells(), 0);
        assert_eq!(
            space.committed_bytes(),
            committed,
            "empty regions stay pooled"
        );
        space.trim(REGION_BYTES);
        assert!(
            space.committed_bytes() <= 2 * REGION_BYTES,
            "pool trimmed to the budget"
        );
        // Regions come back from the pool and from the decommitted list, same class.
        let again: Vec<_> = (0..10_000)
            .map(|_| space.alloc_env(env(), 0, |_| Val::number(1.0)))
            .collect();
        assert!(again.iter().all(|g| space.env(*g).is_some()));
        assert_eq!(
            space.state.borrow().regions.len(),
            regions,
            "no region past the frontier"
        );
        assert_eq!(space.committed_bytes(), committed);
    }

    #[test]
    fn large_cells_get_spans_that_are_reused() {
        let mut space = space();
        let bytes = 40 * 1024;
        let g = space.state.borrow_mut().alloc_cell(space.base, bytes);
        assert!(space.object(g).is_none(), "reserved cells read as free");
        space.begin_sweep(0, false);
        space.finish_sweep();
        let h = space.state.borrow_mut().alloc_cell(space.base, bytes - 64);
        assert_eq!(g, h, "a freed span is reused by a cell that fits");
        let big = space
            .state
            .borrow_mut()
            .alloc_cell(space.base, 3 * REGION_BYTES);
        assert_ne!(big, g);
        space.begin_sweep(0, false);
        space.finish_sweep();
        space.trim(0);
        assert_eq!(space.committed_bytes(), 0, "everything returned");
    }

    #[test]
    fn strings_and_ropes() {
        let space = space();
        let units: Vec<u16> = "hello".encode_utf16().collect();
        let flat = space.alloc_str16(&units);
        let empty = space.alloc_str16(&[]);
        let rope_cell = space.alloc_rope(5, flat, empty);
        match space.string(flat) {
            Some(super::StrCell::Flat(head, u)) => {
                assert_eq!(head.len, 5);
                assert!(matches!(u, super::StrUnits::Utf16(x) if x == &units[..]));
            }
            _ => panic!("flat string"),
        }
        let narrow = space.alloc_str8(b"hello");
        let wide = space.alloc_str_parts(&[
            super::StrUnits::Latin1(b"he"),
            super::StrUnits::Utf16(&units[2..]),
        ]);
        let mixed = space.alloc_str_parts(&[
            super::StrUnits::Latin1(b"he"),
            super::StrUnits::Latin1(b"llo"),
        ]);
        assert_eq!(space.kind(narrow), super::KIND_STR8);
        assert_eq!(space.kind(mixed), super::KIND_STR8);
        assert_eq!(space.kind(wide), super::KIND_STR16);
        for g in [narrow, wide, mixed] {
            let Some(super::StrCell::Flat(_, u)) = space.string(g) else {
                panic!("flat string");
            };
            assert!(u.same_units(super::StrUnits::Utf16(&units)));
            assert_eq!(
                u.cmp_units(super::StrUnits::Latin1(b"hello")),
                std::cmp::Ordering::Equal
            );
        }
        match space.string(rope_cell) {
            Some(super::StrCell::Rope(rope)) => {
                assert_eq!(rope.left.get(), flat.raw());
                rope.flat.set(flat.raw());
            }
            _ => panic!("rope"),
        }
        assert!(space.object(flat).is_none());
        let big = space.alloc_bigint(crate::bigint::BigInt::from_i64(-42));
        assert_eq!(
            space.bigint(big).map(crate::bigint::BigInt::to_f64),
            Some(-42.0)
        );
    }

    #[test]
    fn slot_storage_inline_and_in_cells() {
        use crate::heap::PackedSlot;
        use crate::object::{Props, Slot};
        use crate::value::Val;
        let mut space = space();
        let g = space.alloc_object_inline(Object::new(None, ObjectKind::Ordinary), 2);
        {
            let o = space.object_mut(g).unwrap();
            let Props::Shaped(s) = &mut o.props else {
                panic!("shaped");
            };
            assert_eq!((s.len(), s.capacity(), s.cell_payload()), (0, 2, None));
            s.push(PackedSlot::data(Val::number(1.0)));
            s.push(PackedSlot::data(Val::number(2.0)));
            assert!(s.pop().is_some());
        }
        let grown = {
            let o = space.object(g).unwrap();
            let Props::Shaped(s) = &o.props else {
                panic!("shaped");
            };
            space.alloc_slots(s.as_slice(), 8)
        };
        assert_eq!((grown.len(), grown.capacity()), (1, 8));
        let payload = grown.cell_payload().expect("in a slots cell");
        assert_eq!(
            space.kind(space.cell_of_payload(payload.cast())),
            super::KIND_SLOTS
        );
        space.object_mut(g).unwrap().props = Props::Shaped(grown);
        let o = space.object(g).unwrap();
        let Props::Shaped(s) = &o.props else {
            panic!("shaped");
        };
        assert!(matches!(s.get(0), Some(Slot::Data(ref v)) if v.as_number() == Some(1.0)));
        let pair = space.alloc_accessor(None, Some(g));
        assert!(matches!(pair.unpack(), Slot::Accessor { get: None, set: Some(s) } if s == g));
        assert_eq!(
            space.kind(space.cell_of_payload(pair.pair().expect("an accessor"))),
            super::KIND_SLOTS
        );
        assert!(matches!(
            PackedSlot::plain(&Slot::LazyBuiltin(7)).unpack(),
            Slot::LazyBuiltin(7)
        ));
        assert!(matches!(
            PackedSlot::plain(&Slot::LazyAccessor(u32::MAX)).unpack(),
            Slot::LazyAccessor(u32::MAX)
        ));
        assert!(matches!(
            PackedSlot::plain(&Slot::LazyAccessor(9)).unpack(),
            Slot::LazyAccessor(9)
        ));
        assert!(matches!(
            PackedSlot::LAZY_PROTOTYPE.unpack(),
            Slot::LazyPrototype
        ));
    }

    #[test]
    fn cells_stay_small() {
        // An object cell is the 8-byte header plus a 48-byte object; growing it costs every
        // object on every page.
        assert_eq!(super::cell_bytes_of::<Object>(), 56);
        // Host objects keep their internal slot inline in the kind.
        assert_eq!(std::mem::size_of::<crate::object::ObjectKind>(), 16);
        assert_eq!(super::cell_bytes_of::<Env>(), 56);
    }

    #[test]
    fn objects_iterates_live_objects() {
        let space = space();
        let a = space.alloc_object(Object::new(None, ObjectKind::Ordinary));
        let _e = space.alloc_env(env(), 0, |_| Val::number(1.0));
        let b = space.alloc_object(Object::new(None, ObjectKind::Ordinary));
        let seen: Vec<_> = space.objects().map(|(g, _)| g).collect();
        assert_eq!(seen, vec![a, b]);
    }
    /// Moves cell `g` to a fresh cell of its size (a bitwise copy; the old cell becomes
    /// free without dropping its payload); returns the new cell and the old address range.
    fn move_cell(space: &Space, g: crate::value::Gc) -> (crate::value::Gc, std::ops::Range<usize>) {
        let bytes = space.cell_bytes(g);
        let new = space.cell(bytes);
        let old = space.header(g).as_ptr().cast::<u8>();
        let to = space.header(new).as_ptr().cast::<u8>();
        // SAFETY: two distinct cells of `bytes` bytes; the old one is retired without a drop,
        // so its payload has one owner (the copy).
        unsafe {
            std::ptr::copy_nonoverlapping(old, to, bytes);
            (*space.header(g).as_ptr()).kind = super::KIND_FREE;
        }
        let start = old as usize;
        (new, start..start + bytes)
    }

    #[test]
    fn relocated_cells_read_back() {
        use crate::heap::PackedSlot;
        use crate::object::{PromiseData, PromiseState, Props, Slot};
        let mut space = space();
        let target = space.alloc_object(Object::new(None, ObjectKind::Ordinary));
        let pair = space.alloc_accessor(Some(target), None);
        let o = space.alloc_object_payload(
            Object::new(None, ObjectKind::Ordinary),
            2,
            PromiseData {
                state: PromiseState::Pending {
                    fulfill: Vec::new(),
                    reject: Vec::new(),
                },
                handled: true,
            },
            ObjectKind::Promise,
        );
        if let Props::Shaped(s) = &mut space.object_mut(o).unwrap().props {
            s.push(PackedSlot::data(Val::number(7.0)));
            s.push(pair);
        }
        let e = space.alloc_env(env(), 3, |i| {
            Val::number(f64::from(u32::try_from(i).unwrap()))
        });
        let pair_cell = space.cell_of_payload(pair.pair().unwrap());
        // Move the object, the environment and the accessor pair's cell.
        let (o2, o_old) = move_cell(&space, o);
        let (e2, e_old) = move_cell(&space, e);
        let (p2, p_old) = move_cell(&space, pair_cell);
        let at = |g: crate::value::Gc| space.header(g).as_ptr() as usize;
        let moved = [(o_old, at(o2)), (e_old, at(e2)), (p_old, at(p2))];
        let map = |a: usize| {
            moved
                .iter()
                .find(|(range, _)| range.contains(&a))
                .map_or(a, |(range, to)| to + (a - range.start))
        };
        for g in [o2, e2] {
            // SAFETY: the moved cells and every cell they point at are covered by `map`.
            unsafe { space.relocate_cell(g, &map) };
        }
        let obj = space.object(o2).unwrap();
        let Props::Shaped(s) = &obj.props else {
            panic!("shaped");
        };
        assert!(matches!(s.get(0), Some(Slot::Data(v)) if v.as_number() == Some(7.0)));
        assert!(
            matches!(s.get(1), Some(Slot::Accessor { get: Some(t), set: None }) if t == target)
        );
        assert_eq!(
            space.cell_of_payload(s.as_slice()[1].pair().unwrap()),
            p2,
            "the accessor now names the moved pair cell"
        );
        assert!(matches!(&obj.kind, ObjectKind::Promise(p) if p.handled));
        let env = space.env(e2).unwrap();
        assert_eq!(env.slots.len(), 3);
        assert_eq!(env.slots[2].as_number(), Some(2.0));
    }

    #[test]
    fn adopted_immortal_regions_survive_collections() {
        let mut space = space();
        space.adopt_regions(&[
            super::AdoptRegion::Class {
                cell_bytes: 32,
                bump: u32::try_from(super::FIRST_CELL + 32).unwrap(),
                live: 1,
            },
            super::AdoptRegion::Empty,
        ]);
        let g = crate::value::Gc::from_raw(u32::try_from(super::FIRST_CELL / GRANULE).unwrap());
        // SAFETY: the adopted region is committed; write one one-byte string cell there.
        #[allow(clippy::cast_ptr_alignment)] // Cell payloads are 8-aligned.
        unsafe {
            let h = super::header_at(space.base(), g);
            h.as_ptr().write(super::Header {
                kind: super::KIND_STR8,
                flags: super::SURVIVED | super::IMMORTAL | ((32 / 8) << super::SIZE_SHIFT),
            });
            let head = h.as_ptr().cast::<u8>().add(super::HEADER);
            head.cast::<super::StrHead>().write(super::StrHead {
                len: 2,
                hash: std::cell::Cell::new(0),
            });
            head.add(std::mem::size_of::<super::StrHead>())
                .copy_from(b"hi".as_ptr(), 2);
        }
        assert!(!space.mark(g), "immortal cells are not marked");
        assert!(space.is_live(g));
        for minor in [false, true] {
            space.set_minor(minor);
            space.begin_sweep(0, minor);
            space.finish_sweep();
            assert!(matches!(
                space.string(g),
                Some(super::StrCell::Flat(_, super::StrUnits::Latin1(b"hi")))
            ));
        }
        assert_eq!(space.immortal_cells().collect::<Vec<_>>(), vec![g]);
        assert_eq!(space.cell_bytes(g), 32);
        // New cells still go to regions of their own.
        let fresh = space.alloc_str8(b"x");
        assert_ne!(super::State::region_index(fresh), 0);
    }
}
