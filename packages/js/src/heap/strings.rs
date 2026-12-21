//! Strings and `BigInt`s as heap cells: creation, ropes, reading and comparison.
//!
//! A flat string cell holds its UTF-16 code units inline. Concatenations of at least
//! [`ROPE_THRESHOLD`] units build a rope cell instead, which is flattened on its first read: the
//! flat copy is allocated then (through the space's `&self` allocation, so readers need only
//! `&Heap`) and the rope keeps a link to it and lets go of its parts.

use std::cmp::Ordering;

use super::Heap;
use super::space::StrCell;
use crate::bigint::BigInt;
use crate::string::{JsBigInt, JsStr};
use crate::value::{Gc, Val, Value};

/// Concatenations shorter than this are copied eagerly instead of building a rope.
pub const ROPE_THRESHOLD: usize = 256;

/// Estimated bytes of a string cell, for collection pacing.
const fn string_bytes(len: usize) -> usize {
    16 + 2 * len
}

impl Heap {
    /// Allocates a string holding `units`.
    pub fn alloc_str(&mut self, units: &[u16]) -> JsStr {
        if units.is_empty() {
            return self.empty;
        }
        self.account(string_bytes(units.len()));
        let g = self.space.alloc_str16(units);
        self.pin(g);
        JsStr(g)
    }

    /// Allocates a string holding Rust text.
    pub fn alloc_str_text(&mut self, text: &str) -> JsStr {
        let units: Vec<u16> = text.encode_utf16().collect();
        self.alloc_str(&units)
    }

    /// The empty string (one shared cell).
    #[must_use]
    pub const fn empty_str(&self) -> JsStr {
        self.empty
    }

    /// Concatenates two strings (a rope for long results).
    ///
    /// # Panics
    ///
    /// Panics if the result would be 2^32 code units or longer.
    pub fn concat_str(&mut self, a: JsStr, b: JsStr) -> JsStr {
        let (la, lb) = (self.str_len(a), self.str_len(b));
        if lb == 0 {
            return a;
        }
        if la == 0 {
            return b;
        }
        let len = la + lb;
        if len < ROPE_THRESHOLD {
            // Both halves copy straight into the new cell.
            let g = self
                .space
                .alloc_str16_parts(&[self.units(a), self.units(b)]);
            self.account(string_bytes(len));
            self.pin(g);
            return JsStr(g);
        }
        self.account(40);
        let len = u32::try_from(len).expect("strings are shorter than 2^32 units");
        let g = self.space.alloc_rope(len, a.0, b.0);
        self.pin(g);
        JsStr(g)
    }

    /// The one-unit string of the ASCII unit `u` (shared; made once).
    ///
    /// # Panics
    ///
    /// Panics if `u` is not ASCII.
    pub fn unit_str(&mut self, u: u16) -> JsStr {
        assert!(u < 0x80, "unit_str takes ASCII units");
        if self.chars.is_empty() {
            self.chars = vec![0; 0x80];
        }
        let raw = self.chars[usize::from(u)];
        if raw != 0 {
            return JsStr(Gc::from_raw(raw));
        }
        self.account(string_bytes(1));
        let g = self.space.alloc_str16(&[u]);
        self.chars[usize::from(u)] = g.raw();
        JsStr(g)
    }

    /// The concatenation of `parts`: one flat cell when short, otherwise a chain of ropes.
    pub fn concat_many(&mut self, parts: &[JsStr]) -> JsStr {
        let len: usize = parts.iter().map(|&p| self.str_len(p)).sum();
        if len == 0 {
            return self.empty;
        }
        if len >= ROPE_THRESHOLD {
            let mut acc = parts[0];
            for &p in &parts[1..] {
                acc = self.concat_str(acc, p);
            }
            return acc;
        }
        // Every part is shorter than the rope threshold, so flat: the slices are stable.
        let g = if parts.len() <= 16 {
            let mut slices: [&[u16]; 16] = [&[]; 16];
            for (slot, &p) in slices.iter_mut().zip(parts) {
                *slot = self.units(p);
            }
            self.space.alloc_str16_parts(&slices[..parts.len()])
        } else {
            let slices: Vec<&[u16]> = parts.iter().map(|&p| self.units(p)).collect();
            self.space.alloc_str16_parts(&slices)
        };
        self.account(string_bytes(len));
        self.pin(g);
        JsStr(g)
    }

