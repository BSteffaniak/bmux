//! Indexed-property storage in one word.
//!
//! [`Elements`] is a tagged pointer: zero for no elements, a [`DenseVec`] buffer for dense
//! elements, or (low bit set) a boxed sparse map. Every object carries element storage and most
//! have none, so the 24-byte `Vec` plus enum tag this replaces was a third of every object. A
//! [`DenseVec`] keeps its length and capacity in its buffer's head, `malloc`ed like a `Vec`'s
//! buffer. Code reads and changes elements through the [`ElemsRef`] / [`ElemsMut`] views.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error, realloc};
use std::collections::BTreeMap;
use std::ptr::NonNull;

use crate::object::Slot;
use crate::shape::Attrs;
use crate::value::{Val, Value};

/// Sparse or attribute-carrying elements.
pub type Sparse = BTreeMap<u32, (Slot, Attrs)>;

/// A dense buffer's head; `cap` values follow it.
#[repr(C)]
struct Head {
    len: u32,
    cap: u32,
}

const HEAD: usize = std::mem::size_of::<Head>();

/// Dense values with default attributes (writable, enumerable, configurable); [`Val::EMPTY`]
/// holes. A pointer to a buffer holding its length and capacity (no buffer while empty and
/// never grown).
#[repr(transparent)]
pub struct DenseVec(Option<NonNull<Head>>);

impl DenseVec {
    /// No values, no buffer.
    pub const EMPTY: Self = Self(None);

    fn layout(cap: usize) -> Layout {
        Layout::from_size_align(HEAD + cap * std::mem::size_of::<Val>(), 8)
            .expect("element buffers stay under isize::MAX")
    }

    /// An empty vector with room for `cap` values.
    #[must_use]
    pub fn with_capacity(cap: usize) -> Self {
        let mut v = Self::EMPTY;
        if cap > 0 {
            v.reserve_exact(cap);
        }
        v
    }

