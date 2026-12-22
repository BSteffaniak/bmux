//! Property slot storage: an object's shaped property values, eight bytes each.
//!
//! A [`SlotVec`] works like a `Vec<Slot>` whose buffer is in the heap's cage instead of a
//! `malloc` block (inline in the object's cell, or a slots cell of its own): allocation is a bump
//! or free-list pop, the collector frees it with its object, and it is sized from the
//! allocation site's history (slack tracking) rather than by doubling from scratch. The vector
//! exclusively owns its storage, the same way a `Vec` owns its buffer, so borrowing the object
//! borrows the slots.
//!
//! Each slot is a [`PackedSlot`]: a data property's value as it is (a NaN-boxed [`Val`]), and the
//! other kinds of [`Slot`] in two tags no value uses. An accessor pair does not fit eight bytes,
//! so it lives in a 16-byte pair cell (immutable: redefining an accessor makes a new pair) and the
//! slot holds the pair's address, so reading a slot never needs the heap.
//!
//! Growing needs the heap (a new cell), so it happens in [`crate::heap::Heap::reserve_slots`]
//! before an object is borrowed mutably; [`SlotVec::push`] only fills reserved capacity. Writing
//! an accessor needs its pair cell first ([`crate::heap::Heap::pack`]).

use std::ptr::NonNull;

use crate::object::Slot;
use crate::value::{Gc, Val};

const TAG_SHIFT: u32 = 48;
/// An accessor: the address of its pair cell's payload (user addresses fit 48 bits).
const TAG_ACCESSOR: u64 = 0xFFFE << TAG_SHIFT;
/// A lazy slot: `LazyPrototype` with bits 32 and 33 clear, `LazyBuiltin` with bit 32 set and
/// `LazyAccessor` with bit 33 set, either with its index in the low 32 bits (no address, so
/// relocation leaves them alone).
const TAG_LAZY: u64 = 0xFFFF << TAG_SHIFT;
const TAG_MASK: u64 = 0xFFFF << TAG_SHIFT;
const LAZY_BUILTIN: u64 = 1 << 32;
const LAZY_ACCESSOR: u64 = 1 << 33;

/// Maps a byte's old address to its new one, for relocating cells' raw internal pointers.
///
/// It covers a moved cell's old location and the cells it points at (see
/// [`crate::heap::Heap::relocate_cell`]); addresses outside any moved cell map to themselves.
pub type Relocate<'a> = &'a dyn Fn(usize) -> usize;

/// One shaped property's storage in eight bytes (see the module docs).
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct PackedSlot(u64);

impl PackedSlot {
    /// `LazyPrototype`.
    pub const LAZY_PROTOTYPE: Self = Self(TAG_LAZY);

    /// A data property's slot.
    #[inline]
    #[must_use]
    #[allow(clippy::needless_pass_by_value)] // Takes the value like `Slot::Data` does.
    pub const fn data(v: Val) -> Self {
        Self(v.bits())
    }

    /// The slot for `slot`, which must not be an accessor (those need a pair cell:
    /// [`crate::heap::Heap::pack`]).
    ///
    /// # Panics
    ///
    /// Panics for an accessor slot.
    #[must_use]
    pub fn plain(slot: &Slot) -> Self {
        match slot {
            Slot::Data(v) => Self(v.bits()),
            Slot::LazyPrototype => Self::LAZY_PROTOTYPE,
            Slot::LazyBuiltin(i) => Self(TAG_LAZY | LAZY_BUILTIN | u64::from(*i)),
            Slot::LazyAccessor(i) => Self(TAG_LAZY | LAZY_ACCESSOR | u64::from(*i)),
            Slot::Accessor { .. } => panic!("an accessor slot needs its pair cell"),
        }
    }

    /// An accessor slot over the pair cell payload at `pair`.
    ///
    /// # Safety
    ///
    /// `pair` must be the payload of a pair cell (two `Option<Gc>`, get then set) that lives as
    /// long as any slot holding it is traced.
    pub(super) unsafe fn accessor(pair: NonNull<[Option<Gc>; 2]>) -> Self {
        let addr = pair.as_ptr() as usize as u64;
        assert!(addr & TAG_MASK == 0, "pair cell addresses fit 48 bits");
        Self(TAG_ACCESSOR | addr)
    }

