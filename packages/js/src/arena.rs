//! A bump arena for the syntax tree: the parser allocates every node, list and decoded string of
//! a parse in it, and the whole tree goes away at once when the arena is reset.
//!
//! Only `Copy` values can be allocated (they need no destructor, so forgetting them is fine), the
//! arena hands out shared references for its lifetime, and its chunks are kept across resets so
//! a runtime that reuses one arena parses without allocator calls once the chunks have grown.
//! [`Arena::release`] rolls the arena back to a [`Mark`]: the parser uses it to drop the tree of
//! a lazily compiled function's body as soon as the function is checked.

use std::cell::{Cell, RefCell};
use std::mem::{align_of, size_of};
use std::ptr::NonNull;

/// The first chunk's size; each new chunk doubles the last (up to [`MAX_CHUNK`]).
const FIRST_CHUNK: usize = 64 * 1024;

/// The largest chunk made for small allocations (bigger requests get a chunk of their own size).
/// Small, so a big parse's unused tail is small too: chunks double from [`FIRST_CHUNK`] to this,
/// then a large tree takes several of this size.
const MAX_CHUNK: usize = 256 * 1024;

/// Chunks are aligned for any arena value.
const CHUNK_ALIGN: usize = 16;

/// One block of memory.
struct Chunk {
    ptr: NonNull<u8>,
    size: usize,
}

impl Chunk {
    fn new(size: usize) -> Self {
        let layout = std::alloc::Layout::from_size_align(size, CHUNK_ALIGN)
            .expect("arena chunk sizes are small");
        // SAFETY: the layout has a non-zero size.
        let ptr = unsafe { std::alloc::alloc(layout) };
        let Some(ptr) = NonNull::new(ptr) else {
            std::alloc::handle_alloc_error(layout);
        };
        Self { ptr, size }
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        let layout = std::alloc::Layout::from_size_align(self.size, CHUNK_ALIGN)
            .expect("arena chunk sizes are small");
        // SAFETY: allocated in `Chunk::new` with this layout.
        unsafe { std::alloc::dealloc(self.ptr.as_ptr(), layout) };
    }
}

/// A position in the arena to roll back to (see [`Arena::release`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    chunk: usize,
    used: usize,
}

/// The arena.
#[derive(Default)]
pub struct Arena {
    chunks: RefCell<Vec<Chunk>>,
    /// The chunk being filled (an index into `chunks`).
    current: Cell<usize>,
    /// Bytes used in the current chunk.
    used: Cell<usize>,
    /// Bytes in all chunks.
    reserved: Cell<usize>,
    /// The most bytes chunks may take before the parse is stopped ([`Arena::set_budget`]).
    budget: Cell<Option<usize>>,
    /// Skip data of the lazy functions parsed into this arena (see [`crate::parser::skip`]).
    skip: RefCell<Vec<u8>>,
    /// The front end's working buffers, kept between parses (see [`Spare`]).
    spare: RefCell<Spare>,
}

/// Buffers the lexer, parser and compiler keep between the parses that use one arena (a
/// runtime compiles every lazily compiled function with the same arena), so a parse after the
/// first allocates only what it keeps. Each is taken when a parse starts and given back, empty,
/// when it ends; one parse inside another (nothing does that today) just starts without them.
#[derive(Default)]
pub(crate) struct Spare {
    pub lexer: Option<std::rc::Rc<crate::lexer::Scratch>>,
    pub parser: Option<crate::parser::Parts<'static>>,
    pub compiler: Option<crate::compiler::Parts<'static>>,
}

/// Moves the buffer of `v` (emptied) to a vector of an element type with the same layout, in
/// practice the same type with another lifetime, so a buffer outlives the borrows its elements
/// held. The standard library collects a mapped `IntoIter` in place when the layouts match (a
/// test checks that it does); otherwise this costs one allocation later, nothing worse.
pub(crate) fn recycle<T, U>(mut v: Vec<T>) -> Vec<U> {
    v.clear();
    v.into_iter()
        .map(|_| -> U { unreachable!("the vector is empty") })
        .collect()
}

impl std::fmt::Debug for Arena {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Arena")
            .field("chunks", &self.chunks.borrow().len())
            .finish_non_exhaustive()
    }
}

