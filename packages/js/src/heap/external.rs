//! Memory that scripts size outside the cell heap, counted against the heap bound and for
//! collection pacing.
//!
//! Element buffers, sparse elements, dictionary properties, `Map` / `Set` tables and atoms are
//! `malloc`ed outside the cage (private elements are shaped slots, in the cage), by code that has no access to the heap
//! (an [`Object`](crate::object::Object)'s own methods). Each growth notes its bytes here, in a
//! per-thread counter, and the heap adds them to its allocation volume and live estimate until
//! the next collection, which measures the survivors' storage again
//! ([`super::external_size`]). A runtime runs on one thread at a time; when several share a
//! thread, a growth counts toward whichever collects or checks its bound first, which keeps
//! every bound conservative.
//!
//! The sizes here are the ones the collection's estimate uses, so the live estimate does not
//! jump at a collection: a vector's capacity, and two entries per entry of a B-tree map (its
//! nodes are at least half full).

use std::cell::Cell;
use std::mem::size_of;

thread_local! {
    static PENDING: Cell<usize> = const { Cell::new(0) };
}

/// What `malloc` adds to a block (its header and rounding, estimated): counted where blocks
/// are small.
pub const BLOCK: usize = 16;

/// Notes `bytes` of storage grown outside the cell heap.
#[inline]
pub fn note(bytes: usize) {
    PENDING.with(|p| p.set(p.get().saturating_add(bytes)));
}

/// Notes the growth of a vector of `T` from capacity `before` to `after` (nothing when it did
/// not grow).
#[inline]
pub fn note_vec<T>(before: usize, after: usize) {
    if after > before {
        note((after - before) * size_of::<T>());
    }
}

/// Bytes noted since the last [`take`].
#[inline]
#[must_use]
pub fn pending() -> usize {
    PENDING.with(Cell::get)
}

/// While it lives, storage noted on this thread is not counted: copies of storage some heap
/// already counts (a realm image's, made from a collected heap and counted by the heap it
/// is copied into) do not count again. Dropping it puts the count back as it was.
#[must_use = "notes are discarded until the guard drops"]
pub struct Unnoted(usize);

/// Starts discarding notes (see [`Unnoted`]).
pub fn unnoted() -> Unnoted {
    Unnoted(pending())
}

impl Drop for Unnoted {
    fn drop(&mut self) {
        PENDING.with(|p| p.set(self.0));
    }
}

/// Bytes noted since the last call, resetting the count (a collection measures them again).
pub fn take() -> usize {
    PENDING.with(|p| p.replace(0))
}

/// The bytes a B-tree map of `K` to `V` holds per entry (estimated).
#[must_use]
pub const fn btree_entry<K, V>() -> usize {
    2 * (size_of::<K>() + size_of::<V>())
}
