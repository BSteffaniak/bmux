//! Indexed-property storage in one word.
//!
//! [`Elements`] is a tagged pointer: zero for no elements, a [`DenseVec`] buffer for dense
//! elements, or (low bit set) a boxed sparse map. Every object carries element storage and most
//! have none, so the 24-byte `Vec` plus enum tag this replaces was a third of every object. A
//! [`DenseVec`] keeps its length, capacity and elements kind in its buffer's head, `malloc`ed
//! like a `Vec`'s buffer. Code reads and changes elements through the [`ElemsRef`] /
//! [`ElemsMut`] views and [`DenseVec`]'s accessors (never a slice: elements are not all
//! [`Val`]s in memory).
//!
//! # Elements kinds
//!
//! A dense buffer stores its values in one of two widths, recorded in its head:
//!
//! - **compact** (the start): 4 bytes per value, [`Val::to_compact`]'s code. It holds 31-bit
//!   integers, object and string handles under `2^30 - 4`, `undefined`, `null`, the booleans
//!   and holes: the small-integer kind, and the generic kind of almost every page's arrays.
//! - **wide**: today's 8-byte [`Val`], for everything else (the double kind, and generic
//!   elements holding a fraction, -0, NaN, a large integer, a symbol or a `BigInt`). The first
//!   store compact cannot encode converts the buffer once, in place, and it never narrows
//!   back (only an emptied and trimmed buffer starts over as compact).
//!
//! Either width is packed or holey: a buffer that ever held a hole (an elision, a gap filled
//! by a store past the end, a deletion) is marked holey for good.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error, realloc};
use std::collections::BTreeMap;
use std::ptr::NonNull;

use crate::object::Slot;
use crate::shape::Attrs;
use crate::value::{Val, Value};

/// Sparse or attribute-carrying elements.
pub type Sparse = BTreeMap<u32, (Slot, Attrs)>;

/// A dense buffer's head; `cap` value slots follow it, the first `len` holding the values.
///
/// `cap`'s top bits are flags ([`SHIFTED`], [`WIDE`], [`HOLEY`]); the capacity is the rest.
/// [`DenseVec::shift`] takes the first value in constant time by moving the head one slot
/// forward over it: the values always start right after the head. A head that has moved has
/// [`SHIFTED`] set, and the 4 bytes before it hold how many slots it moved (the buffer starts
/// that many slots earlier). Heads are 4-aligned (compact slots are 4 bytes); a wide buffer's
/// heads stay 8-aligned, so its values are.
#[repr(C)]
struct Head {
    len: u32,
    cap: u32,
}

const HEAD: usize = std::mem::size_of::<Head>();
/// The `cap` flag of a head that has moved (see [`Head`]).
const SHIFTED: u32 = 1 << 31;
/// The `cap` flag of a wide buffer (8-byte [`Val`]s; compact 4-byte codes without it).
const WIDE: u32 = 1 << 30;
/// The `cap` flag of a buffer that has held a hole.
const HOLEY: u32 = 1 << 29;
/// The most values in a vector whose buffer [`DenseVec::from_values`] takes over.
const ADOPTED: usize = 1024;
/// The kind flags, which every reallocation and move keeps.
const KIND: u32 = WIDE | HOLEY;
const FLAGS: u32 = SHIFTED | KIND;

/// The bytes of one value slot.
const fn slot_size(wide: bool) -> usize {
    if wide { 8 } else { 4 }
}

/// Dense values with default attributes (writable, enumerable, configurable); [`Val::EMPTY`]
/// holes. A pointer to a buffer holding its length, capacity and kind (no buffer while empty
/// and never grown).
#[repr(transparent)]
pub struct DenseVec(Option<NonNull<Head>>);

impl DenseVec {
    /// No values, no buffer.
    pub const EMPTY: Self = Self(None);

    /// The most values a dense buffer holds (the capacity shares its word with the flags).
    /// Callers store past it as sparse elements: [`DenseVec::try_push`] refuses, and nothing
    /// else grows a buffer past it.
    pub const MAX_LEN: usize = (HOLEY - 1) as usize;

    fn layout(slots: usize, wide: bool) -> Layout {
        Layout::from_size_align(HEAD + slots * slot_size(wide), 8)
            .expect("element buffers stay under isize::MAX")
    }

    /// An empty vector with room for `cap` values (at most [`DenseVec::MAX_LEN`]).
    #[must_use]
    pub fn with_capacity(cap: usize) -> Self {
        let mut v = Self::EMPTY;
        if cap > 0 {
            v.regrow(cap.min(Self::MAX_LEN), false);
        }
        v
    }

    /// The head's length and flagged capacity word (zeros without a buffer).
    #[inline]
    const fn head(&self) -> (usize, u32) {
        match self.0 {
            None => (0, 0),
            // SAFETY: a buffer's head is initialized for its whole life.
            Some(p) => unsafe {
                let h = p.as_ref();
                (h.len as usize, h.cap)
            },
        }
    }

