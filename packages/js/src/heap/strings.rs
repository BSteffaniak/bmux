//! Strings and `BigInt`s as heap cells: creation, ropes, reading and comparison.
//!
//! A flat string cell holds its code units inline: one byte each when they all fit (a one-byte,
//! Latin-1 cell), UTF-16 otherwise. Readers take the cell's own form ([`Heap::str_units`]);
//! [`Heap::units`] gives UTF-16 for any string, widening a one-byte string into a copy the heap
//! keeps until the next collection. Concatenations of at least
//! [`ROPE_THRESHOLD`] units build a rope cell instead, which is flattened on its first read: the
//! flat copy is allocated then (through the space's `&self` allocation, so readers need only
//! `&Heap`) and the rope keeps a link to it and lets go of its parts.

use std::cmp::Ordering;

use super::Heap;
use super::space::{StrCell, StrUnits};
use crate::bigint::BigInt;
use crate::string::{JsBigInt, JsStr};
use crate::value::{Gc, Val, Value};

/// Concatenations shorter than this are copied eagerly instead of building a rope.
pub const ROPE_THRESHOLD: usize = 256;

impl Heap {
    /// Allocates a string holding `units` (one byte per unit when they all fit).
    pub fn alloc_str(&mut self, units: &[u16]) -> JsStr {
        if units.is_empty() {
            return self.empty;
        }
        // One OR over the units (vectorized) decides the form; the narrowing copy goes
        // straight into the cell.
        let g = if units.iter().fold(0, |m, &u| m | u) < 0x100 {
            self.space.alloc_str8_narrowing(units)
        } else {
            self.space.alloc_str16(units)
        };
        self.pin(g);
        JsStr(g)
    }

    /// Allocates a one-byte string holding ASCII `bytes` (pinned like any new string; the
    /// caller wraps the handle).
    pub fn alloc_ascii(&mut self, bytes: &[u8]) -> Gc {
        if bytes.is_empty() {
            return self.empty.0;
        }
        let g = self.space.alloc_str8(bytes);
        self.pin(g);
        g
    }

    /// Allocates a string of these one-byte code units.
    pub fn alloc_latin1(&mut self, bytes: &[u8]) -> JsStr {
        if bytes.is_empty() {
            return self.empty;
        }
        let g = self.space.alloc_str8(bytes);
        self.pin(g);
        JsStr(g)
    }

    /// Allocates a string holding Rust text.
    pub fn alloc_str_text(&mut self, text: &str) -> JsStr {
        if text.is_empty() {
            return self.empty;
        }
        if text.is_ascii() {
            let g = self.space.alloc_str8(text.as_bytes());
            self.pin(g);
            return JsStr(g);
        }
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
        self.concat_str_within(a, b, u32::MAX as usize - 1)
            .expect("strings are shorter than 2^32 units")
    }

    /// [`Heap::concat_str`], or `None` when the result would be longer than `max` code units
    /// (`max` is below 2^32). The lengths are read once, for the bound and the concatenation.
    pub fn concat_str_within(&mut self, a: JsStr, b: JsStr, max: usize) -> Option<JsStr> {
        let (la, lb) = (self.str_len(a), self.str_len(b));
        if la + lb > max {
            return None;
        }
        Some(self.concat_str_unchecked(a, b, la, lb))
    }