impl Arena {
    /// An empty arena (no memory until the first allocation).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Limits the memory of the parse about to start: past `bytes` ([`None`]: no limit) it
    /// and what compiles its tree fail ([`crate::stack::exhaust`]).
    pub(crate) fn set_budget(&self, bytes: Option<usize>) {
        self.budget.set(bytes);
    }

    /// Counts a new chunk.
    fn charge(&self, bytes: usize) {
        self.reserved.set(self.reserved.get() + bytes);
        self.check_room(0);
    }

    /// Ends the parse when `bytes` more, held outside the arena, do not fit the budget.
    #[cold]
    pub(crate) fn check_room(&self, bytes: usize) {
        if self
            .budget
            .get()
            .is_some_and(|most| self.reserved.get() + bytes > most)
        {
            crate::stack::exhaust();
        }
    }

    /// Room for `size` bytes aligned to `align` (a power of two at most [`CHUNK_ALIGN`]).
    fn bump(&self, size: usize, align: usize) -> NonNull<u8> {
        debug_assert!(align <= CHUNK_ALIGN && align.is_power_of_two());
        let mut chunks = self.chunks.borrow_mut();
        loop {
            let i = self.current.get();
            if let Some(chunk) = chunks.get(i) {
                let start = (self.used.get() + align - 1) & !(align - 1);
                if start + size <= chunk.size {
                    self.used.set(start + size);
                    // SAFETY: `start + size` is within the chunk.
                    return unsafe { NonNull::new_unchecked(chunk.ptr.as_ptr().add(start)) };
                }
                // Move to the next chunk (kept from an earlier use when it is big enough).
                if let Some(next) = chunks.get(i + 1)
                    && next.size >= size
                {
                    self.current.set(i + 1);
                    self.used.set(0);
                    continue;
                }
                let grown = (chunk.size * 2).clamp(FIRST_CHUNK, MAX_CHUNK).max(size);
                self.charge(grown);
                chunks.insert(i + 1, Chunk::new(grown));
                self.current.set(i + 1);
                self.used.set(0);
                continue;
            }
            self.charge(FIRST_CHUNK.max(size));
            chunks.push(Chunk::new(FIRST_CHUNK.max(size)));
            self.current.set(chunks.len() - 1);
            self.used.set(0);
        }
    }

    /// Moves `value` into the arena.
    pub fn alloc<T: Copy>(&self, value: T) -> &T {
        const { assert!(align_of::<T>() <= CHUNK_ALIGN) };
        let p = self.bump(size_of::<T>(), align_of::<T>()).cast::<T>();
        // SAFETY: fresh, aligned room for a `T` that lives as long as `self` (chunks are never
        // freed while the arena is borrowed; `release` and `reset` take the caller's word or
        // `&mut self`).
        unsafe {
            p.as_ptr().write(value);
            &*p.as_ptr()
        }
    }

    /// Copies `items` into the arena.
    pub fn alloc_slice<T: Copy>(&self, items: &[T]) -> &[T] {
        const { assert!(align_of::<T>() <= CHUNK_ALIGN) };
        if items.is_empty() {
            return &[];
        }
        let p = self.bump(size_of_val(items), align_of::<T>()).cast::<T>();
        // SAFETY: as in `alloc`, room for `items.len()` values.
        unsafe {
            std::ptr::copy_nonoverlapping(items.as_ptr(), p.as_ptr(), items.len());
            std::slice::from_raw_parts(p.as_ptr(), items.len())
        }
    }

    /// Copies `text` into the arena.
    pub fn alloc_str(&self, text: &str) -> &str {
        let bytes = self.alloc_slice(text.as_bytes());
        // SAFETY: a copy of valid UTF-8.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }

    /// The skip buffer (see [`crate::parser::skip`]).
    pub(crate) fn skip(&self) -> std::cell::RefMut<'_, Vec<u8>> {
        self.skip.borrow_mut()
    }

    /// Starts the skip buffer with `bytes` (a lazily compiled function's skip data).
    pub(crate) fn set_skip(&self, bytes: Option<Box<[u8]>>) {
        let mut buf = self.skip.borrow_mut();
        match bytes {
            Some(b) => *buf = Vec::from(b),
            None => buf.clear(),
        }
    }

