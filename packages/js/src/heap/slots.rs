//! Property slot storage: an object's shaped property values in a cell of their own.
//!
//! A [`SlotVec`] works like a `Vec<Slot>` whose buffer is a slots cell in the heap's cage
//! instead of a `malloc` block: allocation is a bump or free-list pop, the collector frees it
//! with its object, and it is sized from the allocation site's history (slack tracking) rather
//! than by doubling from scratch. The vector exclusively owns its cell, the same way a `Vec`
//! owns its buffer, so borrowing the object borrows the slots.
//!
//! Growing needs the heap (a new cell), so it happens in [`crate::heap::Heap::reserve_slots`]
//! before an object is borrowed mutably; [`SlotVec::push`] only fills reserved capacity.

use std::ptr::NonNull;

use crate::object::Slot;
use crate::value::Val;

/// Shaped property values (see the module docs).
pub struct SlotVec {
    /// The slots (dangling while the capacity is 0).
    ptr: NonNull<Slot>,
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
    pub(super) const unsafe fn from_cell(ptr: NonNull<Slot>, len: u32, cap: u32) -> Self {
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
    pub(super) const unsafe fn inline(ptr: NonNull<Slot>, cap: u32) -> Self {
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
    pub const fn cell_payload(&self) -> Option<NonNull<Slot>> {
        if self.cap & IN_CELL == 0 {
            None
        } else {
            Some(self.ptr)
        }
    }

    /// The slots.
    #[must_use]
    pub const fn as_slice(&self) -> &[Slot] {
        // SAFETY: the first `len` slots of the owned cell are initialized; the cell lives as
        // long as its object (the collector marks it through the object, and only this vector
        // refers to it), and the borrow of `self` covers it like a `Vec`'s buffer.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len as usize) }
    }

    /// The slots, mutably.
    #[must_use]
    pub const fn as_mut_slice(&mut self) -> &mut [Slot] {
        // SAFETY: as for `as_slice`; `&mut self` makes the borrow exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len as usize) }
    }

    /// Iterates the slots.
    pub fn iter(&self) -> std::slice::Iter<'_, Slot> {
        self.as_slice().iter()
    }

    /// Slot `i`.
    #[must_use]
    pub fn get(&self, i: usize) -> Option<&Slot> {
        self.as_slice().get(i)
    }

    /// Slot `i`, mutably.
    pub fn get_mut(&mut self, i: usize) -> Option<&mut Slot> {
        self.as_mut_slice().get_mut(i)
    }

    /// Appends a slot into reserved capacity.
    ///
    /// # Panics
    ///
    /// Panics if the vector is full (`Heap::reserve_slots` was not called).
    pub fn push(&mut self, slot: Slot) {
        assert!(
            (self.len as usize) < self.capacity(),
            "slot capacity not reserved"
        );
        // SAFETY: `len < cap`, so the slot is inside the owned cell; writing it initializes
        // it before `len` covers it.
        unsafe { self.ptr.as_ptr().add(self.len as usize).write(slot) };
        self.len += 1;
    }

    /// Removes the last slot.
    pub const fn pop(&mut self) -> Option<Slot> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        // SAFETY: the slot was initialized and is no longer covered by `len`; `Slot` is plain
        // data, so reading it out leaves nothing to drop twice.
        Some(unsafe { self.ptr.as_ptr().add(self.len as usize).read() })
    }

    /// Takes the slots out, leaving the vector empty (its cell becomes garbage).
    pub fn take(&mut self) -> Vec<Slot> {
        let out = self.as_slice().to_vec();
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

impl<'a> IntoIterator for &'a SlotVec {
    type Item = &'a Slot;
    type IntoIter = std::slice::Iter<'a, Slot>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl std::ops::Index<usize> for SlotVec {
    type Output = Slot;
    fn index(&self, i: usize) -> &Slot {
        &self.as_slice()[i]
    }
}

impl std::ops::IndexMut<usize> for SlotVec {
    fn index_mut(&mut self, i: usize) -> &mut Slot {
        &mut self.as_mut_slice()[i]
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