    /// The data value, if this is a data slot.
    #[inline]
    #[must_use]
    pub const fn as_data(self) -> Option<Val> {
        // The two special tags are the highest 16-bit tags: one comparison.
        if self.0 >= TAG_ACCESSOR {
            None
        } else {
            Some(Val::from_bits(self.0))
        }
    }

    /// The pair cell's payload, if this is an accessor slot (the collector marks the cell).
    #[must_use]
    pub const fn pair(self) -> Option<NonNull<u8>> {
        if self.0 & TAG_MASK == TAG_ACCESSOR {
            NonNull::new((self.0 & !TAG_MASK) as usize as *mut u8)
        } else {
            None
        }
    }

    /// Rewrites an accessor slot's pair address after the pair cell moved.
    ///
    /// # Safety
    ///
    /// `map` must send the pair's old address to where its bytes now are.
    pub(super) unsafe fn relocate(&mut self, map: Relocate<'_>) {
        if self.0 & TAG_MASK == TAG_ACCESSOR {
            let addr = map((self.0 & !TAG_MASK) as usize) as u64;
            assert!(addr & TAG_MASK == 0, "pair cell addresses fit 48 bits");
            self.0 = TAG_ACCESSOR | addr;
        }
    }

    /// The slot as a [`Slot`].
    #[inline]
    #[must_use]
    pub const fn unpack(self) -> Slot {
        match self.0 & TAG_MASK {
            TAG_ACCESSOR => {
                let pair = (self.0 & !TAG_MASK) as usize as *const [Option<Gc>; 2];
                // SAFETY: an accessor slot holds the address of a live pair cell's payload
                // (`accessor`): the slot is traced, so the cell lives while the slot does.
                let [get, set] = unsafe { pair.read() };
                Slot::Accessor { get, set }
            }
            TAG_LAZY if self.0 & LAZY_ACCESSOR != 0 => {
                #[allow(clippy::cast_possible_truncation)] // The index is the low 32 bits.
                let i = self.0 as u32;
                Slot::LazyAccessor(i)
            }
            TAG_LAZY if self.0 & LAZY_BUILTIN == 0 => Slot::LazyPrototype,
            TAG_LAZY => {
                #[allow(clippy::cast_possible_truncation)] // The index is the low 32 bits.
                let i = self.0 as u32;
                Slot::LazyBuiltin(i)
            }
            _ => Slot::Data(Val::from_bits(self.0)),
        }
    }
}

impl std::fmt::Debug for PackedSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.unpack().fmt(f)
    }
}

/// Shaped property values (see the module docs).
pub struct SlotVec {
    /// The slots (dangling while the capacity is 0).
    ptr: NonNull<PackedSlot>,
    len: u32,
    /// The capacity, with [`IN_CELL`] set when the slots are a slots cell's payload (the
    /// collector finds the cell from `ptr`) rather than inline in the object's cell.
    cap: u32,
}

/// [`SlotVec::cap`]'s flag for storage in a slots cell of its own.
const IN_CELL: u32 = 1 << 31;

impl SlotVec {
    /// An empty vector with no cell.
    pub const EMPTY: Self = Self {
        ptr: NonNull::dangling(),
        len: 0,
        cap: 0,
    };

    /// Wraps a fresh slots cell's payload of `cap` slots whose first `len` slots are
    /// initialized.
    ///
    /// # Safety
    ///
    /// `ptr` must be the payload of a live slots cell holding `cap` slots, of which the first
    /// `len` are initialized, and no other `SlotVec` may own that cell.
    pub(super) const unsafe fn from_cell(ptr: NonNull<PackedSlot>, len: u32, cap: u32) -> Self {
        assert!(cap < IN_CELL, "fewer than 2^31 slots");
        Self {
            ptr,
            len,
            cap: cap | IN_CELL,
        }
    }