    /// A copy of `range` of the skip buffer, `None` when empty.
    pub(crate) fn skip_copy(&self, range: (u32, u32)) -> Option<Box<[u8]>> {
        let buf = self.skip.borrow();
        let bytes = buf.get(range.0 as usize..range.1 as usize)?;
        (!bytes.is_empty()).then(|| bytes.into())
    }

    /// `text` as UTF-16 in the arena.
    pub fn alloc_utf16(&self, text: &str) -> &[u16] {
        let len = if text.is_ascii() {
            text.len()
        } else {
            text.encode_utf16().count()
        };
        if len == 0 {
            return &[];
        }
        let p = self.bump(len * 2, align_of::<u16>()).cast::<u16>();
        // SAFETY: as in `alloc_slice`: room for `len` units, each written once below.
        unsafe {
            for (i, u) in text.encode_utf16().enumerate() {
                p.as_ptr().add(i).write(u);
            }
            std::slice::from_raw_parts(p.as_ptr(), len)
        }
    }

    /// The current position.
    #[must_use]
    pub const fn mark(&self) -> Mark {
        Mark {
            chunk: self.current.get(),
            used: self.used.get(),
        }
    }

    /// Rolls the arena back to `mark`, so the memory allocated since can be reused.
    ///
    /// # Safety
    ///
    /// Nothing allocated after `mark` may be used again: every reference into that memory must
    /// be gone (the parser releases a lazily compiled function's body, which nothing outside the
    /// body refers to).
    pub unsafe fn release(&self, mark: Mark) {
        debug_assert!(
            mark.chunk < self.current.get()
                || (mark.chunk == self.current.get() && mark.used <= self.used.get())
        );
        self.current.set(mark.chunk);
        self.used.set(mark.used);
    }

    /// Frees everything allocated, keeping the chunks for the next use.
    pub fn reset(&mut self) {
        self.current.set(0);
        self.used.set(0);
        let skip = self.skip.get_mut();
        skip.clear();
        // A big parse's skip buffer is not kept for the runtime's lifetime.
        if skip.capacity() > 64 * 1024 {
            skip.shrink_to_fit();
        }
        // Keep the first chunk only, so one big parse does not pin its memory for the
        // runtime's lifetime (keeping more was measured: it raised the pages' peaks more than
        // it saved in allocator calls).
        let chunks = self.chunks.get_mut();
        chunks.truncate(1);
        self.reserved.set(chunks.iter().map(|c| c.size).sum());
    }

    /// The front end's buffers kept between parses.
    pub(crate) fn spare(&self) -> std::cell::RefMut<'_, Spare> {
        self.spare.borrow_mut()
    }

    /// Bytes reserved in chunks.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.chunks.borrow().iter().map(|c| c.size).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::Arena;

    #[test]
    fn recycles_in_place() {
        let mut v: Vec<&str> = Vec::with_capacity(32);
        let text = String::from("x");
        v.push(&text);
        let ptr = v.as_ptr().cast::<u8>();
        let w: Vec<&'static str> = super::recycle(v);
        assert_eq!(w.capacity(), 32);
        assert_eq!(w.as_ptr().cast::<u8>(), ptr);
    }

    #[test]
    fn allocates_and_releases() {
        let mut arena = Arena::new();
        let num = arena.alloc(5_u64);
        let units = arena.alloc_slice(&[1_u16, 2, 3]);
        let text = arena.alloc_str("héllo");
        assert_eq!((*num, units, text), (5, &[1, 2, 3][..], "héllo"));
        let mark = arena.mark();
        for i in 0..100_000_u32 {
            let _ = arena.alloc(i);
        }
        // SAFETY: nothing allocated after the mark is used again.
        unsafe { arena.release(mark) };
        assert_eq!(arena.mark(), mark);
        let big = arena.alloc_slice(&vec![7_u8; 10 * 1024 * 1024]);
        assert_eq!(big.len(), 10 * 1024 * 1024);
        arena.reset();
        assert_eq!(*arena.alloc(9_u8), 9);
    }
}