    /// Number of values.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.head().0
    }

    /// Whether there are no values.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Room for values without reallocating.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        (self.head().1 & !FLAGS) as usize
    }

    /// Whether the values are 8-byte [`Val`]s (the wide kind; see the module docs).
    #[must_use]
    pub const fn is_wide(&self) -> bool {
        self.head().1 & WIDE != 0
    }

    /// Whether the buffer never held a hole (the packed kinds; see the module docs).
    #[must_use]
    pub const fn is_packed(&self) -> bool {
        self.head().1 & HOLEY == 0
    }

    /// The `malloc` bytes of the buffer, for collection pacing.
    #[must_use]
    pub const fn heap_bytes(&self) -> usize {
        match self.0 {
            None => 0,
            Some(_) => HEAD + self.slots() * slot_size(self.is_wide()),
        }
    }

    /// Slots before the head (see [`Head`]).
    #[allow(clippy::cast_ptr_alignment)] // Heads and the word before them are 4-aligned.
    const fn front(&self) -> usize {
        match self.0 {
            None => 0,
            // SAFETY: a head with `SHIFTED` set has the front count in the 4 bytes before it,
            // inside the buffer.
            Some(p) => unsafe {
                if p.as_ref().cap & SHIFTED == 0 {
                    0
                } else {
                    p.as_ptr().cast::<u32>().sub(1).read() as usize
                }
            },
        }
    }

    /// The buffer's slots, the shifted-off front included (its allocation's layout).
    const fn slots(&self) -> usize {
        self.capacity() + self.front()
    }

    /// The start of the buffer.
    const fn base(&self) -> *mut u8 {
        match self.0 {
            None => std::ptr::null_mut(),
            // SAFETY: the buffer starts `front` slots before the head.
            Some(p) => unsafe {
                p.as_ptr()
                    .cast::<u8>()
                    .sub(self.front() * slot_size(self.is_wide()))
            },
        }
    }

    /// The first value slot (dangling without a buffer).
    const fn data(&self) -> *mut u8 {
        match self.0 {
            None => NonNull::<u64>::dangling().as_ptr().cast(),
            // SAFETY: the values follow the 8-byte head inside the buffer.
            Some(p) => unsafe { p.as_ptr().cast::<u8>().add(HEAD) },
        }
    }

    /// Value `i`, which must be initialized (`i < len`) in a buffer with flags `cap`.
    #[inline]
    #[allow(clippy::cast_ptr_alignment)] // Wide values are 8-aligned, compact codes 4.
    const unsafe fn read(&self, i: usize, cap: u32) -> Val {
        let d = self.data();
        // SAFETY: the caller's `i < len` puts the slot inside the buffer, initialized.
        unsafe {
            if cap & WIDE != 0 {
                d.cast::<Val>().add(i).read()
            } else {
                Val::from_compact(d.cast::<u32>().add(i).read())
            }
        }
    }

    /// Value `i`, if `i < len` (a hole reads as [`Val::EMPTY`]).
    #[inline]
    #[must_use]
    pub const fn get(&self, i: usize) -> Option<Val> {
        let (len, cap) = self.head();
        if i < len {
            // SAFETY: `i < len`.
            Some(unsafe { self.read(i, cap) })
        } else {
            None
        }
    }

    /// Whether value `i` exists and is not a hole (without decoding it).
    #[inline]
    #[must_use]
    #[allow(clippy::cast_ptr_alignment)] // Wide values are 8-aligned, compact codes 4.
    pub const fn has(&self, i: usize) -> bool {
        let (len, cap) = self.head();
        if i >= len {
            return false;
        }
        // SAFETY: `i < len`: the slot is inside the buffer, initialized.
        unsafe {
            if cap & WIDE == 0 {
                self.data().cast::<u32>().add(i).read() != 0
            } else {
                self.data().cast::<u64>().add(i).read() != Val::EMPTY.bits()
            }
        }
    }

    /// The last value.
    #[must_use]
    pub const fn last(&self) -> Option<Val> {
        match self.len() {
            0 => None,
            n => self.get(n - 1),
        }
    }

    /// The values in order.
    #[must_use]
    pub const fn iter(&self) -> Iter<'_> {
        Iter { v: self, i: 0 }
    }

    /// The values as a vector.
    #[must_use]
    pub fn to_vec(&self) -> Vec<Val> {
        self.iter().collect()
    }

    /// Marks the buffer holey (see the module docs).
    #[allow(clippy::needless_pass_by_ref_mut)] // Writes the buffer: needs exclusive access.
    const fn mark_holey(&mut self) {
        if let Some(mut p) = self.0 {
            // SAFETY: the head is initialized; `&mut self` is exclusive.
            unsafe { p.as_mut().cap |= HOLEY };
        }
    }

    /// Writes slot `i` (inside the buffer, below the capacity) when that needs no change of
    /// kind: a non-hole compact code into a compact buffer, or any value into a wide one
    /// (marking it holey for a hole). Returns false, writing nothing, otherwise. Does not
    /// change the length.
    #[inline]
    #[allow(clippy::cast_ptr_alignment)] // Wide values are 8-aligned, compact codes 4.
    fn store_fast(&mut self, i: usize, v: &Val, cap: u32) -> bool {
        if cap & WIDE == 0 {
            match v.to_compact() {
                Some(c) if c != 0 => {
                    // SAFETY: slot `i` is inside the buffer (the caller's contract).
                    unsafe { self.data().cast::<u32>().add(i).write(c) };
                    true
                }
                _ => false,
            }
        } else {
            if v.is_empty() {
                self.mark_holey();
            }
            // SAFETY: as above.
            unsafe { self.data().cast::<Val>().add(i).write(v.clone()) };
            true
        }
    }

    /// [`DenseVec::store_fast`]'s other cases: a hole into a compact buffer (marking it
    /// holey), or a value compact cannot encode (widening the buffer first).
    #[cold]
    #[inline(never)]
    #[allow(clippy::cast_ptr_alignment)] // Wide values are 8-aligned, compact codes 4.
    fn store_slow(&mut self, i: usize, v: Val) {
        if v.is_empty() {
            self.mark_holey();
            if !self.is_wide() {
                // SAFETY: slot `i` is inside the buffer (the caller's contract).
                unsafe { self.data().cast::<u32>().add(i).write(0) };
                return;
            }
        } else {
            self.widen();
        }
        // SAFETY: as above; the buffer is wide now.
        unsafe { self.data().cast::<Val>().add(i).write(v) };
    }

    /// Writes slot `i` (inside the buffer, below the capacity), widening the buffer first when
    /// the value has no compact code. Does not change the length.
    #[inline]
    fn store(&mut self, i: usize, v: Val) {
        let cap = self.head().1;
        if !self.store_fast(i, &v, cap) {
            self.store_slow(i, v);
        }
    }

    /// Converts the buffer to the wide kind (no change if it is wide).
    fn widen(&mut self) {
        if !self.is_wide() {
            self.regrow(self.capacity().max(4), true);
        }
    }

    /// Overwrites value `i`.
    ///
    /// # Panics
    ///
    /// Panics if `i` is out of bounds.
    #[inline]
    pub fn set(&mut self, i: usize, v: Val) {
        assert!(i < self.len(), "set index out of bounds");
        self.store(i, v);
    }

    /// Overwrites value `i` if it exists and is not a hole; returns whether it did.
    #[inline]
    #[allow(clippy::cast_ptr_alignment)] // Wide values are 8-aligned, compact codes 4.
    pub fn set_present(&mut self, i: usize, v: Val) -> bool {
        let present = self.has(i);
        if present && !self.store_fast(i, &v, self.head().1) {
            self.store_slow(i, v);
        }
        present
    }

    /// Calls `f` with each heap cell the values refer to (objects, strings, `BigInt`s).
    #[inline]
    #[allow(clippy::cast_ptr_alignment)] // Wide values are 8-aligned, compact codes 4.
    pub fn for_each_cell(&self, mut f: impl FnMut(crate::value::Gc)) {
        let (len, cap) = self.head();
        if cap & WIDE == 0 {
            // SAFETY: the first `len` codes are initialized.
            let codes = unsafe { std::slice::from_raw_parts(self.data().cast::<u32>(), len) };
            for &c in codes {
                if let Some(g) = Val::compact_cell(c) {
                    f(g);
                }
            }
        } else {
            // SAFETY: the first `len` values are initialized.
            let vals = unsafe { std::slice::from_raw_parts(self.data().cast::<Val>(), len) };
            for v in vals {
                if let Some(g) = v.as_cell() {
                    f(g);
                }
            }
        }
    }

    /// Moves the head and the values back to the start of the buffer.
    #[allow(clippy::cast_possible_truncation)] // Lengths stay under the 29-bit capacity.
    const fn unshift_front(&mut self) {
        let front = self.front();
        if front > 0 {
            let (len, cap) = self.head();
            let base = self.base();
            // SAFETY: both value ranges lie inside the buffer and values are plain data, so
            // the overlapping bitwise move leaves nothing to drop twice; the head's fields are
            // read before it is rewritten at the start (4-aligned like every head); `&mut
            // self` makes the buffer exclusive.
            #[allow(clippy::cast_ptr_alignment)]
            unsafe {
                std::ptr::copy(
                    self.data(),
                    base.add(HEAD),
                    len * slot_size(cap & WIDE != 0),
                );
                let head = base.cast::<Head>();
                head.write(Head {
                    len: len as u32,
                    cap: ((cap & !FLAGS) + front as u32) | (cap & KIND),
                });
                self.0 = Some(NonNull::new_unchecked(head));
            }
        }
    }

    /// Removes and returns the first value in constant time: the head moves one slot forward
    /// over it (a queue's `shift` would otherwise move every value each time).
    #[allow(clippy::cast_ptr_alignment, clippy::cast_possible_truncation)]
    pub fn shift(&mut self) -> Option<Val> {
        let (len, cap) = self.head();
        let p = self.0?;
        if len == 0 {
            return None;
        }
        let front = self.front();
        // SAFETY: value 0 is initialized and read before the new head (one slot forward,
        // inside the buffer since `cap >= len >= 1`) overwrites it, and the front count goes
        // in the 4 bytes before the new head, inside the old one; `&mut self` makes the
        // buffer exclusive. The new head is 4-aligned (8-aligned for wide slots).
        unsafe {
            let first = self.read(0, cap);
            let head = p
                .as_ptr()
                .cast::<u8>()
                .add(slot_size(cap & WIDE != 0))
                .cast::<Head>();
            head.write(Head {
                len: (len - 1) as u32,
                cap: ((cap & !FLAGS) - 1) | (cap & KIND) | SHIFTED,
            });
            head.cast::<u32>().sub(1).write(front as u32 + 1);
            self.0 = Some(NonNull::new_unchecked(head));
            Some(first)
        }
    }

    /// Makes the capacity exactly `cap` (at least the length, at most
    /// [`DenseVec::MAX_LEN`]), in the wide kind if `wide` or already wide; widening converts
    /// the values in place.
    #[allow(clippy::cast_possible_truncation)] // Capacities stay under `MAX_LEN`.
    fn regrow(&mut self, cap: usize, wide: bool) {
        self.unshift_front();
        let (len, flags) = self.head();
        let cap = cap.clamp(len, Self::MAX_LEN);
        let was_wide = flags & WIDE != 0;
        let wide = wide || was_wide;
        let new = Self::layout(cap, wide);
        let old_size = if self.0.is_some() {
            Self::layout(self.capacity(), was_wide).size()
        } else {
            0
        };
        super::external::note(new.size().saturating_sub(old_size));
        // SAFETY: a fresh allocation or a reallocation of this vector's own buffer with its
        // layout; the new size holds the head and `len` values of the new width (`cap >=
        // len`), so the old values (narrower or equal) are inside it; widening converts from
        // the last value down, and value `i`'s wide slot only covers compact slots `2i` and
        // `2i + 1`, already converted (or, for `i = 0`, read first); the head is written
        // before it is read; the 8-byte alignment covers both widths.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            let ptr = self.0.map_or_else(
                || alloc(new),
                |p| {
                    let old = Self::layout(self.capacity(), was_wide);
                    realloc(p.as_ptr().cast(), old, new.size())
                },
            );
            let Some(head) = NonNull::new(ptr.cast::<Head>()) else {
                handle_alloc_error(new);
            };
            if wide && !was_wide {
                let d = ptr.add(HEAD);
                for i in (0..len).rev() {
                    let v = Val::from_compact(d.cast::<u32>().add(i).read());
                    d.cast::<Val>().add(i).write(v);
                }
            }
            head.as_ptr().write(Head {
                len: len as u32,
                cap: cap as u32 | (flags & HOLEY) | if wide { WIDE } else { 0 },
            });
            self.0 = Some(head);
        }
    }

    #[allow(clippy::needless_pass_by_ref_mut)] // Writes the buffer: needs exclusive access.
    const fn set_len(&mut self, len: usize) {
        if let Some(mut p) = self.0 {
            #[allow(clippy::cast_possible_truncation)] // Never past the 29-bit capacity.
            // SAFETY: the head is initialized; `&mut self` is exclusive.
            unsafe {
                p.as_mut().len = len as u32;
            }
        }
    }

    /// The capacity a full buffer of `len` values grows to: double, at least 4, at most
    /// [`DenseVec::MAX_LEN`].
    const fn grown(len: usize) -> usize {
        let cap = if len < 2 { 4 } else { len * 2 };
        if cap > Self::MAX_LEN {
            Self::MAX_LEN
        } else {
            cap
        }
    }

    /// Appends a value, unless the vector holds [`DenseVec::MAX_LEN`] values already (the
    /// caller stores it as a sparse element instead); returns whether it did.
    #[inline]
    #[must_use]
    pub fn try_push(&mut self, v: Val) -> bool {
        let (len, cap) = self.head();
        if len < (cap & !FLAGS) as usize && self.store_fast(len, &v, cap) {
            self.set_len(len + 1);
            return true;
        }
        self.push_slow(v)
    }

    /// [`DenseVec::try_push`] into a full buffer, or of a value that changes the kind.
    #[cold]
    #[inline(never)]
    fn push_slow(&mut self, v: Val) -> bool {
        let (len, cap) = self.head();
        if len >= Self::MAX_LEN {
            return false;
        }
        if len == (cap & !FLAGS) as usize {
            let front = self.front();
            if front > 0 && front >= len {
                // Half the buffer or more is shifted-off room (a queue): reuse it in place.
                self.unshift_front();
            } else {
                // A value compact cannot encode widens with the growth (one reallocation).
                let wide = cap & WIDE != 0 || v.to_compact().is_none();
                self.regrow(Self::grown(len), wide);
            }
        }
        self.store(len, v);
        self.set_len(len + 1);
        true
    }

    /// Appends a value.
    ///
    /// # Panics
    ///
    /// Panics past [`DenseVec::MAX_LEN`] values (script-driven appends use
    /// [`DenseVec::try_push`]).
    pub fn push(&mut self, v: Val) {
        assert!(self.try_push(v), "fewer than 2^29 dense elements");
    }

    /// Removes the last value.
    pub const fn pop(&mut self) -> Option<Val> {
        let (len, cap) = self.head();
        if len == 0 {
            return None;
        }
        self.set_len(len - 1);
        // SAFETY: the value was initialized; values are plain data.
        Some(unsafe { self.read(len - 1, cap) })
    }

    /// Shortens the vector to `len` values (no effect if it is not longer).
    pub const fn truncate(&mut self, len: usize) {
        if len < self.len() {
            self.set_len(len);
        }
    }

    /// Removes and returns the value at `i`, shifting the rest down.
    ///
    /// # Panics
    ///
    /// Panics if `i` is out of bounds.
    pub fn remove(&mut self, i: usize) -> Val {
        let (len, cap) = self.head();
        assert!(i < len, "remove index out of bounds");
        if i == 0 {
            return self.shift().unwrap_or(Val::EMPTY);
        }
        // SAFETY: `i < len`; both ranges lie within the first `len` values; values are plain
        // data, so the bitwise move leaves nothing to drop twice.
        unsafe {
            let out = self.read(i, cap);
            let s = slot_size(cap & WIDE != 0);
            let d = self.data();
            std::ptr::copy(d.add((i + 1) * s), d.add(i * s), (len - i - 1) * s);
            self.set_len(len - 1);
            out
        }
    }

    /// Grows the vector to `len` values (at most [`DenseVec::MAX_LEN`]) with holes, or
    /// truncates it.
    #[allow(clippy::cast_ptr_alignment)] // Wide values are 8-aligned.
    pub fn resize_holes(&mut self, len: usize) {
        let old = self.len();
        let len = len.min(Self::MAX_LEN);
        if len <= old {
            self.truncate(len);
            return;
        }
        if len > self.capacity() {
            self.regrow(len.max(2 * old), false);
        }
        // SAFETY: `len <= cap`; each slot is written before `len` covers it (the compact hole
        // is the zero code).
        unsafe {
            if self.is_wide() {
                for i in old..len {
                    self.data().cast::<Val>().add(i).write(Val::EMPTY);
                }
            } else {
                self.data().add(old * 4).write_bytes(0, (len - old) * 4);
            }
        }
        self.mark_holey();
        self.set_len(len);
    }

    /// Stores `v` at `from..to` (`to` at most [`DenseVec::MAX_LEN`]), growing the vector to
    /// `to` values if it is shorter; `from` is at most the length (no holes are made).
    #[allow(clippy::cast_ptr_alignment)] // Wide values are 8-aligned, compact codes 4.
    pub fn fill(&mut self, from: usize, to: usize, v: &Val) {
        let to = to.min(Self::MAX_LEN);
        let len = self.len();
        if from >= to || from > len {
            return;
        }
        let code = if self.is_wide() { None } else { v.to_compact() };
        let wide = self.is_wide() || code.is_none();
        if to > self.capacity() || wide != self.is_wide() {
            self.regrow(to.max(self.capacity()), wide);
        }
        if v.is_empty() {
            self.mark_holey();
        }
        // SAFETY: `to <= cap`: every slot is inside the buffer; `from <= len`, so the slots up
        // to `to` are all initialized once `len` covers them.
        unsafe {
            match code {
                Some(c) => {
                    for i in from..to {
                        self.data().cast::<u32>().add(i).write(c);
                    }
                }
                None => {
                    for i in from..to {
                        self.data().cast::<Val>().add(i).write(v.clone());
                    }
                }
            }
        }
        if to > len {
            self.set_len(to);
        }
    }

    /// Lowers the capacity to `cap` (at least the length; no effect if it is not lower).
    pub fn shrink_to(&mut self, cap: usize) {
        if cap < self.capacity() {
            self.regrow(cap, false);
        }
    }

    /// Releases spare capacity.
    pub fn shrink_to_fit(&mut self) {
        if self.is_empty() {
            *self = Self::EMPTY;
        } else if self.slots() > self.len() {
            self.regrow(self.len(), false);
        }
    }

    /// The values of `values`, reusing its buffer when they fit (no new allocation): a `Value`
    /// is 16 bytes, so the head and the values in either width fit where the values were.
    ///
    /// # Panics
    ///
    /// Panics past [`DenseVec::MAX_LEN`] values ([`Elements::from_values`] makes those sparse).
    #[must_use]
    pub fn from_values(values: Vec<Value>) -> Self {
        const { assert!(std::mem::size_of::<Value>() == 2 * std::mem::size_of::<Val>()) };
        const { assert!(std::mem::align_of::<Value>() == 8 && !std::mem::needs_drop::<Value>()) };
        let len = values.len();
        let cap = values.capacity();
        assert!(len <= Self::MAX_LEN, "fewer than 2^29 dense elements");
        // A long vector's buffer, four times what compact values need, would be cut down at a
        // collection, leaving a hole nothing as long fits: a new buffer costs little next to
        // converting that many values.
        if len == 0 || cap > ADOPTED {
            return values.into_iter().map(Val::from).collect();
        }
        // The vector's buffer becomes element storage (see `heap::external`).
        super::external::note(cap * std::mem::size_of::<Value>());
        let mut values = std::mem::ManuallyDrop::new(values);
        let base = values.as_mut_ptr();
        // SAFETY: the buffer holds `cap` 16-byte values (8-aligned); its `16 * cap` bytes are
        // exactly a dense buffer of `4 * cap - 2` compact or `2 * cap - 1` wide slots after
        // the 8-byte head. Compact code `i` goes to byte `8 + 4 * i` and wide value `i` to
        // `8 + 8 * i`, both at or below where value `i` was (`16 * i`) for `i >= 1`, so
        // converting in increasing order never overwrites a value not yet read; value 0
        // (whose new place overlaps it) is read first. A value without a compact code at `k`
        // switches to wide: values `k..` convert upward the same way, never reaching the
        // codes below `8 + 4 * k`, then codes `k - 1` down to 0 widen as in `regrow`.
        // `Value` needs no drop, and the buffer's layout (size `16 * cap`, align 8) is the
        // dense layout of either slot count.
        #[allow(clippy::cast_ptr_alignment, clippy::cast_possible_truncation)]
        unsafe {
            let bytes = base.cast::<u8>();
            let d = bytes.add(HEAD);
            let first = Val::from(base.read());
            let mut holey = first.is_empty();
            let mut wide_from = None;
            match first.to_compact() {
                Some(c) => {
                    for i in 1..len {
                        let v = Val::from(base.add(i).read());
                        holey |= v.is_empty();
                        let Some(c) = v.to_compact() else {
                            wide_from = Some((i, v));
                            break;
                        };
                        d.cast::<u32>().add(i).write(c);
                    }
                    d.cast::<u32>().write(c);
                }
                None => wide_from = Some((0, first)),
            }
            let flags = if let Some((k, v)) = wide_from {
                d.cast::<Val>().add(k).write(v);
                for i in k + 1..len {
                    let v = Val::from(base.add(i).read());
                    holey |= v.is_empty();
                    d.cast::<Val>().add(i).write(v);
                }
                for i in (0..k).rev() {
                    let v = Val::from_compact(d.cast::<u32>().add(i).read());
                    d.cast::<Val>().add(i).write(v);
                }
                (2 * cap - 1) as u32 | WIDE
            } else {
                (4 * cap - 2) as u32
            };
            let head = bytes.cast::<Head>();
            head.write(Head {
                len: len as u32,
                cap: flags | if holey { HOLEY } else { 0 },
            });
            Self(Some(NonNull::new_unchecked(head)))
        }
    }

    /// Takes the values out, leaving the vector empty.
    pub fn take(&mut self) -> Vec<Val> {
        let out = self.to_vec();
        *self = Self::EMPTY;
        out
    }
}

