//! Immutable UTF-16 strings with lazy rope concatenation.

use std::cell::{OnceCell, RefCell};
use std::cmp::Ordering;
use std::fmt;
use std::rc::Rc;

/// Concatenations shorter than this are copied eagerly instead of building a rope node.
const ROPE_THRESHOLD: usize = 256;

/// Strings of at most this many code units are stored inline in their reference-counted cell
/// (one allocation, no separate buffer).
const INLINE: usize = 11;

enum Data {
    /// A short string stored in place.
    Inline { len: u8, units: [u16; INLINE] },
    /// A flat string.
    Flat(Box<[u16]>),
    /// A lazy concatenation.
    Rope(Box<Rope>),
}

struct Rope {
    len: usize,
    flat: OnceCell<Box<[u16]>>,
    parts: RefCell<Option<(JsStr, JsStr)>>,
}

impl Drop for Rope {
    fn drop(&mut self) {
        // Drop deep ropes iteratively so long concatenation chains cannot overflow the stack.
        let mut stack = Vec::new();
        if let Some((l, r)) = self.parts.get_mut().take() {
            stack.push(l);
            stack.push(r);
        }
        while let Some(s) = stack.pop() {
            if let Ok(Data::Rope(mut rope)) = Rc::try_unwrap(s.0)
                && let Some((l, r)) = rope.parts.get_mut().take()
            {
                stack.push(l);
                stack.push(r);
            }
        }
    }
}

/// A JavaScript string value: an immutable sequence of UTF-16 code units.
#[derive(Clone)]
pub struct JsStr(Rc<Data>);

impl JsStr {
    /// Gives up this handle as a raw pointer owning one strong count (see [`crate::value::Val`]).
    pub(crate) fn into_raw(self) -> *const () {
        Rc::into_raw(self.0).cast()
    }

    /// Re-creates a handle from [`JsStr::into_raw`], taking over its strong count.
    ///
    /// # Safety
    ///
    /// `p` must come from [`JsStr::into_raw`] and its strong count must not have been taken over
    /// already.
    pub(crate) unsafe fn from_raw(p: *const ()) -> Self {
        // SAFETY: the caller guarantees `p` came from `Rc::<Data>::into_raw` and still owns a count.
        Self(unsafe { Rc::from_raw(p.cast::<Data>()) })
    }

    /// Adds a strong count to the string behind a pointer from [`JsStr::into_raw`].
    ///
    /// # Safety
    ///
    /// `p` must come from [`JsStr::into_raw`] and still own a strong count.
    pub(crate) unsafe fn increment_raw(p: *const ()) {
        // SAFETY: as for `from_raw`; the count added is owned by the new copy.
        unsafe { Rc::increment_strong_count(p.cast::<Data>()) }
    }

    /// Creates a string from code units.
    #[must_use]
    pub fn from_units(units: impl Into<Box<[u16]>>) -> Self {
        let units = units.into();
        if units.len() <= INLINE {
            return Self::from_slice(&units);
        }
        Self(Rc::new(Data::Flat(units)))
    }

    /// Creates a string from borrowed code units.
    #[must_use]
    pub fn from_slice(units: &[u16]) -> Self {
        if units.len() <= INLINE {
            let mut a = [0; INLINE];
            a[..units.len()].copy_from_slice(units);
            return Self(Rc::new(Data::Inline {
                len: u8::try_from(units.len()).unwrap_or(0),
                units: a,
            }));
        }
        Self(Rc::new(Data::Flat(units.into())))
    }

    /// Creates a string from Rust text.
    #[must_use]
    pub fn from_text(s: &str) -> Self {
        if s.len() <= INLINE {
            let mut a = [0; INLINE];
            let mut n = 0;
            for u in s.encode_utf16() {
                a[n] = u;
                n += 1;
            }
            return Self(Rc::new(Data::Inline {
                len: u8::try_from(n).unwrap_or(0),
                units: a,
            }));
        }
        Self::from_units(s.encode_utf16().collect::<Vec<u16>>())
    }

    /// The empty string.
    #[must_use]
    pub fn empty() -> Self {
        Self::from_units(Vec::new())
    }

    /// Number of code units.
    #[must_use]
    pub fn len(&self) -> usize {
        match &*self.0 {
            Data::Inline { len, .. } => usize::from(*len),
            Data::Flat(u) => u.len(),
            Data::Rope(r) => r.len,
        }
    }

