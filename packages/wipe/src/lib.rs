//! Wiping secret bytes from memory.
//!
//! Writes are volatile and followed by a compiler fence, so the optimizer cannot treat them as
//! dead stores to memory that is about to be released, nor move later code before them.

use std::ops::{Deref, DerefMut};
// A compiler fence orders only this thread's own writes for the optimizer; it synchronizes
// nothing between threads, so no schedule or weak-memory choice depends on it.
// simulation-safe: a compiler-only fence, no cross-thread synchronization
use std::sync::atomic::{Ordering, compiler_fence};

/// A value whose bytes can be overwritten with zeros.
pub trait Wipe {
    /// Overwrite every byte this value owns with zeros.
    fn wipe(&mut self);
}

/// Overwrite `len` bytes from `start` with zeros, in a way the optimizer keeps.
///
/// # Safety
/// `start` must be valid for writes of `len` bytes.
unsafe fn wipe_bytes(start: *mut u8, len: usize) {
    for offset in 0..len {
        // SAFETY: the caller guarantees `start..start + len` is writable.
        unsafe { start.add(offset).write_volatile(0) };
    }
    compiler_fence(Ordering::SeqCst);
}

impl Wipe for [u8] {
    fn wipe(&mut self) {
        // SAFETY: a mutable slice is writable over its whole length.
        unsafe { wipe_bytes(self.as_mut_ptr(), self.len()) };
    }
}

impl<const N: usize> Wipe for [u8; N] {
    fn wipe(&mut self) {
        self.as_mut_slice().wipe();
    }
}

impl<T: Wipe + ?Sized> Wipe for Box<T> {
    /// Wipe the boxed value in place; a boxed slice keeps its length.
    fn wipe(&mut self) {
        (**self).wipe();
    }
}

impl Wipe for Vec<u8> {
    /// Wipe the whole allocation, spare capacity included, and leave the vector empty with
    /// its allocation kept.
    fn wipe(&mut self) {
        self.clear();
        let spare = self.spare_capacity_mut();
        // SAFETY: the spare capacity is part of the vector's allocation and writable; writing
        // a byte through a `MaybeUninit<u8>` pointer initializes it.
        unsafe { wipe_bytes(spare.as_mut_ptr().cast(), spare.len()) };
    }
}

impl Wipe for String {
    /// Wipe the whole allocation, spare capacity included, and leave the string empty with
    /// its allocation kept.
    fn wipe(&mut self) {
        // SAFETY: the wipe leaves the vector empty, which is valid UTF-8.
        unsafe { self.as_mut_vec() }.wipe();
    }
}

/// A value wiped when it is dropped. It dereferences to the value.
pub struct WipeOnDrop<T: Wipe>(T);

impl<T: Wipe> WipeOnDrop<T> {
    /// Take ownership of `value`, to be wiped on drop.
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self(value)
    }
}

impl<T: Wipe> Deref for WipeOnDrop<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Wipe> DerefMut for WipeOnDrop<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Wipe> Drop for WipeOnDrop<T> {
    fn drop(&mut self) {
        self.0.wipe();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    const SECRET: u8 = 0xa5;

    /// Every byte of `vector`'s allocation, spare capacity included. Call only once all of it
    /// has been written (after a wipe), so every byte is initialized.
    fn allocation(vector: &Vec<u8>) -> Vec<u8> {
        // SAFETY: the allocation holds `capacity` bytes, all written by the caller's wipe.
        unsafe { std::slice::from_raw_parts(vector.as_ptr(), vector.capacity()) }.to_vec()
    }

    /// A vector of `len` secret bytes in an allocation of `capacity`, whose spare capacity
    /// also holds secret bytes (left behind by a truncation).
    fn secret_vector(len: usize, capacity: usize) -> Vec<u8> {
        let mut vector = Vec::with_capacity(capacity);
        vector.resize(vector.capacity(), SECRET);
        vector.truncate(len);
        vector
    }

    #[test]
    fn slices_arrays_and_boxes_are_wiped_in_place() {
        let mut array = [SECRET; 32];
        array[4..9].wipe();
        assert!(array[4..9].iter().all(|byte| *byte == 0));
        assert!(
            array[..4]
                .iter()
                .chain(&array[9..])
                .all(|byte| *byte == SECRET)
        );
        array.wipe();
        assert_eq!(array, [0; 32]);

        let mut boxed = vec![SECRET; 17].into_boxed_slice();
        boxed.wipe();
        assert_eq!(*boxed, [0; 17]);
    }

    #[test]
    fn vectors_are_emptied_and_wiped_across_their_spare_capacity() {
        let mut vector = secret_vector(10, 64);
        let (start, capacity) = (vector.as_ptr(), vector.capacity());
        vector.wipe();
        assert!(vector.is_empty());
        assert_eq!((vector.as_ptr(), vector.capacity()), (start, capacity));
        assert!(allocation(&vector).iter().all(|byte| *byte == 0));

        let mut unallocated = Vec::new();
        unallocated.wipe();
        assert!(unallocated.is_empty());
    }

    #[test]
    fn strings_are_emptied_and_wiped_across_their_spare_capacity() {
        let mut text = String::with_capacity(48);
        text.push_str("synthetic-private-input-that-is-long");
        text.truncate(9);
        let capacity = text.capacity();
        text.wipe();
        assert!(text.is_empty());
        assert_eq!(text.capacity(), capacity);
        let bytes = text.into_bytes();
        assert!(allocation(&bytes).iter().all(|byte| *byte == 0));
    }

    /// A secret vector that, when dropped (after its owner's wipe, before its allocation is
    /// released), records every byte of its allocation.
    struct Probe {
        bytes: Vec<u8>,
        seen: Rc<RefCell<Option<Vec<u8>>>>,
    }

    impl Wipe for Probe {
        fn wipe(&mut self) {
            self.bytes.wipe();
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            *self.seen.borrow_mut() = Some(allocation(&self.bytes));
        }
    }

    #[test]
    fn wipe_on_drop_wipes_the_whole_allocation_before_it_is_released() {
        let seen = Rc::new(RefCell::new(None));
        let mut guarded = WipeOnDrop::new(Probe {
            bytes: secret_vector(20, 40),
            seen: Rc::clone(&seen),
        });
        guarded.bytes.push(SECRET);
        assert_eq!(guarded.bytes.len(), 21);
        drop(guarded);
        let seen = seen.borrow_mut().take().expect("the probe was dropped");
        assert!(seen.len() >= 40);
        assert!(seen.iter().all(|byte| *byte == 0));
    }
}