    fn concat_str_unchecked(&mut self, a: JsStr, b: JsStr, la: usize, lb: usize) -> JsStr {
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
                .alloc_str_parts(&[self.str_units(a), self.str_units(b)]);
            self.pin(g);
            return JsStr(g);
        }
        let len = u32::try_from(len).unwrap_or(u32::MAX);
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
        let g = self.space.alloc_str8(&[latin1(u)]);
        self.chars[usize::from(u)] = g.raw();
        JsStr(g)
    }

    /// The concatenation of `parts`: one flat cell when short, otherwise a chain of ropes.
    ///
    /// # Panics
    ///
    /// Panics if the result would be 2^32 code units or longer.
    pub fn concat_many(&mut self, parts: &[JsStr]) -> JsStr {
        self.concat_many_within(parts, u32::MAX as usize - 1)
            .expect("strings are shorter than 2^32 units")
    }

    /// [`Heap::concat_many`], or `None` when the result would be longer than `max` code units
    /// (`max` is below 2^32).
    pub fn concat_many_within(&mut self, parts: &[JsStr], max: usize) -> Option<JsStr> {
        let len: usize = parts.iter().map(|&p| self.str_len(p)).sum();
        if len > max {
            return None;
        }
        Some(self.concat_many_unchecked(parts, len))
    }

    fn concat_many_unchecked(&mut self, parts: &[JsStr], len: usize) -> JsStr {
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
        // Every part is shorter than the rope threshold, so flat: the views are stable.
        let g = if parts.len() <= 16 {
            let mut views = [StrUnits::Latin1(&[]); 16];
            for (slot, &p) in views.iter_mut().zip(parts) {
                *slot = self.str_units(p);
            }
            self.space.alloc_str_parts(&views[..parts.len()])
        } else {
            let views: Vec<StrUnits<'_>> = parts.iter().map(|&p| self.str_units(p)).collect();
            self.space.alloc_str_parts(&views)
        };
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
        if end - start == 1
            && let Some(u) = self.str_units(s).get(start)
            && u < 0x80
        {
            return self.unit_str(u);
        }
        let g = self
            .space
            .alloc_str_parts(&[self.str_units(s).slice(start, end)]);
        self.pin(g);
        JsStr(g)
    }

    /// Allocates a `BigInt`.
    pub fn alloc_bigint(&mut self, b: BigInt) -> JsBigInt {
        self.account(4 * b.magnitude().len());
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

    #[inline]
    fn str_cell(&self, s: JsStr) -> StrCell<'_> {
        let Some(cell) = self.space.string(s.0) else {
            panic!("handle {} is not a string", s.0.0);
        };
        cell
    }

    /// The cell's cached hash of its text (0 until computed; see `atoms::units_hash`).
    #[inline]
    pub(crate) fn str_hash_cell(&self, s: JsStr) -> &std::cell::Cell<u32> {
        match self.str_cell(s) {
            StrCell::Flat(head, _) => &head.hash,
            StrCell::Rope(rope) => &rope.hash,
        }
    }

    /// Length in code units.
    #[inline]
    #[must_use]
    pub fn str_len(&self, s: JsStr) -> usize {
        match self.str_cell(s) {
            StrCell::Flat(head, _) => head.len as usize,
            StrCell::Rope(rope) => rope.len as usize,
        }
    }

    /// The code units in the cell's own form (a rope is flattened on its first read). Prefer
    /// this to [`Heap::units`], which widens one-byte strings.
    #[inline]
    #[must_use]
    pub fn str_units(&self, s: JsStr) -> StrUnits<'_> {
        match self.str_cell(s) {
            StrCell::Flat(_, units) => units,
            StrCell::Rope(rope) => self.rope_units(s.0, rope),
        }
    }

    /// A rope's units, flattening it on the first read.
    #[inline(never)]
    fn rope_units<'a>(&'a self, g: Gc, rope: &'a super::space::RopeCell) -> StrUnits<'a> {
        if rope.flat.get() == 0 {
            // Iterative in-order traversal, so deep ropes cannot overflow the stack.
            let mut leaves: Vec<StrUnits<'_>> = Vec::new();
            let mut stack = vec![rope.right.get(), rope.left.get()];
            while let Some(raw) = stack.pop() {
                match self.str_cell(JsStr(Gc::from_raw(raw))) {
                    StrCell::Flat(_, units) => leaves.push(units),
                    StrCell::Rope(part) if part.flat.get() != 0 => {
                        leaves.push(self.str_units(JsStr(Gc::from_raw(part.flat.get()))));
                    }
                    StrCell::Rope(part) => {
                        stack.push(part.right.get());
                        stack.push(part.left.get());
                    }
                }
            }
            let flat = self.space.alloc_str_parts(&leaves);
            rope.flat.set(flat.raw());
            rope.left.set(0);
            rope.right.set(0);
            // The write barrier: an old rope now points at a young flat string.
            if self.space.is_old(g) {
                self.remembered_ropes.borrow_mut().push(g);
            }
        }
        match self.str_cell(JsStr(Gc::from_raw(rope.flat.get()))) {
            StrCell::Flat(_, units) => units,
            StrCell::Rope(_) => unreachable!("a rope flattens to a flat string"),
        }
    }

    /// The UTF-16 code units (a rope is flattened on its first read; a one-byte string is
    /// widened into a copy kept until the next collection).
    #[must_use]
    pub fn units(&self, s: JsStr) -> &[u16] {
        let bytes = match self.str_units(s) {
            StrUnits::Utf16(units) => return units,
            StrUnits::Latin1(bytes) => bytes,
        };
        let key = match self.str_cell(s) {
            StrCell::Rope(rope) => rope.flat.get(),
            StrCell::Flat(..) => s.0.raw(),
        };
        let mut widened = self.widened.borrow_mut();
        let copy = widened.entry(key).or_insert_with(|| {
            self.widened_bytes
                .set(self.widened_bytes.get() + bytes.len() * 2);
            bytes.iter().map(|&b| u16::from(b)).collect()
        });
        let units: *const [u16] = &raw const **copy;
        // SAFETY: the boxed copy stays in the map, unmoved and unchanged, until the map is
        // cleared, which needs `&mut Heap` (`prepare_collection`): no borrow of `self` (and so
        // none of the returned slice) can be alive then.
        unsafe { &*units }
    }

    /// Runs `f` on the string's UTF-16 code units; a one-byte string is widened into a
    /// temporary (on the stack when short), not into the heap's cache.
    pub fn with_units<R>(&self, s: JsStr, f: impl FnOnce(&[u16]) -> R) -> R {
        match self.str_units(s) {
            StrUnits::Utf16(units) => f(units),
            StrUnits::Latin1(bytes) if bytes.len() <= 128 => {
                let mut buf = [0_u16; 128];
                for (u, &b) in buf.iter_mut().zip(bytes) {
                    *u = u16::from(b);
                }
                f(&buf[..bytes.len()])
            }
            StrUnits::Latin1(bytes) => {
                let wide: Vec<u16> = bytes.iter().map(|&b| u16::from(b)).collect();
                f(&wide)
            }
        }
    }

    /// Appends the string's code units `start..end` (clamped) to `out`.
    pub fn extend_units(&self, s: JsStr, start: usize, end: usize, out: &mut Vec<u16>) {
        let units = self.str_units(s);
        let end = end.min(units.len());
        let start = start.min(end);
        match units.slice(start, end) {
            StrUnits::Utf16(u) => out.extend_from_slice(u),
            StrUnits::Latin1(b) => {
                let at = out.len();
                out.resize(at + b.len(), 0);
                for (u, &byte) in out[at..].iter_mut().zip(b) {
                    *u = u16::from(byte);
                }
            }
        }
    }

    /// Whether two strings have the same code units.
    #[must_use]
    pub fn str_eq(&self, a: JsStr, b: JsStr) -> bool {
        a.0 == b.0
            || (self.str_len(a) == self.str_len(b)
                && self.str_units(a).same_units(self.str_units(b)))
    }

    /// Compares two strings by code units.
    #[must_use]
    pub fn str_cmp(&self, a: JsStr, b: JsStr) -> Ordering {
        if a.0 == b.0 {
            return Ordering::Equal;
        }
        self.str_units(a).cmp_units(self.str_units(b))
    }

    /// Whether a string equals Rust text.
    #[must_use]
    pub fn str_eq_text(&self, s: JsStr, text: &str) -> bool {
        match self.str_units(s) {
            StrUnits::Latin1(bytes) if text.is_ascii() => bytes == text.as_bytes(),
            units => units.iter().eq(text.encode_utf16()),
        }
    }

    /// Lossy conversion to Rust text (lone surrogates become U+FFFD).
    #[must_use]
    pub fn to_rust_string(&self, s: JsStr) -> String {
        match self.str_units(s) {
            // ASCII text is its own UTF-8 (copied as a block rather than char by char).
            StrUnits::Latin1(bytes) => match bytes.is_ascii().then(|| std::str::from_utf8(bytes)) {
                Some(Ok(text)) => text.to_owned(),
                _ => bytes.iter().map(|&b| char::from(b)).collect(),
            },
            StrUnits::Utf16(units) => String::from_utf16_lossy(units),
        }
    }

    /// The code unit at `i`.
    #[must_use]
    pub fn str_at(&self, s: JsStr, i: usize) -> Option<u16> {
        self.str_units(s).get(i)
    }

    /// The code point at code unit `i` and its length in units.
    #[must_use]
    pub fn str_code_point_at(&self, s: JsStr, i: usize) -> Option<(u32, usize)> {
        match self.str_units(s) {
            StrUnits::Latin1(bytes) => bytes.get(i).map(|&b| (u32::from(b), 1)),
            StrUnits::Utf16(units) => crate::string::code_point_at(units, i),
        }
    }

    /// Finds string `needle` in `s` at or after `from` (without widening either when both are
    /// one-byte).
    #[must_use]
    pub fn str_find_str(&self, s: JsStr, needle: JsStr, from: usize) -> Option<usize> {
        if let (StrUnits::Latin1(hay), StrUnits::Latin1(n)) =
            (self.str_units(s), self.str_units(needle))
        {
            if n.is_empty() {
                return (from <= hay.len()).then_some(from);
            }
            if n.len() > hay.len() || from > hay.len() - n.len() {
                return None;
            }
            return find_units(hay, n, from);
        }
        self.with_units(needle, |n| self.str_find(s, n, from))
    }

    /// Finds the last string `needle` in `s` at or before `from` (without widening either when both
    /// are one-byte).
    #[must_use]
    pub fn str_find_last_str(&self, s: JsStr, needle: JsStr, from: usize) -> Option<usize> {
        match (self.str_units(s), self.str_units(needle)) {
            (StrUnits::Latin1(hay), StrUnits::Latin1(n)) => find_last_units(hay, n, from),
            (StrUnits::Utf16(hay), StrUnits::Utf16(n)) => find_last_units(hay, n, from),
            _ => self.with_units(needle, |n| {
                self.with_units(s, |hay| find_last_units(hay, n, from))
            }),
        }
    }

    /// Whether string `needle` is in `s` at `at` (without widening either).
    #[must_use]
    pub fn str_has_at(&self, s: JsStr, needle: JsStr, at: usize) -> bool {
        fn same(wide: &[u16], narrow: &[u8]) -> bool {
            wide.iter().zip(narrow).all(|(&w, &n)| w == u16::from(n))
        }
        match (self.str_units(s), self.str_units(needle)) {
            (StrUnits::Latin1(hay), StrUnits::Latin1(n)) => {
                hay.get(at..).is_some_and(|hay| hay.starts_with(n))
            }
            (StrUnits::Utf16(hay), StrUnits::Utf16(n)) => {
                hay.get(at..).is_some_and(|hay| hay.starts_with(n))
            }
            (StrUnits::Utf16(hay), StrUnits::Latin1(n)) => at
                .checked_add(n.len())
                .and_then(|end| hay.get(at..end))
                .is_some_and(|hay| same(hay, n)),
            (StrUnits::Latin1(hay), StrUnits::Utf16(n)) => at
                .checked_add(n.len())
                .and_then(|end| hay.get(at..end))
                .is_some_and(|hay| same(n, hay)),
        }
    }

    /// Finds `needle` at or after `from`.
    #[must_use]
    pub fn str_find(&self, s: JsStr, needle: &[u16], from: usize) -> Option<usize> {
        let hay = self.str_units(s);
        if needle.is_empty() {
            return (from <= hay.len()).then_some(from);
        }
        if needle.len() > hay.len() || from > hay.len() - needle.len() {
            return None;
        }
        match hay {
            StrUnits::Utf16(hay) => find_units(hay, needle, from),
            StrUnits::Latin1(hay) => {
                if needle.iter().any(|&u| u >= 0x100) {
                    return None;
                }
                let narrow: Vec<u8> = needle.iter().map(|&u| latin1(u)).collect();
                find_units(hay, &narrow, from)
            }
        }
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

    /// Finds string `needle` at or after `from` (see [`Heap::str_find_str`]).
    #[must_use]
    pub fn find_str(self, needle: Self, from: usize, heap: &Heap) -> Option<usize> {
        heap.str_find_str(self, needle, from)
    }

    /// Finds the last string `needle` at or before `from` (see [`Heap::str_find_last_str`]).
    #[must_use]
    pub fn find_last_str(self, needle: Self, from: usize, heap: &Heap) -> Option<usize> {
        heap.str_find_last_str(self, needle, from)
    }

    /// Whether string `needle` is at `at` (see [`Heap::str_has_at`]).
    #[must_use]
    pub fn has_at(self, needle: Self, at: usize, heap: &Heap) -> bool {
        heap.str_has_at(self, needle, at)
    }

    /// Appends the code units to `out` (see [`Heap::extend_units`]).
    pub fn append_to(self, out: &mut Vec<u16>, heap: &Heap) {
        heap.extend_units(self, 0, usize::MAX, out);
    }

    /// The code units (see [`Heap::units`]: prefer [`JsStr::append_to`] and the `Heap`
    /// readers, which do not widen one-byte strings).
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
/// A code unit below 256 as its Latin-1 byte.
#[allow(clippy::cast_possible_truncation)] // Callers check `u < 0x100`.
const fn latin1(u: u16) -> u8 {
    u as u8
}

fn find_units<T: Copy + PartialEq>(hay: &[T], needle: &[T], from: usize) -> Option<usize> {
    let first = needle[0];
    let last = hay.len() - needle.len();
    let mut i = from;
    while i <= last {
        // Skip blocks of eight with no candidate.
        while i + 8 <= last + 1 {
            let block: &[T; 8] = hay[i..i + 8].try_into().ok()?;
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

fn find_last_units<T: Copy + PartialEq>(hay: &[T], needle: &[T], from: usize) -> Option<usize> {
    let last = hay.len().checked_sub(needle.len())?.min(from);
    let Some((&first, rest)) = needle.split_first() else {
        return Some(last);
    };
    let mut end = last + 1;
    while let Some(i) = hay[..end].iter().rposition(|&unit| unit == first) {
        if hay[i + 1..i + needle.len()] == *rest {
            return Some(i);
        }
        end = i;
    }
    None
}