impl<'a> IntoIterator for &'a DenseVec {
    type Item = Val;
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Iter<'a> {
        self.iter()
    }
}

/// [`DenseVec::iter`]'s iterator.
pub struct Iter<'a> {
    v: &'a DenseVec,
    i: usize,
}

impl Iterator for Iter<'_> {
    type Item = Val;

    #[inline]
    fn next(&mut self) -> Option<Val> {
        let v = self.v.get(self.i)?;
        self.i += 1;
        Some(v)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.v.len().saturating_sub(self.i);
        (n, Some(n))
    }
}

impl ExactSizeIterator for Iter<'_> {}

impl Drop for DenseVec {
    fn drop(&mut self) {
        if self.0.is_some() {
            // SAFETY: this vector's own buffer (from its start), allocated with this layout;
            // values need no drop.
            unsafe { dealloc(self.base(), Self::layout(self.slots(), self.is_wide())) };
        }
    }
}

impl Clone for DenseVec {
    /// A copy with no spare capacity, of the same kind.
    fn clone(&self) -> Self {
        self.slice(0, self.len())
    }
}

impl DenseVec {
    /// A copy of values `start..end` (clamped to the length), with no spare capacity, of the
    /// same kind.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)] // The length is under the 29-bit capacity.
    pub fn slice(&self, start: usize, end: usize) -> Self {
        let (len, cap) = self.head();
        let end = end.min(len);
        if start >= end {
            return Self::EMPTY;
        }
        let n = end - start;
        let size = slot_size(cap & WIDE != 0);
        let layout = Self::layout(n, cap & WIDE != 0);
        super::external::note(layout.size());
        // SAFETY: a fresh buffer of `n` slots of this width; the values (`start..end`, inside
        // the first `len`) are plain data, copied bytewise; the head is written before it is
        // read.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            let ptr = alloc(layout);
            let Some(head) = NonNull::new(ptr.cast::<Head>()) else {
                handle_alloc_error(layout);
            };
            std::ptr::copy_nonoverlapping(self.data().add(start * size), ptr.add(HEAD), n * size);
            head.as_ptr().write(Head {
                len: n as u32,
                cap: n as u32 | (cap & KIND),
            });
            Self(Some(head))
        }
    }
}

