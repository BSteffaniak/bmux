//! String values and compile-time strings.
//!
//! [`JsStr`] is a JavaScript string value: a handle to an immutable string cell in its runtime's
//! heap (read through [`crate::heap::Heap`]'s string methods, created through the runtime's).
//! [`JsBigInt`] is the same for `BigInt` values. [`ConstStr`] is a reference-counted UTF-16
//! string that lives outside any heap: compiled code's literals and names, interned names and
//! symbol descriptions; the runtime turns it into a cell when a script uses it as a value.

use std::cmp::Ordering;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

/// A JavaScript string value: a handle to an immutable string cell in its runtime's heap.
///
/// It is meaningful only to the runtime whose heap holds the cell, and only while the cell is
/// reachable (rooted, or stored in a value the collector traces). Equality is not defined on
/// the handle: compare contents with [`crate::heap::Heap::str_eq`].
#[derive(Clone, Copy, Debug)]
pub struct JsStr(pub(crate) crate::value::Gc);

impl From<&Self> for JsStr {
    fn from(s: &Self) -> Self {
        *s
    }
}

/// A `BigInt` value: a handle to a `BigInt` cell (see [`JsStr`] for the rules).
#[derive(Clone, Copy, Debug)]
pub struct JsBigInt(pub(crate) crate::value::Gc);

/// A compile-time string: an immutable sequence of UTF-16 code units outside any heap.
///
/// It remembers the atom it was interned as in the last runtime that used it as a value
/// ([`ConstStr::cached_atom`]), so a literal in a loop costs one field read, not a hash.
///
/// Shared between threads: compiled code decoded once serves every runtime of the process
/// (J5). The remembered atom is tagged with its runtime's id, which a process never hands out
/// twice, and both are read and written as one word, so a runtime only ever reads back an atom
/// it stored itself; another runtime's entry is a miss.
#[derive(Clone)]
pub struct ConstStr(Arc<ConstData>);

struct ConstData {
    units: Units,
    /// `runtime id << 32 | atom` of the last runtime that interned this string; id 0 is none.
    /// One word, so a string's allocation stays in the 64-byte allocator class.
    atom: AtomicU64,
}

/// Code units up to this many are kept inline (names and short literals, most strings a
/// program has), so such a string is one allocation.
const INLINE: usize = 12;

enum Units {
    Inline(u8, [u16; INLINE]),
    Heap(Box<[u16]>),
}

impl Units {
    fn as_slice(&self) -> &[u16] {
        match self {
            Self::Inline(n, u) => &u[..usize::from(*n)],
            Self::Heap(b) => b,
        }
    }
}

impl ConstStr {
    /// Creates a string from code units.
    #[must_use]
    pub fn from_units(units: impl Into<Box<[u16]>>) -> Self {
        let units: Box<[u16]> = units.into();
        if units.len() <= INLINE {
            return Self::from_slice(&units);
        }
        Self(Arc::new(ConstData {
            units: Units::Heap(units),
            atom: AtomicU64::new(0),
        }))
    }

    /// Creates a string from borrowed code units.
    #[must_use]
    pub fn from_slice(units: &[u16]) -> Self {
        let units = if units.len() <= INLINE {
            let mut buf = [0; INLINE];
            buf[..units.len()].copy_from_slice(units);
            Units::Inline(u8::try_from(units.len()).unwrap_or(0), buf)
        } else {
            Units::Heap(units.into())
        };
        Self(Arc::new(ConstData {
            units,
            atom: AtomicU64::new(0),
        }))
    }

    /// Creates a string from Rust text.
    #[must_use]
    pub fn from_text(s: &str) -> Self {
        if s.len() <= INLINE {
            let mut buf = [0; INLINE];
            let mut n = 0;
            for u in s.encode_utf16() {
                buf[n] = u;
                n += 1;
            }
            return Self::from_slice(&buf[..n]);
        }
        Self::from_units(s.encode_utf16().collect::<Vec<u16>>())
    }

    /// The empty string.
    #[must_use]
    pub fn empty() -> Self {
        thread_local! {
            // One shared empty string per thread: functions without a name use it.
            static EMPTY: ConstStr = ConstStr::from_slice(&[]);
        }
        EMPTY.with(Clone::clone)
    }

    /// Whether `other` is this very string, not only one with the same units.
    #[must_use]
    pub fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Where the string is, which tells it from every other string alive.
    #[must_use]
    pub fn address(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    /// Number of code units.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.units.as_slice().len()
    }