    /// An empty vector over `cap` slots inside its object's own cell (inline slots).
    ///
    /// # Safety
    ///
    /// `ptr` must point at `cap` slots in the cell of the object that will own this vector,
    /// past its payload, that nothing else refers to.
    pub(super) const unsafe fn inline(ptr: NonNull<PackedSlot>, cap: u32) -> Self {
        Self { ptr, len: 0, cap }
    }

    /// Number of slots.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// Whether there are no slots.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Slots that fit without a new cell.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        (self.cap & !IN_CELL) as usize
    }

    /// The payload of the slots cell holding the slots, if they are in one (the collector
    /// marks that cell with the object).
    #[must_use]
    pub const fn cell_payload(&self) -> Option<NonNull<PackedSlot>> {
        if self.cap & IN_CELL == 0 {
            None
        } else {
            Some(self.ptr)
        }
    }

    /// The packed slots.
    #[must_use]
    pub const fn as_slice(&self) -> &[PackedSlot] {
        // SAFETY: the first `len` slots of the owned storage are initialized; it lives as long
        // as its object (the collector marks a slots cell through the object, and only this
        // vector refers to it), and the borrow of `self` covers it like a `Vec`'s buffer.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len as usize) }
    }

    const fn as_mut_slice(&mut self) -> &mut [PackedSlot] {
        // SAFETY: as for `as_slice`; `&mut self` makes the borrow exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len as usize) }
    }

    /// Iterates the slots.
    pub fn iter(&self) -> impl Iterator<Item = Slot> + '_ {
        self.as_slice().iter().map(|p| p.unpack())
    }

    /// Slot `i`.
    #[inline]
    #[must_use]
    pub fn get(&self, i: usize) -> Option<Slot> {
        self.as_slice().get(i).map(|p| p.unpack())
    }

    /// Slot `i`'s data value, if it is a data slot.
    #[inline]
    #[must_use]
    pub fn data(&self, i: usize) -> Option<Val> {
        self.as_slice().get(i).and_then(|p| p.as_data())
    }

    /// Replaces slot `i` (no effect past the end).
    #[inline]
    pub fn set(&mut self, i: usize, slot: PackedSlot) {
        if let Some(s) = self.as_mut_slice().get_mut(i) {
            *s = slot;
        }
    }

    /// Appends a slot into reserved capacity.
    ///
    /// # Panics
    ///
    /// Panics if the vector is full (`Heap::reserve_slots` was not called).
    pub fn push(&mut self, slot: PackedSlot) {
        assert!(
            (self.len as usize) < self.capacity(),
            "slot capacity not reserved"
        );
        // SAFETY: `len < cap`, so the slot is inside the owned storage; writing it initializes
        // it before `len` covers it.
        unsafe { self.ptr.as_ptr().add(self.len as usize).write(slot) };
        self.len += 1;
    }

    /// Removes the last slot.
    pub const fn pop(&mut self) -> Option<PackedSlot> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        // SAFETY: the slot was initialized and is no longer covered by `len`; it is plain data.
        Some(unsafe { self.ptr.as_ptr().add(self.len as usize).read() })
    }

    /// Rewrites the storage address and the accessor slots' pair addresses after cells moved
    /// (the owning object's cell, the slots cell, or pair cells).
    ///
    /// # Safety
    ///
    /// `map` must send every old address the vector refers to (its storage, its accessor
    /// pairs) to where those bytes now are, and the storage must be readable there.
    pub(super) unsafe fn relocate(&mut self, map: Relocate<'_>) {
        if self.capacity() == 0 {
            return;
        }
        // SAFETY: the caller's map gives the storage's new address, which holds the same
        // `cap` slots (of which `len` are initialized).
        self.ptr =
            unsafe { NonNull::new_unchecked(map(self.ptr.as_ptr() as usize) as *mut PackedSlot) };
        for slot in self.as_mut_slice() {
            // SAFETY: as above, for each accessor's pair.
            unsafe { slot.relocate(map) };
        }
    }

    /// Takes the slots out, leaving the vector empty (its cell becomes garbage).
    pub fn take(&mut self) -> Vec<Slot> {
        let out = self.iter().collect();
        *self = Self::EMPTY;
        out
    }
}