    /// Whether the string is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Concatenates two strings, building a rope node for long results.
    #[must_use]
    pub fn concat(&self, other: &Self) -> Self {
        if other.is_empty() {
            return self.clone();
        }
        if self.is_empty() {
            return other.clone();
        }
        let len = self.len() + other.len();
        if len <= INLINE {
            let mut a = [0; INLINE];
            let n = self.len();
            a[..n].copy_from_slice(self.units());
            a[n..len].copy_from_slice(other.units());
            return Self(Rc::new(Data::Inline {
                len: u8::try_from(len).unwrap_or(0),
                units: a,
            }));
        }
        if len < ROPE_THRESHOLD {
            let mut v = Vec::with_capacity(len);
            v.extend_from_slice(self.units());
            v.extend_from_slice(other.units());
            return Self(Rc::new(Data::Flat(v.into_boxed_slice())));
        }
        Self(Rc::new(Data::Rope(Box::new(Rope {
            len,
            flat: OnceCell::new(),
            parts: RefCell::new(Some((self.clone(), other.clone()))),
        }))))
    }

    /// The code units, flattening a rope on first use.
    #[must_use]
    pub fn units(&self) -> &[u16] {
        let rope = match &*self.0 {
            Data::Inline { len, units } => return &units[..usize::from(*len)],
            Data::Flat(u) => return u,
            Data::Rope(r) => r,
        };
        rope.flat.get_or_init(|| {
            let mut out = Vec::with_capacity(rope.len);
            // Iterative in-order traversal so deep ropes do not overflow the stack.
            let mut stack: Vec<Self> = vec![self.clone()];
            while let Some(s) = stack.pop() {
                match &*s.0 {
                    Data::Inline { len, units } => {
                        out.extend_from_slice(&units[..usize::from(*len)]);
                    }
                    Data::Flat(u) => out.extend_from_slice(u),
                    Data::Rope(r) => {
                        if let Some(f) = r.flat.get() {
                            out.extend_from_slice(f);
                            continue;
                        }
                        let parts = r.parts.borrow().clone();
                        if let Some((l, r)) = parts {
                            stack.push(r);
                            stack.push(l);
                        }
                    }
                }
            }
            rope.parts.borrow_mut().take();
            out.into_boxed_slice()
        })
    }

    /// The code unit at `i`.
    #[must_use]
    pub fn at(&self, i: usize) -> Option<u16> {
        self.units().get(i).copied()
    }

    /// A substring by code unit range.
    #[must_use]
    pub fn slice(&self, start: usize, end: usize) -> Self {
        let u = self.units();
        let end = end.min(u.len());
        let start = start.min(end);
        if start == 0 && end == u.len() {
            return self.clone();
        }
        Self::from_slice(&u[start..end])
    }

    /// Lossy conversion to Rust text (lone surrogates become U+FFFD).
    #[must_use]
    pub fn to_rust_string(&self) -> String {
        String::from_utf16_lossy(self.units())
    }

    /// Whether two strings have the same code units.
    #[must_use]
    pub fn eq_str(&self, s: &str) -> bool {
        let mut it = s.encode_utf16();
        for &u in self.units() {
            if it.next() != Some(u) {
                return false;
            }
        }
        it.next().is_none()
    }

    /// Code point at code unit index `i` (with surrogate pairing), and its length in units.
    #[must_use]
    pub fn code_point_at(&self, i: usize) -> Option<(u32, usize)> {
        code_point_at(self.units(), i)
    }

    /// Pointer identity.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// Finds `needle` at or after `from`.
    #[must_use]
    pub fn find(&self, needle: &[u16], from: usize) -> Option<usize> {
        let hay = self.units();
        if needle.is_empty() {
            return (from <= hay.len()).then_some(from);
        }
        if needle.len() > hay.len() {
            return None;
        }
        (from..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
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

impl PartialEq for JsStr {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
            || (self.len() == other.len() && self.units() == other.units())
    }
}

impl Eq for JsStr {}

impl PartialOrd for JsStr {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for JsStr {
    fn cmp(&self, other: &Self) -> Ordering {
        self.units().cmp(other.units())
    }
}

impl fmt::Debug for JsStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.to_rust_string())
    }
}

impl fmt::Display for JsStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rust_string())
    }
}

impl From<&str> for JsStr {
    fn from(s: &str) -> Self {
        Self::from_text(s)
    }
}

impl From<String> for JsStr {
    fn from(s: String) -> Self {
        Self::from_text(&s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ropes_flatten() {
        let mut s = JsStr::empty();
        for _ in 0..10_000 {
            s = s.concat(&JsStr::from("ab"));
        }
        assert_eq!(s.len(), 20_000);
        assert_eq!(s.at(19_999), Some(u16::from(b'b')));
        assert_eq!(s.slice(2, 4), JsStr::from("ab"));
    }

    #[test]
    fn code_points() {
        let s = JsStr::from("a\u{1F600}");
        assert_eq!(s.code_point_at(1), Some((0x1F600, 2)));
        assert!(s.eq_str("a\u{1F600}"));
        assert_eq!(s.find(&[0x61], 0), Some(0));
    }
}