impl FromIterator<Val> for DenseVec {
    /// # Panics
    ///
    /// Panics past [`DenseVec::MAX_LEN`] values.
    fn from_iter<I: IntoIterator<Item = Val>>(iter: I) -> Self {
        let iter = iter.into_iter();
        let mut v = Self::with_capacity(iter.size_hint().0);
        for x in iter {
            v.push(x);
        }
        v
    }
}

impl std::fmt::Debug for DenseVec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// Indexed-property storage (see the module docs): one tagged word.
///
/// The word encodes a pointer, so the type is `Send` and `Sync` without saying so. A realm
/// image relies on that (`heap::image`): it keeps cloned element buffers that copies on any
/// thread clone again. That is sound only because every buffer is uniquely owned by its
/// `Elements` and cloning reads it alone: a buffer shared by several (copy-on-write, a
/// reference count, a cache) would need atomic counts or would make images decline.
pub struct Elements(usize);

// Keep the note above true: a field that is not `Send + Sync` (an `Rc`, a `Cell`) makes this
// fail to compile.
const _: () = {
    const fn shareable<T: Send + Sync>() {}
    shareable::<Elements>();
};

/// The tag of a sparse map pointer (buffer heads are 4-aligned, boxes 8-aligned).
const SPARSE: usize = 1;