    /// The substring `start..end` (clamped).
    pub fn slice_str(&mut self, s: JsStr, start: usize, end: usize) -> JsStr {
        let len = self.str_len(s);
        let end = end.min(len);
        let start = start.min(end);
        if start == 0 && end == len {
            return s;
        }
        if start == end {
            return self.empty;
        }
        if end - start == 1 {
            let u = self.units(s)[start];
            if u < 0x80 {
                return self.unit_str(u);
            }
        }
        let g = self.space.alloc_str16_parts(&[&self.units(s)[start..end]]);
        self.account(string_bytes(end - start));
        self.pin(g);
        JsStr(g)
    }

    /// Allocates a `BigInt`.
    pub fn alloc_bigint(&mut self, b: BigInt) -> JsBigInt {
        self.account(32 + 4 * b.magnitude().len());
        let g = self.space.alloc_bigint(b);
        self.pin(g);
        JsBigInt(g)
    }

    /// The `BigInt` a handle names.
    ///
    /// # Panics
    ///
    /// Panics if `b` is not a live `BigInt` (an engine bug).
    #[must_use]
    pub fn bigint(&self, b: JsBigInt) -> &BigInt {
        let Some(v) = self.space.bigint(b.0) else {
            panic!("handle {} is not a BigInt", b.0.0);
        };
        v
    }