    /// Whether the string is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.units.as_slice().is_empty()
    }

    /// The code units.
    #[must_use]
    pub fn units(&self) -> &[u16] {
        self.0.units.as_slice()
    }

    /// Lossy conversion to Rust text (lone surrogates become U+FFFD).
    #[must_use]
    pub fn to_rust_string(&self) -> String {
        String::from_utf16_lossy(self.units())
    }

    /// Whether the string equals Rust text.
    #[must_use]
    pub fn eq_str(&self, s: &str) -> bool {
        self.units().iter().copied().eq(s.encode_utf16())
    }

    /// The atom this string was interned as in runtime `runtime` (see the type docs).
    #[must_use]
    pub fn cached_atom(&self, runtime: u32) -> Option<crate::value::Atom> {
        // Relaxed: the word is the whole message (no other memory is published through it).
        let word = self.0.atom.load(AtomicOrdering::Relaxed);
        #[allow(clippy::cast_possible_truncation)] // The two halves of one word.
        let (id, atom) = ((word >> 32) as u32, word as u32);
        (id == runtime && id != 0).then_some(crate::value::Atom(atom))
    }

    /// Remembers the atom this string was interned as in runtime `runtime`.
    pub fn cache_atom(&self, runtime: u32, atom: crate::value::Atom) {
        if runtime != 0 {
            self.0.atom.store(
                (u64::from(runtime) << 32) | u64::from(atom.0),
                AtomicOrdering::Relaxed,
            );
        }
    }

    /// The bytes the string's allocations take (none for the empty string, which is shared).
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        use crate::bytecode::{ARC, allocated};
        match &self.0.units {
            Units::Inline(0, _) => 0,
            Units::Inline(..) => allocated(ARC + std::mem::size_of::<ConstData>()),
            Units::Heap(b) => {
                allocated(ARC + std::mem::size_of::<ConstData>())
                    + allocated(std::mem::size_of_val(&**b))
            }
        }
    }

    /// The runtime whose atom the string remembers, if any.
    #[must_use]
    pub fn cached_runtime(&self) -> Option<u32> {
        let id = u32::try_from(self.0.atom.load(AtomicOrdering::Relaxed) >> 32).unwrap_or(0);
        (id != 0).then_some(id)
    }

    /// The string's allocation address (an identity while the string lives).
    #[must_use]
    pub fn addr(&self) -> usize {
        Arc::as_ptr(&self.0).addr()
    }

    /// Whether both are the same string (one allocation).
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Decodes the code point at `i` in UTF-16 `u`.
#[must_use]
pub fn code_point_at(u: &[u16], i: usize) -> Option<(u32, usize)> {
    let a = *u.get(i)?;
    if (0xD800..0xDC00).contains(&a)
        && let Some(&b) = u.get(i + 1)
        && (0xDC00..0xE000).contains(&b)
    {
        let cp = 0x1_0000 + ((u32::from(a) - 0xD800) << 10) + (u32::from(b) - 0xDC00);
        return Some((cp, 2));
    }
    Some((u32::from(a), 1))
}

impl PartialEq for ConstStr {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.units() == other.units()
    }
}

impl Eq for ConstStr {}

impl std::hash::Hash for ConstStr {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.units().hash(state);
    }
}

impl std::borrow::Borrow<[u16]> for ConstStr {
    fn borrow(&self) -> &[u16] {
        self.units()
    }
}

impl PartialOrd for ConstStr {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ConstStr {
    fn cmp(&self, other: &Self) -> Ordering {
        self.units().cmp(other.units())
    }
}

impl fmt::Debug for ConstStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.to_rust_string())
    }
}

impl fmt::Display for ConstStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rust_string())
    }
}

impl From<&str> for ConstStr {
    fn from(s: &str) -> Self {
        Self::from_text(s)
    }
}

impl From<String> for ConstStr {
    fn from(s: String) -> Self {
        Self::from_text(&s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn const_strings() {
        let s = ConstStr::from("a\u{1F600}");
        assert_eq!(code_point_at(s.units(), 1), Some((0x1F600, 2)));
        assert!(s.eq_str("a\u{1F600}"));
        assert_eq!(s, ConstStr::from_units(s.units().to_vec()));
        assert_eq!(s.cached_atom(1), None);
        s.cache_atom(1, crate::value::Atom(5));
        assert_eq!(s.cached_atom(1), Some(crate::value::Atom(5)));
        assert_eq!(s.cached_atom(2), None);
        s.cache_atom(0, crate::value::Atom(6));
        assert_eq!(s.cached_atom(0), None);
    }

    /// Runtimes on several threads sharing one string never read back another's atom: an entry
    /// another runtime wrote is a miss.
    #[test]
    fn cached_atoms_are_never_another_runtimes() {
        let s = ConstStr::from("shared");
        std::thread::scope(|scope| {
            for runtime in 1..=4_u32 {
                let s = s.clone();
                scope.spawn(move || {
                    for i in 0..10_000_u32 {
                        let mine = crate::value::Atom(runtime * 100_000 + i);
                        s.cache_atom(runtime, mine);
                        if let Some(a) = s.cached_atom(runtime) {
                            assert_eq!(a.0 / 100_000, runtime);
                        }
                    }
                });
            }
        });
        s.cache_atom(1, crate::value::Atom(5));
        assert_eq!(s.cached_atom(2), None);
    }

    /// A string's `Arc` allocation (two counts plus its data) stays at 56 bytes, a 64-byte
    /// `malloc` chunk: the 80-byte class costs a quarter more for every name and literal.
    #[test]
    fn const_string_size() {
        assert_eq!(std::mem::size_of::<ConstData>() + 16, 56);
    }
}
