//! Immutable UTF-16 strings with lazy rope concatenation.

use std::cell::{OnceCell, RefCell};
use std::cmp::Ordering;
use std::fmt;
use std::rc::Rc;

/// Concatenations shorter than this are copied eagerly instead of building a rope node.
const ROPE_THRESHOLD: usize = 256;

struct Data {
    len: usize,
    flat: OnceCell<Box<[u16]>>,
    rope: RefCell<Option<(JsStr, JsStr)>>,
}

impl Drop for Data {
    fn drop(&mut self) {
        // Drop deep ropes iteratively so long concatenation chains cannot overflow the stack.
        let mut stack = Vec::new();
        if let Some((l, r)) = self.rope.get_mut().take() {
            stack.push(l);
            stack.push(r);
        }
        while let Some(s) = stack.pop() {
            if let Ok(mut data) = Rc::try_unwrap(s.0)
                && let Some((l, r)) = data.rope.get_mut().take()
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
    /// Creates a string from code units.
    #[must_use]
    pub fn from_units(units: impl Into<Box<[u16]>>) -> Self {
        let units = units.into();
        let len = units.len();
        let flat = OnceCell::new();
        let _ = flat.set(units);
        Self(Rc::new(Data {
            len,
            flat,
            rope: RefCell::new(None),
        }))
    }

    /// Creates a string from Rust text.
    #[must_use]
    pub fn from_text(s: &str) -> Self {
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
        self.0.len
    }

    /// Whether the string is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.len == 0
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
        if len < ROPE_THRESHOLD {
            let mut v = Vec::with_capacity(len);
            v.extend_from_slice(self.units());
            v.extend_from_slice(other.units());
            return Self::from_units(v);
        }
        Self(Rc::new(Data {
            len,
            flat: OnceCell::new(),
            rope: RefCell::new(Some((self.clone(), other.clone()))),
        }))
    }

    /// The code units, flattening a rope on first use.
    #[must_use]
    pub fn units(&self) -> &[u16] {
        self.0.flat.get_or_init(|| {
            let mut out = Vec::with_capacity(self.0.len);
            // Iterative in-order traversal so deep ropes do not overflow the stack.
            let mut stack: Vec<Self> = vec![self.clone()];
            while let Some(s) = stack.pop() {
                if let Some(f) = s.0.flat.get() {
                    out.extend_from_slice(f);
                    continue;
                }
                let parts = s.0.rope.borrow().clone();
                if let Some((l, r)) = parts {
                    stack.push(r);
                    stack.push(l);
                }
            }
            self.0.rope.borrow_mut().take();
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
        Self::from_units(u[start..end].to_vec())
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