    fn str_cell(&self, s: JsStr) -> StrCell<'_> {
        let Some(cell) = self.space.string(s.0) else {
            panic!("handle {} is not a string", s.0.0);
        };
        cell
    }

    /// Length in code units.
    #[must_use]
    pub fn str_len(&self, s: JsStr) -> usize {
        match self.str_cell(s) {
            StrCell::Flat(head, _) => head.len as usize,
            StrCell::Rope(rope) => rope.len as usize,
        }
    }

    /// The code units (a rope is flattened on its first read).
    #[must_use]
    pub fn units(&self, s: JsStr) -> &[u16] {
        let rope = match self.str_cell(s) {
            StrCell::Flat(_, units) => return units,
            StrCell::Rope(rope) => rope,
        };
        if rope.flat.get() == 0 {
            let mut out = Vec::with_capacity(rope.len as usize);
            // Iterative in-order traversal, so deep ropes cannot overflow the stack.
            let mut stack = vec![rope.right.get(), rope.left.get()];
            while let Some(raw) = stack.pop() {
                match self.str_cell(JsStr(Gc::from_raw(raw))) {
                    StrCell::Flat(_, units) => out.extend_from_slice(units),
                    StrCell::Rope(part) if part.flat.get() != 0 => {
                        out.extend_from_slice(self.units(JsStr(Gc::from_raw(part.flat.get()))));
                    }
                    StrCell::Rope(part) => {
                        stack.push(part.right.get());
                        stack.push(part.left.get());
                    }
                }
            }
            let flat = self.space.alloc_str16(&out);
            rope.flat.set(flat.raw());
            rope.left.set(0);
            rope.right.set(0);
        }
        match self.str_cell(JsStr(Gc::from_raw(rope.flat.get()))) {
            StrCell::Flat(_, units) => units,
            StrCell::Rope(_) => unreachable!("a rope flattens to a flat string"),
        }
    }

    /// The handles a rope refers to (its parts, or its flat copy), for tracing.
    pub(crate) fn rope_children(&self, g: Gc, refs: &mut Vec<Gc>) {
        if let Some(StrCell::Rope(rope)) = self.space.string(g) {
            for raw in [rope.left.get(), rope.right.get(), rope.flat.get()] {
                if raw != 0 {
                    refs.push(Gc::from_raw(raw));
                }
            }
        }
    }

    /// Whether two strings have the same code units.
    #[must_use]
    pub fn str_eq(&self, a: JsStr, b: JsStr) -> bool {
        a.0 == b.0 || (self.str_len(a) == self.str_len(b) && self.units(a) == self.units(b))
    }

    /// Compares two strings by code units.
    #[must_use]
    pub fn str_cmp(&self, a: JsStr, b: JsStr) -> Ordering {
        if a.0 == b.0 {
            return Ordering::Equal;
        }
        self.units(a).cmp(self.units(b))
    }

    /// Whether a string equals Rust text.
    #[must_use]
    pub fn str_eq_text(&self, s: JsStr, text: &str) -> bool {
        let mut it = text.encode_utf16();
        for &u in self.units(s) {
            if it.next() != Some(u) {
                return false;
            }
        }
        it.next().is_none()
    }

    /// Lossy conversion to Rust text (lone surrogates become U+FFFD).
    #[must_use]
    pub fn to_rust_string(&self, s: JsStr) -> String {
        String::from_utf16_lossy(self.units(s))
    }

    /// The code unit at `i`.
    #[must_use]
    pub fn str_at(&self, s: JsStr, i: usize) -> Option<u16> {
        self.units(s).get(i).copied()
    }

    /// The code point at code unit `i` and its length in units.
    #[must_use]
    pub fn str_code_point_at(&self, s: JsStr, i: usize) -> Option<(u32, usize)> {
        crate::string::code_point_at(self.units(s), i)
    }

    /// Finds `needle` at or after `from`.
    #[must_use]
    pub fn str_find(&self, s: JsStr, needle: &[u16], from: usize) -> Option<usize> {
        let hay = self.units(s);
        if needle.is_empty() {
            return (from <= hay.len()).then_some(from);
        }
        if needle.len() > hay.len() || from > hay.len() - needle.len() {
            return None;
        }
        find_units(hay, needle, from)
    }

    /// `ToBoolean`.
    #[must_use]
    pub fn truthy(&self, v: &Value) -> bool {
        match v {
            Value::Undefined | Value::Null | Value::Empty => false,
            Value::Bool(b) => *b,
            Value::Number(n) => !(*n == 0.0 || n.is_nan()),
            Value::String(s) => self.str_len(*s) != 0,
            Value::Symbol(_) | Value::Object(_) => true,
            Value::BigInt(b) => !self.bigint(*b).is_zero(),
        }
    }

    /// `ToBoolean` on the compact form.
    #[inline]
    #[must_use]
    pub fn val_truthy(&self, v: &Val) -> bool {
        v.truthy_fast().unwrap_or_else(|| self.truthy(&v.get()))
    }

    /// `IsStrictlyEqual`.
    #[must_use]
    pub fn strict_equals(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Undefined, Value::Undefined)
            | (Value::Null, Value::Null)
            | (Value::Empty, Value::Empty) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            #[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
            (Value::Number(a), Value::Number(b)) => a == b,
            (Value::String(a), Value::String(b)) => self.str_eq(*a, *b),
            (Value::Symbol(a), Value::Symbol(b)) => a == b,
            (Value::BigInt(a), Value::BigInt(b)) => {
                a.0 == b.0 || self.bigint(*a) == self.bigint(*b)
            }
            (Value::Object(a), Value::Object(b)) => a == b,
            _ => false,
        }
    }

    /// `IsStrictlyEqual` on the compact form.
    #[inline]
    #[must_use]
    pub fn val_strict_equals(&self, a: &Val, b: &Val) -> bool {
        a.strict_equals_fast(b)
            .unwrap_or_else(|| self.strict_equals(&a.get(), &b.get()))
    }

    /// `SameValue`.
    #[must_use]
    pub fn same_value(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => {
                (x.is_nan() && y.is_nan()) || x.to_bits() == y.to_bits()
            }
            _ => self.strict_equals(a, b),
        }
    }

    /// `SameValueZero`.
    #[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
    #[must_use]
    pub fn same_value_zero(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => (x.is_nan() && y.is_nan()) || x == y,
            _ => self.strict_equals(a, b),
        }
    }
}

impl JsStr {
    /// A string holding `units` (allocated in `heap`).
    pub fn from_units(units: impl AsRef<[u16]>, heap: &mut Heap) -> Self {
        heap.alloc_str(units.as_ref())
    }

    /// A string holding Rust text (allocated in `heap`).
    pub fn from_text(text: impl AsRef<str>, heap: &mut Heap) -> Self {
        heap.alloc_str_text(text.as_ref())
    }

    /// The empty string of `heap`.
    #[must_use]
    pub const fn empty(heap: &Heap) -> Self {
        heap.empty_str()
    }

    /// Length in code units.
    #[must_use]
    pub fn len(self, heap: &Heap) -> usize {
        heap.str_len(self)
    }

    /// Whether the string is empty.
    #[must_use]
    pub fn is_empty(self, heap: &Heap) -> bool {
        heap.str_len(self) == 0
    }