    /// Number of values.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        match self.0 {
            None => 0,
            // SAFETY: a buffer's head is initialized for its whole life.
            Some(p) => unsafe { p.as_ref().len as usize },
        }
    }

    /// Whether there are no values.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Room for values without reallocating.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        match self.0 {
            None => 0,
            // SAFETY: as for `len`.
            Some(p) => unsafe { p.as_ref().cap as usize },
        }
    }

    #[allow(clippy::cast_ptr_alignment)] // The buffer is 8-aligned and the head 8 bytes.
    const fn data(&self) -> *mut Val {
        match self.0 {
            None => NonNull::<Val>::dangling().as_ptr(),
            // SAFETY: the values follow the 8-byte head inside the buffer.
            Some(p) => unsafe { p.as_ptr().cast::<u8>().add(HEAD).cast::<Val>() },
        }
    }

    /// The values.
    #[inline]
    #[must_use]
    pub const fn as_slice(&self) -> &[Val] {
        // SAFETY: the first `len` values of the buffer are initialized (or there are none and
        // the pointer is dangling, which an empty slice allows); the borrow of `self` covers
        // the buffer as a `Vec`'s does.
        unsafe { std::slice::from_raw_parts(self.data(), self.len()) }
    }

    /// The values, mutably.
    #[inline]
    #[must_use]
    pub const fn as_mut_slice(&mut self) -> &mut [Val] {
        // SAFETY: as for `as_slice`; `&mut self` makes the borrow exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.data(), self.len()) }
    }

    /// Makes the capacity exactly `cap` (at least the length).
    fn reserve_exact(&mut self, cap: usize) {
        let len = self.len();
        let cap = cap.max(len);
        let cap32 = u32::try_from(cap).expect("fewer than 2^32 dense elements");
        let new = Self::layout(cap);
        let old = Self::layout(self.capacity());
        let old_size = if self.0.is_some() { old.size() } else { 0 };
        super::external::note(new.size().saturating_sub(old_size));
        // SAFETY: a fresh allocation or a reallocation of this vector's own buffer with its
        // layout; the head is written before it is read; the layout's 8-byte alignment covers
        // the head.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            let ptr = self.0.map_or_else(
                || alloc(new),
                |p| realloc(p.as_ptr().cast(), old, new.size()),
            );
            let Some(head) = NonNull::new(ptr.cast::<Head>()) else {
                handle_alloc_error(new);
            };
            head.as_ptr().write(Head {
                len: u32::try_from(len).unwrap_or(u32::MAX),
                cap: cap32,
            });
            self.0 = Some(head);
        }
    }

    #[allow(clippy::needless_pass_by_ref_mut)] // Writes the buffer: needs exclusive access.
    const fn set_len(&mut self, len: usize) {
        if let Some(mut p) = self.0 {
            #[allow(clippy::cast_possible_truncation)] // Never past the 32-bit capacity.
            // SAFETY: the head is initialized; `&mut self` is exclusive.
            unsafe {
                p.as_mut().len = len as u32;
            }
        }
    }

    /// Appends a value.
    pub fn push(&mut self, v: Val) {
        let len = self.len();
        if len == self.capacity() {
            // Array lengths stop at 2^32 - 1 (callers throw before that).
            self.reserve_exact((len * 2).clamp(4, u32::MAX as usize));
        }
        // SAFETY: `len < cap` after the reservation: the slot is inside the buffer.
        unsafe { self.data().add(len).write(v) };
        self.set_len(len + 1);
    }

    /// Removes the last value.
    pub const fn pop(&mut self) -> Option<Val> {
        let len = self.len();
        if len == 0 {
            return None;
        }
        self.set_len(len - 1);
        // SAFETY: the value was initialized and `len` no longer covers it; `Val` is plain data.
        Some(unsafe { self.data().add(len - 1).read() })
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
        let len = self.len();
        assert!(i < len, "remove index out of bounds");
        let out = self.as_slice()[i].clone();
        // SAFETY: both ranges lie within the first `len` values; `Val` is plain data, so the
        // bitwise move leaves nothing to drop twice.
        unsafe { std::ptr::copy(self.data().add(i + 1), self.data().add(i), len - i - 1) };
        self.set_len(len - 1);
        out
    }

    /// Grows the vector to `len` values, filling with `f` (or truncates).
    pub fn resize_with(&mut self, len: usize, mut f: impl FnMut() -> Val) {
        let old = self.len();
        if len <= old {
            self.truncate(len);
            return;
        }
        if len > self.capacity() {
            self.reserve_exact(len.max(old * 2));
        }
        for i in old..len {
            // SAFETY: `i < cap`; each slot is written before `len` covers it.
            unsafe { self.data().add(i).write(f()) };
        }
        self.set_len(len);
    }

    /// Releases spare capacity.
    /// Lowers the capacity to `cap` (at least the length; no effect if it is not lower).
    pub fn shrink_to(&mut self, cap: usize) {
        if cap < self.capacity() {
            self.reserve_exact(cap);
        }
    }

    pub fn shrink_to_fit(&mut self) {
        if self.is_empty() {
            *self = Self::EMPTY;
        } else if self.capacity() > self.len() {
            self.reserve_exact(self.len());
        }
    }

    /// The values of `values`, reusing its buffer: a `Value` is twice the size of a `Val`, so
    /// the head and the converted values fit where the values were (no new allocation).
    #[must_use]
    pub fn from_values(values: Vec<Value>) -> Self {
        const { assert!(std::mem::size_of::<Value>() == 2 * std::mem::size_of::<Val>()) };
        const { assert!(std::mem::align_of::<Value>() == 8 && !std::mem::needs_drop::<Value>()) };
        let len = values.len();
        let cap = values.capacity();
        if len == 0 || u32::try_from(2 * cap).is_err() {
            return values.into_iter().map(Val::from).collect();
        }
        // The vector's buffer becomes element storage (see `heap::external`).
        super::external::note(cap * std::mem::size_of::<Value>());
        let mut values = std::mem::ManuallyDrop::new(values);
        let base = values.as_mut_ptr();
        // SAFETY: the buffer holds `cap` 16-byte values (8-aligned); its `16 * cap` bytes are
        // exactly a dense buffer of `2 * cap - 1` values after the 8-byte head. Value `i`
        // moves to byte `8 + 8 * i`, at or below where value `i` was (`16 * i`) for `i >= 1`,
        // so converting in increasing order never overwrites a value not yet read; value 0
        // (whose new place overlaps it) is read first. `Value` needs no drop, and the buffer's
        // layout (size `16 * cap`, align 8) is the dense layout of `2 * cap - 1` values.
        #[allow(clippy::cast_ptr_alignment)] // Both are 8-aligned within the buffer.
        unsafe {
            let first = Val::from(base.read());
            let bytes = base.cast::<u8>();
            for i in 1..len {
                let v = Val::from(base.add(i).read());
                bytes.add(HEAD + 8 * i).cast::<Val>().write(v);
            }
            bytes.add(HEAD).cast::<Val>().write(first);
            let head = bytes.cast::<Head>();
            head.write(Head {
                len: u32::try_from(len).unwrap_or(u32::MAX),
                cap: u32::try_from(2 * cap - 1).unwrap_or(u32::MAX),
            });
            Self(Some(NonNull::new_unchecked(head)))
        }
    }

    /// Takes the values out, leaving the vector empty.
    pub fn take(&mut self) -> Vec<Val> {
        let out = self.as_slice().to_vec();
        *self = Self::EMPTY;
        out
    }
}