/// Read access to [`Elements`].
pub enum ElemsRef<'a> {
    /// Dense values.
    Dense(&'a DenseVec),
    /// Sparse elements.
    Sparse(&'a Sparse),
}

/// Write access to [`Elements`].
pub enum ElemsMut<'a> {
    /// Dense values.
    Dense(&'a mut DenseVec),
    /// Sparse elements.
    Sparse(&'a mut Sparse),
}

impl Elements {
    /// No elements (dense).
    pub const EMPTY: Self = Self(0);

    /// Dense storage holding `v`.
    #[must_use]
    pub fn dense(v: DenseVec) -> Self {
        let v = std::mem::ManuallyDrop::new(v);
        Self(v.0.map_or(0, |p| p.as_ptr() as usize))
    }

    /// The elements of an array of `values`: dense, or sparse past [`DenseVec::MAX_LEN`] values.
    #[must_use]
    pub fn from_values(values: Vec<Value>) -> Self {
        if values.len() <= DenseVec::MAX_LEN {
            return Self::dense(DenseVec::from_values(values));
        }
        let m: Sparse = (0_u32..)
            .zip(values)
            .filter(|(_, v)| !v.is_empty())
            .map(|(i, v)| (i, (Slot::Data(Val::from(v)), crate::shape::WEC)))
            .collect();
        Self::sparse(Box::new(m))
    }

    /// Sparse storage holding `m`.
    #[must_use]
    pub fn sparse(m: Box<Sparse>) -> Self {
        Self(Box::into_raw(m) as usize | SPARSE)
    }

    /// Whether there are no elements and no storage for them (nothing to free).
    #[inline]
    #[must_use]
    pub const fn is_unallocated(&self) -> bool {
        self.0 == 0
    }

    /// Whether the elements are dense.
    #[inline]
    #[must_use]
    pub const fn is_dense(&self) -> bool {
        self.0 & SPARSE == 0
    }

    /// The elements, to read.
    #[inline]
    #[must_use]
    pub const fn view(&self) -> ElemsRef<'_> {
        if self.is_dense() {
            // SAFETY: an untagged word is a `DenseVec`'s pointer (or zero for none), and
            // `DenseVec` is a transparent `Option<NonNull<_>>` of the same size and layout.
            ElemsRef::Dense(unsafe { &*std::ptr::from_ref(self).cast::<DenseVec>() })
        } else {
            // SAFETY: a tagged word is a boxed map this storage owns.
            ElemsRef::Sparse(unsafe { &*((self.0 & !SPARSE) as *const Sparse) })
        }
    }

    /// The elements, to change.
    #[inline]
    #[must_use]
    pub const fn view_mut(&mut self) -> ElemsMut<'_> {
        if self.is_dense() {
            // SAFETY: as for `view`; `&mut self` is exclusive, and anything the `DenseVec`
            // writes back (a reallocated pointer) is again an untagged buffer pointer.
            ElemsMut::Dense(unsafe { &mut *std::ptr::from_mut(self).cast::<DenseVec>() })
        } else {
            // SAFETY: as for `view`.
            ElemsMut::Sparse(unsafe { &mut *((self.0 & !SPARSE) as *mut Sparse) })
        }
    }

    /// The dense values, if dense.
    #[inline]
    #[must_use]
    pub const fn dense_vec(&self) -> Option<&DenseVec> {
        match self.view() {
            ElemsRef::Dense(v) => Some(v),
            ElemsRef::Sparse(_) => None,
        }
    }

    /// The dense values, if dense, to change.
    #[inline]
    #[must_use]
    pub const fn dense_mut(&mut self) -> Option<&mut DenseVec> {
        match self.view_mut() {
            ElemsMut::Dense(v) => Some(v),
            ElemsMut::Sparse(_) => None,
        }
    }

    /// The sparse map, if sparse, to change.
    #[must_use]
    pub const fn sparse_mut(&mut self) -> Option<&mut Sparse> {
        match self.view_mut() {
            ElemsMut::Sparse(m) => Some(m),
            ElemsMut::Dense(_) => None,
        }
    }
}