    /// The code units.
    #[must_use]
    pub fn units(self, heap: &Heap) -> &[u16] {
        heap.units(self)
    }

    /// Lossy conversion to Rust text.
    #[must_use]
    pub fn to_rust_string(self, heap: &Heap) -> String {
        heap.to_rust_string(self)
    }

    /// Whether the string equals Rust text.
    #[must_use]
    pub fn eq_str(self, text: &str, heap: &Heap) -> bool {
        heap.str_eq_text(self, text)
    }

    /// Whether two strings have the same code units.
    #[must_use]
    pub fn same(self, other: impl Into<Self>, heap: &Heap) -> bool {
        heap.str_eq(self, other.into())
    }

    /// The code unit at `i`.
    #[must_use]
    pub fn at(self, i: usize, heap: &Heap) -> Option<u16> {
        heap.str_at(self, i)
    }

    /// The code point at code unit `i` and its length in units.
    #[must_use]
    pub fn code_point_at(self, i: usize, heap: &Heap) -> Option<(u32, usize)> {
        heap.str_code_point_at(self, i)
    }

    /// Finds `needle` at or after `from`.
    #[must_use]
    pub fn find(self, needle: &[u16], from: usize, heap: &Heap) -> Option<usize> {
        heap.str_find(self, needle, from)
    }

    /// The substring `start..end` (clamped).
    #[must_use]
    pub fn slice(self, start: usize, end: usize, heap: &mut Heap) -> Self {
        heap.slice_str(self, start, end)
    }

    /// The concatenation of two strings.
    #[must_use]
    pub fn concat(self, other: impl Into<Self>, heap: &mut Heap) -> Self {
        heap.concat_str(self, other.into())
    }
}

impl JsBigInt {
    /// A `BigInt` value allocated in `heap`.
    pub fn new(b: BigInt, heap: &mut Heap) -> Self {
        heap.alloc_bigint(b)
    }

    /// The `BigInt` behind the handle.
    #[must_use]
    pub fn get(self, heap: &Heap) -> &BigInt {
        heap.bigint(self)
    }
}

impl Value {
    /// A string value holding Rust text (allocated in `heap`).
    pub fn string_in(text: impl AsRef<str>, heap: &mut Heap) -> Self {
        Self::String(heap.alloc_str_text(text.as_ref()))
    }

    /// A `BigInt` value (allocated in `heap`).
    pub fn bigint_in(b: BigInt, heap: &mut Heap) -> Self {
        Self::BigInt(heap.alloc_bigint(b))
    }

    /// `ToBoolean`.
    #[must_use]
    pub fn truthy(&self, heap: &Heap) -> bool {
        heap.truthy(self)
    }

    /// `IsStrictlyEqual`.
    #[must_use]
    pub fn strict_equals(&self, other: &Self, heap: &Heap) -> bool {
        heap.strict_equals(self, other)
    }

    /// `SameValue`.
    #[must_use]
    pub fn same_value(&self, other: &Self, heap: &Heap) -> bool {
        heap.same_value(self, other)
    }

    /// `SameValueZero`.
    #[must_use]
    pub fn same_value_zero(&self, other: &Self, heap: &Heap) -> bool {
        heap.same_value_zero(self, other)
    }
}

impl Val {
    /// `ToBoolean`.
    #[inline]
    #[must_use]
    pub fn truthy(&self, heap: &Heap) -> bool {
        heap.val_truthy(self)
    }

    /// `IsStrictlyEqual`.
    #[inline]
    #[must_use]
    pub fn strict_equals(&self, other: &Self, heap: &Heap) -> bool {
        heap.val_strict_equals(self, other)
    }
}

/// The first `i >= from` where `needle` (non-empty, no longer than `hay`) occurs in `hay`:
/// candidates are found by scanning for the needle's first unit eight units at a time (a
/// comparison the compiler vectorizes), and only those are compared whole.
fn find_units(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    let first = needle[0];
    let last = hay.len() - needle.len();
    let mut i = from;
    while i <= last {
        // Skip blocks of eight with no candidate.
        while i + 8 <= last + 1 {
            let block: &[u16; 8] = hay[i..i + 8].try_into().ok()?;
            if block.contains(&first) {
                break;
            }
            i += 8;
        }
        if i > last {
            return None;
        }
        if hay[i] == first && hay[i + 1..i + needle.len()] == needle[1..] {
            return Some(i);
        }
        i += 1;
    }
    None
}