impl Default for SlotVec {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl std::fmt::Debug for SlotVec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

/// An environment's binding values, inline in its cell after the `Env` payload (exact size:
/// an environment's binding count is fixed when it is created).
pub struct EnvSlots {
    /// The values (dangling while `len` is 0).
    ptr: NonNull<Val>,
    len: u32,
}

impl EnvSlots {
    /// No bindings.
    pub const EMPTY: Self = Self {
        ptr: NonNull::dangling(),
        len: 0,
    };

    /// Wraps `len` initialized values inside the cell of the environment that will own them.
    ///
    /// # Safety
    ///
    /// `ptr` must point at `len` initialized values in the cell of the environment that owns
    /// this vector, past its payload, that nothing else refers to.
    pub(super) const unsafe fn inline(ptr: NonNull<Val>, len: u32) -> Self {
        Self { ptr, len }
    }
}

impl EnvSlots {
    /// Rewrites the values' address after the environment's cell moved.
    ///
    /// # Safety
    ///
    /// `map` must send the old address of the values to where they now are.
    pub(super) unsafe fn relocate(&mut self, map: Relocate<'_>) {
        if self.len != 0 {
            // SAFETY: the caller's map gives the values' new, initialized address.
            self.ptr =
                unsafe { NonNull::new_unchecked(map(self.ptr.as_ptr() as usize) as *mut Val) };
        }
    }
}

impl std::ops::Deref for EnvSlots {
    type Target = [Val];
    fn deref(&self) -> &[Val] {
        // SAFETY: `len` initialized values in the owning environment's cell (`inline`), which
        // lives as long as the environment; the borrow of `self` covers them like a `Vec`'s
        // buffer.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl std::ops::DerefMut for EnvSlots {
    fn deref_mut(&mut self) -> &mut [Val] {
        // SAFETY: as for `deref`; `&mut self` makes the borrow exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl std::fmt::Debug for EnvSlots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// A kind payload stored inline in its object's cell, past the object and its inline slots.
///
/// It is a `Box` whose storage is the cell (no `malloc`), freed with the cell. Like a `Box`, it
/// is the payload's only owner; unlike one it must stay in the object whose cell holds it.
pub struct CellBox<T> {
    ptr: NonNull<T>,
}

impl<T> CellBox<T> {
    /// Wraps an initialized payload inside the cell of the object that will own this box.
    ///
    /// # Safety
    ///
    /// `ptr` must point at an initialized `T` in the cell of the object that will own this box
    /// (and never move it to another object), past its payload, that nothing else refers to.
    pub(super) const unsafe fn inline(ptr: NonNull<T>) -> Self {
        Self { ptr }
    }
}

impl<T> CellBox<T> {
    /// Rewrites the payload's address after the owning object's cell moved.
    ///
    /// # Safety
    ///
    /// `map` must send the payload's old address to where it now is.
    pub(super) unsafe fn relocate(&mut self, map: Relocate<'_>) {
        // SAFETY: the caller's map gives the payload's new, initialized address.
        self.ptr = unsafe { NonNull::new_unchecked(map(self.ptr.as_ptr() as usize) as *mut T) };
    }
}

impl<T> std::ops::Deref for CellBox<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: an initialized `T` in the owning object's cell (`inline`), which lives as
        // long as the object; the borrow of `self` covers it like a `Box`'s.
        unsafe { self.ptr.as_ref() }
    }
}

impl<T> std::ops::DerefMut for CellBox<T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as for `deref`; `&mut self` makes the borrow exclusive.
        unsafe { self.ptr.as_mut() }
    }
}

impl<T> Drop for CellBox<T> {
    fn drop(&mut self) {
        // SAFETY: the box owns an initialized `T` (`inline`) and is dropped once, with its
        // object, while the cell's memory is still committed; the memory itself is the cell's.
        unsafe { self.ptr.drop_in_place() };
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for CellBox<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (**self).fmt(f)
    }
}