impl Drop for Elements {
    fn drop(&mut self) {
        if self.is_dense() {
            // SAFETY: as in `view`: the word is a `DenseVec`, dropped once here.
            unsafe { std::ptr::from_mut(self).cast::<DenseVec>().drop_in_place() };
        } else {
            // SAFETY: a tagged word is a boxed map this storage owns, dropped once here.
            drop(unsafe { Box::from_raw((self.0 & !SPARSE) as *mut Sparse) });
        }
    }
}

impl Clone for Elements {
    fn clone(&self) -> Self {
        match self.view() {
            ElemsRef::Dense(v) => Self::dense(v.clone()),
            ElemsRef::Sparse(m) => Self::sparse(Box::new(m.clone())),
        }
    }
}

impl std::fmt::Debug for Elements {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.view() {
            ElemsRef::Dense(v) => f.debug_tuple("Dense").field(v).finish(),
            ElemsRef::Sparse(m) => f.debug_tuple("Sparse").field(m).finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DenseVec, Elements, ElemsMut, ElemsRef, Sparse};
    use crate::object::Slot;
    use crate::string::{JsBigInt, JsStr};
    use crate::value::{Atom, Gc, Val, Value};

    fn n(x: f64) -> Val {
        Val::number(x)
    }

    /// Values of every class: compact-encodable first, then the ones that widen.
    fn samples() -> (Vec<Val>, Vec<Val>) {
        let obj = |r| Val::object(Gc::from_raw(r));
        let s = |r| Val::string(JsStr(Gc::from_raw(r)));
        let compact = vec![
            n(0.0),
            n(1.0),
            n(-1.0),
            n(1_073_741_823.0),
            n(-1_073_741_824.0),
            Val::UNDEFINED,
            Val::NULL,
            Val::FALSE,
            Val::TRUE,
            Val::EMPTY,
            obj(1),
            obj((1 << 30) - 5),
            s(1),
            s((1 << 30) - 5),
        ];
        let wide = vec![
            n(0.5),
            n(-0.0),
            n(f64::NAN),
            n(f64::INFINITY),
            n(1_073_741_824.0),
            n(-1_073_741_825.0),
            n(4_294_967_296.0),
            obj((1 << 30) - 4),
            obj(u32::MAX),
            s(1 << 30),
            Val::from(Value::Symbol(Atom(7))),
            Val::from(Value::BigInt(JsBigInt(Gc::from_raw(9)))),
        ];
        (compact, wide)
    }