impl Drop for DenseVec {
    fn drop(&mut self) {
        if let Some(p) = self.0 {
            // SAFETY: this vector's own buffer, allocated with this layout; `Val` needs no
            // drop.
            unsafe { dealloc(p.as_ptr().cast(), Self::layout(self.capacity())) };
        }
    }
}

impl Clone for DenseVec {
    fn clone(&self) -> Self {
        self.as_slice().iter().cloned().collect()
    }
}

impl FromIterator<Val> for DenseVec {
    fn from_iter<I: IntoIterator<Item = Val>>(iter: I) -> Self {
        let iter = iter.into_iter();
        let mut v = Self::with_capacity(iter.size_hint().0);
        for x in iter {
            v.push(x);
        }
        v
    }
}

impl std::ops::Deref for DenseVec {
    type Target = [Val];
    fn deref(&self) -> &[Val] {
        self.as_slice()
    }
}

impl std::ops::DerefMut for DenseVec {
    fn deref_mut(&mut self) -> &mut [Val] {
        self.as_mut_slice()
    }
}

impl std::fmt::Debug for DenseVec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

/// Indexed-property storage (see the module docs): one tagged word.
pub struct Elements(usize);

/// The tag of a sparse map pointer (buffers and boxes are 8-aligned).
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
    use crate::value::Val;

    #[test]
    fn dense_behaves_like_a_vec() {
        let mut d = DenseVec::EMPTY;
        for i in 0..100 {
            d.push(Val::number(f64::from(i)));
        }
        assert_eq!(d.len(), 100);
        assert_eq!(d.remove(0).as_number(), Some(0.0));
        assert_eq!(d.pop().and_then(|v| v.as_number()), Some(99.0));
        d.truncate(10);
        d.shrink_to_fit();
        assert_eq!((d.len(), d.capacity()), (10, 10));
        d.resize_with(12, || Val::EMPTY);
        assert!(d[11].is_empty());
        let copy = d.clone();
        assert_eq!(d.take().len(), 12);
        assert_eq!(copy.len(), 12);
        assert_eq!(std::mem::size_of::<DenseVec>(), 8);
        assert_eq!(std::mem::size_of::<Elements>(), 8);
    }

    #[test]
    fn adopts_a_value_buffer() {
        use crate::value::Value;
        for n in [1_usize, 2, 3, 17] {
            let values: Vec<Value> = (0..n)
                .map(|i| Value::Number(f64::from(u32::try_from(i).unwrap())))
                .collect();
            let d = DenseVec::from_values(values);
            assert_eq!(d.len(), n);
            assert!(d.capacity() >= n);
            for (i, v) in d.iter().enumerate() {
                assert_eq!(v.as_number(), Some(f64::from(u32::try_from(i).unwrap())));
            }
        }
        assert!(DenseVec::from_values(Vec::new()).is_empty());
    }

    #[test]
    fn elements_switch_forms() {
        let mut e = Elements::dense((0..5).map(|i| Val::number(f64::from(i))).collect());
        if let ElemsMut::Dense(d) = e.view_mut() {
            for i in 0..1000 {
                d.push(Val::number(f64::from(i)));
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
    }
}