    #[test]
    fn compact_codes_round_trip() {
        let (compact, wide) = samples();
        for v in &compact {
            let c = v.to_compact().expect("encodable");
            assert_eq!(Val::from_compact(c).bits(), v.bits(), "{:#x}", v.bits());
        }
        for v in &wide {
            assert!(v.to_compact().is_none(), "{:#x}", v.bits());
        }
        assert_eq!(Val::EMPTY.to_compact(), Some(0));
    }

    fn bits(d: &DenseVec) -> Vec<u64> {
        d.iter().map(|v| v.bits()).collect()
    }

    fn model_bits(m: &[Val]) -> Vec<u64> {
        m.iter().map(Val::bits).collect()
    }

    /// Every transition: compact stays compact for every encodable value, and each value
    /// compact cannot encode widens it once, through each way a value gets in.
    #[test]
    fn kind_transitions() {
        let (compact, wide) = samples();
        let mut d: DenseVec = compact.iter().cloned().collect();
        assert!(!d.is_wide() && !d.is_packed(), "a hole among them");
        let packed: DenseVec = compact[..9].iter().cloned().collect();
        assert!(!packed.is_wide() && packed.is_packed());
        assert_eq!(bits(&d), model_bits(&compact));
        for w in &wide {
            type Op = fn(&mut DenseVec, Val);
            let ops: [Op; 3] = [
                |d, v| d.push(v),
                |d, v| d.set(0, v),
                |d, v| {
                    let mut e = DenseVec::with_capacity(8);
                    e.push(n(3.0));
                    e.push(v);
                    *d = e;
                },
            ];
            for op in ops {
                let mut e = packed.clone();
                let mut model = e.to_vec();
                op(&mut e, w.clone());
                assert!(e.is_wide(), "{:#x} widens", w.bits());
                if e.len() == 2 {
                    model = vec![n(3.0), w.clone()];
                } else if e.len() > model.len() {
                    model.push(w.clone());
                } else {
                    model[0] = w.clone();
                }
                assert_eq!(bits(&e), model_bits(&model));
                // Wide never narrows back, whatever is stored.
                e.set(0, n(1.0));
                e.push(n(2.0));
                e.shift();
                e.shrink_to_fit();
                assert!(e.is_wide());
            }
        }
        // Storing a hole marks a packed buffer holey, in either width.
        let mut p = packed;
        p.set(1, Val::EMPTY);
        assert!(!p.is_packed() && !p.is_wide());
        let mut q: DenseVec = std::iter::once(n(0.5)).collect();
        assert!(q.is_wide() && q.is_packed());
        q.resize_holes(4);
        assert!(!q.is_packed() && q.get(3).is_some_and(|v| v.is_empty()));
        // A shifted compact buffer widens correctly.
        for _ in 0..3 {
            d.shift();
        }
        let mut model = d.to_vec();
        d.push(n(0.25));
        model.push(n(0.25));
        assert!(d.is_wide());
        assert_eq!(bits(&d), model_bits(&model));
        // Emptied and trimmed, a buffer starts over compact.
        d.truncate(0);
        d.shrink_to_fit();
        d.push(n(1.0));
        assert!(!d.is_wide());
    }

    /// A small deterministic generator (xorshift).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % (n as u64)).unwrap_or(0)
        }
    }

    /// Random operation sequences against a `Vec<Val>` model, from each starting kind.
    #[test]
    #[allow(clippy::many_single_char_names)] // The vector, its model, a value.
    fn behaves_like_a_vec_of_values() {
        let (compact, wide) = samples();
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for round in 0..400 {
            let mut d = DenseVec::EMPTY;
            let mut m: Vec<Val> = Vec::new();
            // Most rounds stay compact for long stretches; some widen early.
            let wide_odds = [0, 2, 50][round % 3];
            for _ in 0..300 {
                let v = if rng.below(100) < wide_odds {
                    wide[rng.below(wide.len())].clone()
                } else {
                    compact[rng.below(compact.len())].clone()
                };
                let was_wide = d.is_wide();
                match rng.below(11) {
                    0..=3 => {
                        d.push(v.clone());
                        m.push(v);
                    }
                    4 if !m.is_empty() => {
                        let i = rng.below(m.len());
                        d.set(i, v.clone());
                        m[i] = v;
                    }
                    5 => assert_eq!(d.pop().map(|v| v.bits()), m.pop().map(|v| v.bits())),
                    6 => {
                        let a = d.shift().map(|v| v.bits());
                        let b = (!m.is_empty()).then(|| m.remove(0).bits());
                        assert_eq!(a, b);
                    }
                    7 if !m.is_empty() => {
                        let i = rng.below(m.len());
                        assert_eq!(d.remove(i).bits(), m.remove(i).bits());
                    }
                    8 => {
                        let len = rng.below(m.len() + 8);
                        d.resize_holes(len);
                        m.resize(len, Val::EMPTY);
                    }
                    9 => {
                        d.shrink_to_fit();
                        assert_eq!(d.capacity(), m.len());
                    }
                    10 => {
                        let c = d.clone();
                        assert_eq!(bits(&c), model_bits(&m));
                        if !m.is_empty() {
                            // (An empty copy has no buffer, so no kind.)
                            assert_eq!((c.is_wide(), c.is_packed()), (d.is_wide(), d.is_packed()));
                        }
                        d = c;
                    }
                    _ => {}
                }
                assert_eq!(d.len(), m.len());
                assert!(d.capacity() >= d.len());
                assert!(
                    !was_wide || d.is_wide() || d.capacity() == 0,
                    "never narrows"
                );
                if m.iter().any(Val::is_empty) {
                    assert!(!d.is_packed(), "holes are recorded");
                }
                if m.iter().any(|v| v.to_compact().is_none()) {
                    assert!(d.is_wide());
                }
                for (i, v) in m.iter().enumerate() {
                    assert_eq!(d.get(i).map(|v| v.bits()), Some(v.bits()));
                }
                assert!(d.get(m.len()).is_none());
                assert_eq!(d.last().map(|v| v.bits()), m.last().map(Val::bits));
            }
            assert_eq!(model_bits(&d.take()), model_bits(&m));
            assert!(d.is_empty());
        }
    }

    #[test]
    fn dense_behaves_like_a_vec() {
        let mut d = DenseVec::EMPTY;
        for i in 0..100 {
            d.push(n(f64::from(i)));
        }
        assert_eq!(d.len(), 100);
        assert_eq!(d.remove(0).as_number(), Some(0.0));
        assert_eq!(d.pop().and_then(|v| v.as_number()), Some(99.0));
        d.truncate(10);
        d.shrink_to_fit();
        assert_eq!((d.len(), d.capacity()), (10, 10));
        d.resize_holes(12);
        assert!(d.get(11).is_some_and(|v| v.is_empty()));
        let copy = d.clone();
        assert_eq!(d.take().len(), 12);
        assert_eq!(copy.len(), 12);
        assert_eq!(std::mem::size_of::<DenseVec>(), 8);
        assert_eq!(std::mem::size_of::<Elements>(), 8);
        let mut one = DenseVec::EMPTY;
        one.push(Val::TRUE);
        assert!(one.shift().is_some() && one.is_empty() && one.shift().is_none());
        // Compact values take half the bytes.
        let small: DenseVec = (0..64).map(|i| n(f64::from(i))).collect();
        let doubles: DenseVec = (0..64).map(|i| n(f64::from(i) + 0.5)).collect();
        assert_eq!(
            (small.heap_bytes(), doubles.heap_bytes()),
            (8 + 256, 8 + 512)
        );
    }

    /// A queue: shifting is constant time and pushing reuses the shifted-off room, in both
    /// widths and across a widening.
    #[test]
    fn queues_shift_in_constant_time() {
        for frac in [0.0, 0.5] {
            let mut q = DenseVec::EMPTY;
            for i in 0..64 {
                q.push(n(f64::from(i) + frac));
            }
            for i in 0..10_000 {
                assert_eq!(
                    q.shift().and_then(|v| v.as_number()),
                    Some(f64::from(i) + frac)
                );
                q.push(n(f64::from(i + 64) + frac));
                assert_eq!(q.len(), 64);
                assert!(q.slots() <= 256, "the buffer stays bounded");
                if i == 5_000 && frac == 0.0 {
                    // Widen mid-queue, with the head moved.
                    q.set(63, n(f64::from(i + 64)));
                }
            }
            assert_eq!(q.get(0).and_then(|v| v.as_number()), Some(10_000.0 + frac));
            q.shrink_to_fit();
            assert_eq!(
                (q.len(), q.capacity(), q.get(63).and_then(|v| v.as_number())),
                (64, 64, Some(10_063.0 + frac))
            );
        }
    }

    /// Growth stops at the dense limit: no capacity panics; past it, stores go sparse.
    #[test]
    fn growth_stops_at_the_limit() {
        let max = DenseVec::MAX_LEN;
        assert_eq!(max, (1 << 29) - 1);
        assert_eq!(DenseVec::grown(0), 4);
        assert_eq!(DenseVec::grown(1000), 2000);
        assert_eq!(DenseVec::grown(max / 2 + 1), max);
        assert_eq!(DenseVec::grown(max - 1), max);
        // Capacity requests past the limit clamp instead of panicking.
        assert_eq!(DenseVec::with_capacity(usize::MAX).capacity(), max);
        // A full buffer (its values never written or read: only the head is touched).
        let mut d = DenseVec::with_capacity(max);
        d.set_len(max);
        assert_eq!(d.len(), max);
        d.resize_holes(usize::MAX);
        assert!(!d.try_push(n(1.0)), "full at the limit");
        assert_eq!(d.len(), max);
        drop(d);
        // An object stores past the dense limit as a sparse element.
        let mut o = crate::object::Object::new(None, crate::object::ObjectKind::Ordinary);
        o.put_element(0, Slot::Data(n(1.0)), crate::shape::WEC);
        o.put_element(u32::MAX - 1, Slot::Data(n(2.0)), crate::shape::WEC);
        assert!(!o.elements.is_dense());
        assert_eq!(o.element_keys(), vec![0, u32::MAX - 1]);
    }

    #[test]
    fn adopts_a_value_buffer() {
        let (compact, wide) = samples();
        for n_vals in [1_usize, 2, 3, 17] {
            for wide_at in [None, Some(0), Some(1), Some(n_vals - 1)] {
                if wide_at.is_some_and(|k| k >= n_vals) {
                    continue;
                }
                let mut values: Vec<Value> = (0..n_vals)
                    .map(|i| compact[i % compact.len()].get())
                    .collect();
                if let Some(k) = wide_at {
                    values[k] = wide[k % wide.len()].get();
                }
                let model: Vec<u64> = values.iter().map(|v| Val::from(v).bits()).collect();
                let has_hole = values.iter().any(Value::is_empty);
                let d = DenseVec::from_values(values);
                assert_eq!(bits(&d), model);
                assert_eq!(d.is_wide(), wide_at.is_some());
                assert_eq!(d.is_packed(), !has_hole);
                assert!(d.capacity() >= n_vals);
            }
        }
        assert!(DenseVec::from_values(Vec::new()).is_empty());
        let e = Elements::from_values(vec![Value::Number(1.0)]);
        assert!(e.dense_vec().is_some_and(|d| d.len() == 1));
    }

    #[test]
    fn elements_switch_forms() {
        let mut e = Elements::dense((0..5).map(|i| n(f64::from(i))).collect());
        if let ElemsMut::Dense(d) = e.view_mut() {
            for i in 0..1000 {
                d.push(n(f64::from(i)));
            }
        }
        assert_eq!(e.dense_vec().map(DenseVec::len), Some(1005));
        let mut m = Sparse::new();
        m.insert(7, (Slot::Data(Val::TRUE), 0));
        e = Elements::sparse(Box::new(m));
        assert!(matches!(e.view(), ElemsRef::Sparse(m) if m.len() == 1));
        let c = e.clone();
        assert!(!c.is_dense());
        assert!(Elements::EMPTY.dense_vec().is_some_and(DenseVec::is_empty));
        // A shifted compact head (4-aligned, not 8) is still told apart from a sparse tag.
        let mut d: DenseVec = (0..8).map(|i| n(f64::from(i))).collect();
        d.shift();
        let e = Elements::dense(d);
        assert!(e.is_dense() && e.dense_vec().is_some_and(|d| d.len() == 7));
    }
}
