//! `%TypedArray%`, the eleven typed array constructors, and the integer-indexed element model.

use std::ops::Range;
use std::sync::Arc;

use super::iterator::create_array_iterator;
use super::{arg, getter, incompatible};
use crate::atoms::{names, symbols};
use crate::bigint::BigInt;
use crate::object::{
    BufferData, IterKind, NativeFnPtr, NativeImpl, ObjectKind, TaKind, TypedArrayData,
};
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, WRITABLE};
use crate::string::JsStr;
use crate::value::{Gc, JsResult, PropertyKey, Val, Value};

#[allow(clippy::cast_precision_loss)]
const fn num(n: usize) -> Value {
    Value::Number(n as f64)
}

/// Decodes the little-endian bytes of an element that is a number; `None` for `BigInt`s.
#[inline]
fn decode_number(kind: TaKind, b: &[u8]) -> Option<f64> {
    Some(match (kind, b) {
        (TaKind::Uint8 | TaKind::Uint8Clamped, &[a]) => f64::from(a),
        (TaKind::Int8, &[a]) => f64::from(a.cast_signed()),
        (TaKind::Int16, &[a, b]) => f64::from(i16::from_le_bytes([a, b])),
        (TaKind::Uint16, &[a, b]) => f64::from(u16::from_le_bytes([a, b])),
        (TaKind::Float16, &[a, b]) => crate::float16::f16_bits_to_f64(u16::from_le_bytes([a, b])),
        (TaKind::Int32, &[a, b, c, d]) => f64::from(i32::from_le_bytes([a, b, c, d])),
        (TaKind::Uint32, &[a, b, c, d]) => f64::from(u32::from_le_bytes([a, b, c, d])),
        (TaKind::Float32, &[a, b, c, d]) => f64::from(f32::from_le_bytes([a, b, c, d])),
        (TaKind::Float64, b) => f64::from_le_bytes(b.try_into().ok()?),
        _ => return None,
    })
}

/// Decodes little-endian element bytes (`BigInt` elements are allocated in `heap`).
pub fn decode(kind: TaKind, b: &[u8], heap: &mut crate::heap::Heap) -> Value {
    let b = &b[..kind.size()];
    if let Some(n) = decode_number(kind, b) {
        return Value::Number(n);
    }
    let mut a = [0_u8; 8];
    a.copy_from_slice(b);
    let n = if kind == TaKind::BigInt64 {
        BigInt::from_i64(i64::from_le_bytes(a))
    } else {
        BigInt::from_u64(u64::from_le_bytes(a))
    };
    Value::bigint_in(n, heap)
}

/// The bytes of an element in memory that threads share.
#[cold]
fn shared_element(data: &BufferData, at: &Range<usize>) -> Option<[u8; 8]> {
    let mut bytes = [0; 8];
    let is_there = data.shared.as_ref()?.read(at.start, &mut bytes[..at.len()]);
    is_there.then_some(bytes)
}

#[cold]
fn put_shared(data: &BufferData, at: usize, bytes: &[u8]) -> bool {
    data.shared
        .as_ref()
        .is_some_and(|shared| shared.write(at, bytes))
}

/// The little-endian bytes of a number as an element: the first ones, as many as an element has.
/// Not for `BigInt`s.
#[inline]
fn encode_number(kind: TaKind, n: f64) -> [u8; 8] {
    let four = |[a, b, c, d]: [u8; 4]| [a, b, c, d, 0, 0, 0, 0];
    match kind {
        TaKind::Float64 => n.to_le_bytes(),
        #[allow(clippy::cast_possible_truncation)]
        TaKind::Float32 => four((n as f32).to_le_bytes()),
        TaKind::Float16 => four(u32::from(crate::float16::f64_to_f16_bits(n)).to_le_bytes()),
        TaKind::Uint8Clamped => four(u32::from(clamped(n)).to_le_bytes()),
        // The lower bytes are those of the smaller kinds.
        _ => four(crate::number::to_uint32(n).to_le_bytes()),
    }
}

/// `ToUint8Clamp`.
fn clamped(n: f64) -> u8 {
    let c = if n.is_nan() || n <= 0.0 {
        0.0
    } else if n >= 255.0 {
        255.0
    } else {
        let f = n.floor();
        if n - f > 0.5 || ((n - f - 0.5).abs() < f64::EPSILON && f % 2.0 != 0.0) {
            f + 1.0
        } else {
            f
        }
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let byte = c as u8;
    byte
}

/// Encodes an already-converted element value (a number or `BigInt`) as little-endian bytes.
#[must_use]
pub fn encode(kind: TaKind, v: &Value, heap: &crate::heap::Heap) -> Vec<u8> {
    let n = match v {
        Value::Number(n) => *n,
        _ => 0.0,
    };
    let int = |m: f64| -> u64 {
        BigInt::from_f64(crate::number::to_integer_or_infinity(m).clamp(-1e300, 1e300))
            .as_uint_n(64)
            .to_i64_wrapping()
            .cast_unsigned()
    };
    match kind {
        TaKind::BigInt64 | TaKind::BigUint64 => {
            let bits = match v {
                Value::BigInt(b) => b.get(heap).to_i64_wrapping().cast_unsigned(),
                _ => int(n),
            };
            bits.to_le_bytes().to_vec()
        }
        _ => encode_number(kind, n)[..kind.size()].to_vec(),
    }
}

/// Normalizes a numeric value to what the element type stores (for comparisons).
pub fn coerce_int(kind: TaKind, v: &Value, heap: &mut crate::heap::Heap) -> Value {
    let bytes = encode(kind, v, heap);
    decode(kind, &bytes, heap)
}

/// Converts a JavaScript value to an element value (`ToNumber` or `ToBigInt`).
///
/// # Errors
///
/// * The conversion throws.
pub fn to_element(rt: &mut Runtime, kind: TaKind, v: &Value) -> JsResult<Value> {
    if kind.is_bigint() {
        Ok(Value::BigInt(rt.to_bigint(v)?))
    } else {
        Ok(Value::Number(rt.to_number(v)?))
    }
}

impl Runtime {
    /// The typed array data of `g`.
    pub(crate) fn typed_array(&self, g: Gc) -> Option<TypedArrayData> {
        match &self.heap.obj(g).kind {
            ObjectKind::TypedArray(t) => Some((**t).clone()),
            _ => None,
        }
    }

    /// The view and its buffer if `g` is a typed array.
    #[inline]
    fn ta_parts(&self, g: Gc) -> Option<(&TypedArrayData, &BufferData)> {
        let ObjectKind::TypedArray(t) = &self.heap.obj(g).kind else {
            return None;
        };
        Some((t, self.buffer(t.buffer)?))
    }

    /// The current element count, or `None` when detached or out of bounds.
    pub(crate) fn ta_length(&self, g: Gc) -> Option<usize> {
        let (t, b) = self.ta_parts(g)?;
        t.length_in(b)
    }

    /// The kind of element `i`, its buffer and where it is there, if there is one now.
    #[inline]
    pub(super) fn ta_place(&self, g: Gc, i: usize) -> Option<(TaKind, Gc, Range<usize>)> {
        let (t, b) = self.ta_parts(g)?;
        if i >= t.length_in(b)? {
            return None;
        }
        let size = t.kind.size();
        let at = t.offset + i * size;
        Some((t.kind, t.buffer, at..at + size))
    }

    /// Element `i` of a typed array if there is one and it is a number.
    #[inline(never)] // The loop of the interpreter stays small.
    pub(crate) fn ta_read(&self, g: Gc, i: u32) -> Option<Val> {
        let (t, data) = self.ta_parts(g)?;
        if i as usize >= t.length_in(data)? {
            return None;
        }
        let size = t.kind.size();
        let at = t.offset + i as usize * size;
        let n = match data.bytes.get(at..at + size) {
            Some(bytes) => decode_number(t.kind, bytes)?,
            None => decode_number(t.kind, &shared_element(data, &(at..at + size))?[..size])?,
        };
        Some(Val::number(n))
    }

    /// Sets element `i` of a typed array to a number; returns whether it did: there is one, and it
    /// is no `BigInt`.
    #[inline(never)] // As above.
    pub(crate) fn ta_write(&mut self, g: Gc, i: u32, n: f64) -> bool {
        let Some((kind, buffer, at)) = self.ta_place(g, i as usize) else {
            return false;
        };
        if kind.is_bigint() {
            return false;
        }
        let Some(data) = self.buffer_mut(buffer) else {
            return false;
        };
        let raw = &encode_number(kind, n)[..kind.size()];
        if let Some(place) = data.bytes.get_mut(at.clone()) {
            place.copy_from_slice(raw);
            return true;
        }
        put_shared(data, at.start, raw)
    }

    /// Whether two buffers have no byte in common.
    fn is_copied_at_once(&self, from: Gc, to: Gc) -> bool {
        let shared = |g| self.buffer(g).and_then(|b| b.shared.as_ref());
        from != to
            && !shared(from)
                .zip(shared(to))
                .is_some_and(|(from, to)| Arc::ptr_eq(from, to))
    }

    /// The `length` of a typed array if `getter` is the function that gives it.
    pub(crate) fn ta_length_by(&self, getter: Gc, g: Gc) -> Option<Val> {
        let ObjectKind::Native(f) = &self.heap.obj(getter).kind else {
            return None;
        };
        let NativeImpl::Builtin(f) = f.imp else {
            return None;
        };
        if !std::ptr::fn_addr_eq(f, get_length as NativeFnPtr) {
            return None;
        }
        let (t, b) = self.ta_parts(g)?;
        #[allow(clippy::cast_precision_loss)] // No buffer is that long.
        let length = t.length_in(b).unwrap_or(0) as f64;
        Some(Val::number(length))
    }

    /// Reads element `i` (the caller checked the index).
    pub(crate) fn ta_get(&mut self, g: Gc, i: usize) -> Value {
        let Some((kind, buffer, at)) = self.ta_place(g, i) else {
            return Value::Undefined;
        };
        let mut bytes = [0_u8; 8];
        let Some(data) = self.buffer(buffer) else {
            return Value::Undefined;
        };
        if let Some(from) = data.bytes.get(at.clone()) {
            bytes[..from.len()].copy_from_slice(from);
        } else if let Some(shared) = shared_element(data, &at) {
            bytes = shared;
        }
        decode(kind, &bytes, &mut self.heap)
    }

    /// Writes an already-converted element value at `i` if the index is still valid.
    pub(crate) fn ta_put(&mut self, g: Gc, i: usize, v: &Value) {
        let Some((kind, buffer, at)) = self.ta_place(g, i) else {
            return;
        };
        let raw = encode(kind, v, &self.heap);
        if let Some(b) = self.buffer_mut(buffer) {
            match b.bytes.get_mut(at.clone()) {
                Some(place) => place.copy_from_slice(&raw),
                None => {
                    put_shared(b, at.start, &raw);
                }
            }
        }
    }

    /// `CanonicalNumericIndexString` for a property key: `Some(index)` (possibly invalid as an
    /// element index) when the key is numeric.
    pub(crate) fn numeric_key(&self, key: PropertyKey) -> Option<f64> {
        match key {
            PropertyKey::Index(i) => Some(f64::from(i)),
            PropertyKey::Atom(a) => {
                if self.atoms.is_symbol(a) {
                    return None;
                }
                let s = self.atoms.string(a)?;
                // A canonical numeric string starts with a digit, `-`, `I` (Infinity) or `N`
                // (NaN): names like `length` are rejected without parsing them as numbers.
                let first = *s.units().first()?;
                if !matches!(first, 0x30..=0x39 | 0x2D | 0x49 | 0x4E) {
                    return None;
                }
                if s.eq_str("-0") {
                    return Some(-0.0);
                }
                let n = crate::number::string_to_number(s.units());
                if s.eq_str(&crate::number::number_to_string(n)) {
                    Some(n)
                } else {
                    None
                }
            }
        }
    }

    /// For a typed array and a canonical numeric key, the numeric index.
    pub(crate) fn ta_numeric(&self, g: Gc, key: PropertyKey) -> Option<f64> {
        if !matches!(self.heap.obj(g).kind, ObjectKind::TypedArray(_)) {
            return None;
        }
        self.numeric_key(key)
    }

    /// `[[DefineOwnProperty]]` for a numeric key of a typed array.
    pub(crate) fn ta_define(
        &mut self,
        g: Gc,
        n: f64,
        desc: &crate::runtime::ops::PropDesc,
    ) -> JsResult<bool> {
        if self.ta_valid_index(g, n).is_none()
            || desc.configurable == Some(false)
            || desc.enumerable == Some(false)
            || desc.is_accessor()
            || desc.writable == Some(false)
        {
            return Ok(false);
        }
        if let Some(v) = &desc.value {
            self.ta_set_element(g, n, v)?;
        }
        Ok(true)
    }

    /// `IsValidIntegerIndex`.
    pub(crate) fn ta_valid_index(&self, g: Gc, n: f64) -> Option<usize> {
        if n.fract() != 0.0 || (n == 0.0 && n.is_sign_negative()) || n < 0.0 {
            return None;
        }
        let len = self.ta_length(g)?;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        if n < len as f64 {
            Some(n as usize)
        } else {
            None
        }
    }

    /// `TypedArraySetElement`.
    pub(crate) fn ta_set_element(&mut self, g: Gc, n: f64, v: &Value) -> JsResult<()> {
        let Some(t) = self.typed_array(g) else {
            return Ok(());
        };
        let value = to_element(self, t.kind, v)?;
        if let Some(i) = self.ta_valid_index(g, n) {
            self.ta_put(g, i, &value);
        }
        Ok(())
    }

    fn ta_proto(&self, kind: TaKind) -> Gc {
        self.intrinsics.typed_arrays[kind.index()].1
    }

    /// Allocates a typed array of `len` zeroed elements.
    pub(crate) fn allocate_typed_array(
        &mut self,
        kind: TaKind,
        proto: Gc,
        len: u64,
    ) -> JsResult<Gc> {
        let Some(bytes) = len.checked_mul(kind.size() as u64) else {
            return self.range_error("invalid typed array length");
        };
        let bp = self.intrinsics.array_buffer_prototype;
        let buffer = self.allocate_buffer(bp, bytes, None, false)?;
        Ok(self.view_of(kind, proto, buffer, usize::try_from(len).unwrap_or(0)))
    }

    /// A `Uint8Array` that takes `bytes` over.
    pub(crate) fn typed_array_of(&mut self, proto: Gc, bytes: Vec<u8>) -> JsResult<Gc> {
        let len = bytes.len();
        let buffer = self.buffer_of(bytes)?;
        Ok(self.view_of(TaKind::Uint8, proto, buffer, len))
    }

    /// A view of the first `len` elements of a buffer.
    fn view_of(&mut self, kind: TaKind, proto: Gc, buffer: Gc, len: usize) -> Gc {
        self.new_object_with(
            Some(proto),
            ObjectKind::TypedArray(Box::new(TypedArrayData {
                kind,
                buffer,
                offset: 0,
                length: Some(len),
            })),
        )
    }
}

fn this_ta(rt: &mut Runtime, this: &Value, method: &str) -> JsResult<(Gc, TypedArrayData)> {
    if let Value::Object(g) = this
        && let Some(t) = rt.typed_array(*g)
    {
        return Ok((*g, t));
    }
    incompatible(rt, method)
}

/// `ValidateTypedArray`: returns the object, data and current length.
fn validate(rt: &mut Runtime, this: &Value, method: &str) -> JsResult<(Gc, TypedArrayData, usize)> {
    // Counted once per call on the shared counter; the loops check by index (`loop_tick`).
    rt.native_tick()?;
    let (g, t) = this_ta(rt, this, method)?;
    let Some(len) = rt.ta_length(g) else {
        return rt.type_error(&format!(
            "{method}: typed array is detached or out of bounds"
        ));
    };
    Ok((g, t, len))
}

#[allow(clippy::too_many_lines)] // A flat list of definitions.
pub fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let tap = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    let ta = rt.native_fn("TypedArray", 0, typed_array_abstract, true);
    rt.define_value(ta, names::PROTOTYPE.into(), Value::Object(tap), 0);
    rt.define_value(
        tap,
        names::CONSTRUCTOR.into(),
        Value::Object(ta),
        WRITABLE | CONFIGURABLE,
    );
    rt.intrinsics.typed_array = ta;
    rt.intrinsics.typed_array_prototype = tap;
    rt.define_method(ta, "from", 1, from);
    rt.define_method(ta, "of", 0, of);
    getter(rt, ta, symbols::SPECIES.into(), "[Symbol.species]", species);
    let gs: &[(&str, crate::object::NativeFnPtr)] = &[
        ("buffer", get_buffer),
        ("byteLength", get_byte_length),
        ("byteOffset", get_byte_offset),
        ("length", get_length),
    ];
    for (n, f) in gs {
        let k = rt.atoms.key_str(n);
        getter(rt, tap, k, n, *f);
    }
    getter(
        rt,
        tap,
        symbols::TO_STRING_TAG.into(),
        "[Symbol.toStringTag]",
        to_string_tag,
    );
    let methods: &[(&str, u32, crate::object::NativeFnPtr)] = &[
        ("at", 1, at),
        ("copyWithin", 2, copy_within),
        ("entries", 0, |rt, t, _, _| iter(rt, t, IterKind::Entries)),
        ("every", 1, |rt, t, a, _| predicate(rt, t, a, Pred::Every)),
        ("fill", 1, fill),
        ("filter", 1, filter),
        ("find", 1, |rt, t, a, _| predicate(rt, t, a, Pred::Find)),
        ("findIndex", 1, |rt, t, a, _| {
            predicate(rt, t, a, Pred::FindIndex)
        }),
        ("findLast", 1, |rt, t, a, _| {
            predicate(rt, t, a, Pred::FindLast)
        }),
        ("findLastIndex", 1, |rt, t, a, _| {
            predicate(rt, t, a, Pred::FindLastIndex)
        }),
        ("forEach", 1, |rt, t, a, _| {
            predicate(rt, t, a, Pred::ForEach)
        }),
        ("includes", 1, |rt, t, a, _| {
            search(rt, t, a, Search::Includes)
        }),
        ("indexOf", 1, |rt, t, a, _| {
            search(rt, t, a, Search::IndexOf)
        }),
        ("join", 1, join),
        ("keys", 0, |rt, t, _, _| iter(rt, t, IterKind::Keys)),
        ("lastIndexOf", 1, |rt, t, a, _| {
            search(rt, t, a, Search::LastIndexOf)
        }),
        ("map", 1, map),
        ("reduce", 1, |rt, t, a, _| reduce(rt, t, a, false)),
        ("reduceRight", 1, |rt, t, a, _| reduce(rt, t, a, true)),
        ("reverse", 0, reverse),
        ("set", 1, set),
        ("slice", 2, slice),
        ("some", 1, |rt, t, a, _| predicate(rt, t, a, Pred::Some)),
        ("sort", 1, sort),
        ("subarray", 2, subarray),
        ("toLocaleString", 0, to_locale_string),
        ("toReversed", 0, to_reversed),
        ("toSorted", 1, to_sorted),
        ("with", 2, with),
    ];
    for (n, l, f) in methods {
        rt.define_method(tap, n, *l, *f);
    }
    let values = rt.define_method_eager(tap, "values", 0, |rt, t, _, _| {
        iter(rt, t, IterKind::Values)
    });
    rt.define_value(
        tap,
        symbols::ITERATOR.into(),
        Value::Object(values),
        WRITABLE | CONFIGURABLE,
    );
    let ap = rt.intrinsics.array_prototype;
    let ts = rt.get(ap, names::TO_STRING.into()).unwrap_or_default();
    rt.define_value(tap, names::TO_STRING.into(), ts, WRITABLE | CONFIGURABLE);

    let ctors: [crate::object::NativeFnPtr; 12] = [
        |rt, _, a, nt| construct(rt, a, nt, TaKind::Int8),
        |rt, _, a, nt| construct(rt, a, nt, TaKind::Uint8),
        |rt, _, a, nt| construct(rt, a, nt, TaKind::Uint8Clamped),
        |rt, _, a, nt| construct(rt, a, nt, TaKind::Int16),
        |rt, _, a, nt| construct(rt, a, nt, TaKind::Uint16),
        |rt, _, a, nt| construct(rt, a, nt, TaKind::Int32),
        |rt, _, a, nt| construct(rt, a, nt, TaKind::Uint32),
        |rt, _, a, nt| construct(rt, a, nt, TaKind::BigInt64),
        |rt, _, a, nt| construct(rt, a, nt, TaKind::BigUint64),
        |rt, _, a, nt| construct(rt, a, nt, TaKind::Float16),
        |rt, _, a, nt| construct(rt, a, nt, TaKind::Float32),
        |rt, _, a, nt| construct(rt, a, nt, TaKind::Float64),
    ];
    let g = rt.intrinsics.global;
    for (kind, f) in TaKind::ALL.into_iter().zip(ctors) {
        let p = rt.new_object_with(Some(tap), ObjectKind::Ordinary);
        let c = rt.native_fn(kind.name(), 3, f, true);
        rt.heap.set_proto(c, Some(ta), &rt.shapes);
        rt.define_value(c, names::PROTOTYPE.into(), Value::Object(p), 0);
        rt.define_value(
            p,
            names::CONSTRUCTOR.into(),
            Value::Object(c),
            WRITABLE | CONFIGURABLE,
        );
        let bpe = rt.atoms.key_str("BYTES_PER_ELEMENT");
        rt.define_value(c, bpe, num(kind.size()), 0);
        rt.define_value(p, bpe, num(kind.size()), 0);
        let k = rt.atoms.key_str(kind.name());
        rt.define_value(g, k, Value::Object(c), WRITABLE | CONFIGURABLE);
        rt.intrinsics.typed_arrays[kind.index()] = (c, p);
    }
}

fn typed_array_abstract(
    rt: &mut Runtime,
    _: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    rt.type_error("Abstract class TypedArray not directly constructable")
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn species(_: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(this.clone())
}

#[allow(clippy::too_many_lines)] // The constructor's four argument forms.
fn construct(
    rt: &mut Runtime,
    args: &[Value],
    nt: Option<&Value>,
    kind: TaKind,
) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error(&format!("Constructor {} requires 'new'", kind.name()));
    };
    let default = rt.ta_proto(kind);
    let first = arg(args, 0);
    let Value::Object(src) = first else {
        let len = rt.to_index(&first)?;
        let proto = rt.proto_from_ctor(Some(nt), default)?;
        return Ok(Value::Object(rt.allocate_typed_array(kind, proto, len)?));
    };
    if let Some(st) = rt.typed_array(src) {
        let proto = rt.proto_from_ctor(Some(nt), default)?;
        let Some(len) = rt.ta_length(src) else {
            return rt.type_error("source typed array is detached or out of bounds");
        };
        if st.kind.is_bigint() != kind.is_bigint() {
            return rt.type_error("cannot mix BigInt and Number typed arrays");
        }
        let g = rt.allocate_typed_array(kind, proto, len as u64)?;
        for i in 0..len {
            rt.loop_tick(i as u64)?;
            let v = rt.ta_get(src, i);
            rt.ta_put(g, i, &v);
        }
        return Ok(Value::Object(g));
    }
    if let Some(b) = rt.buffer(src) {
        let resizable = b.max_len.is_some();
        let offset = rt.to_index(&arg(args, 1))?;
        if offset % kind.size() as u64 != 0 {
            return rt.range_error("start offset must be a multiple of the element size");
        }
        let len_arg = arg(args, 2);
        let new_len = if len_arg.is_undefined() {
            None
        } else {
            Some(rt.to_index(&len_arg)?)
        };
        let proto = rt.proto_from_ctor(Some(nt), default)?;
        if rt.is_detached(src) {
            return rt.type_error("ArrayBuffer is detached");
        }
        let buf_len = rt.buffer(src).map_or(0, BufferData::len) as u64;
        let length = match new_len {
            None if resizable => {
                if offset > buf_len {
                    return rt.range_error("start offset is outside the bounds of the buffer");
                }
                None
            }
            None => {
                if !buf_len.is_multiple_of(kind.size() as u64) {
                    return rt.range_error("buffer length must be a multiple of the element size");
                }
                if offset > buf_len {
                    return rt.range_error("start offset is outside the bounds of the buffer");
                }
                Some((buf_len - offset) / kind.size() as u64)
            }
            Some(l) => {
                if offset + l * kind.size() as u64 > buf_len {
                    return rt.range_error("invalid typed array length");
                }
                Some(l)
            }
        };
        return Ok(Value::Object(rt.new_object_with(
            Some(proto),
            ObjectKind::TypedArray(Box::new(TypedArrayData {
                kind,
                buffer: src,
                offset: usize::try_from(offset).unwrap_or(0),
                length: length.map(|l| usize::try_from(l).unwrap_or(0)),
            })),
        )));
    }
    // An iterable or array-like object.
    let proto = rt.proto_from_ctor(Some(nt), default)?;
    let values = if let Some(m) = rt.get_method(&first, symbols::ITERATOR.into())? {
        let it = rt.call(&m, &first, &[])?;
        if !it.is_object() {
            return rt.type_error("iterator is not an object");
        }
        let next = rt.get_v(&it, names::NEXT.into())?;
        rt.list_from_iterator(&it, &next)?
    } else {
        rt.list_from_array_like(&first)?
    };
    let g = rt.allocate_typed_array(kind, proto, values.len() as u64)?;
    for (i, v) in values.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)]
        rt.ta_set_element(g, i as f64, v)?;
    }
    Ok(Value::Object(g))
}

/// `TypedArrayCreateFromConstructor` with a length argument list, validated.
fn create_from_ctor(
    rt: &mut Runtime,
    ctor: &Value,
    args: &[Value],
    min_len: Option<usize>,
) -> JsResult<Gc> {
    let r = rt.construct(ctor, args, None)?;
    let Value::Object(g) = r else {
        return rt.type_error("constructor did not return a typed array");
    };
    if rt.typed_array(g).is_none() {
        return rt.type_error("constructor did not return a typed array");
    }
    let Some(len) = rt.ta_length(g) else {
        return rt.type_error("typed array is detached or out of bounds");
    };
    if let Some(m) = min_len
        && len < m
    {
        return rt.type_error("constructed typed array is too short");
    }
    Ok(g)
}

/// `TypedArraySpeciesCreate`.
fn species_create(
    rt: &mut Runtime,
    exemplar: Gc,
    args: &[Value],
    min_len: Option<usize>,
) -> JsResult<Gc> {
    let kind = rt.typed_array(exemplar).map_or(TaKind::Uint8, |t| t.kind);
    let default = rt.intrinsics.typed_arrays[kind.index()].0;
    let ctor = rt.species_constructor(exemplar, default)?;
    let g = create_from_ctor(rt, &ctor, args, min_len)?;
    if rt
        .typed_array(g)
        .is_some_and(|t| t.kind.is_bigint() != kind.is_bigint())
    {
        return rt
            .type_error("species constructor returned a typed array of a different content type");
    }
    Ok(g)
}

fn from(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if !rt.is_constructor(this) {
        return rt.type_error("TypedArray.from: this is not a constructor");
    }
    let source = arg(args, 0);
    let mapfn = arg(args, 1);
    let this_arg = arg(args, 2);
    let mapping = !mapfn.is_undefined();
    if mapping && !rt.is_callable(&mapfn) {
        return rt.type_error("TypedArray.from: mapper is not a function");
    }
    let values = if let Some(m) = rt.get_method(&source, symbols::ITERATOR.into())? {
        let it = rt.call(&m, &source, &[])?;
        if !it.is_object() {
            return rt.type_error("iterator is not an object");
        }
        let next = rt.get_v(&it, names::NEXT.into())?;
        rt.list_from_iterator(&it, &next)?
    } else {
        rt.list_from_array_like(&source)?
    };
    let g = create_from_ctor(rt, this, &[num(values.len())], Some(values.len()))?;
    let mut mapper = rt.callback(&mapfn, &this_arg);
    for (k, v) in values.into_iter().enumerate() {
        let v = if mapping {
            rt.call_callback(&mut mapper, &[Val::from(v), Val::from(num(k))])?
                .into_value()
        } else {
            v
        };
        #[allow(clippy::cast_precision_loss)]
        rt.ta_set_element(g, k as f64, &v)?;
    }
    Ok(Value::Object(g))
}

fn of(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if !rt.is_constructor(this) {
        return rt.type_error("TypedArray.of: this is not a constructor");
    }
    let g = create_from_ctor(rt, this, &[num(args.len())], Some(args.len()))?;
    for (k, v) in args.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)]
        rt.ta_set_element(g, k as f64, v)?;
    }
    Ok(Value::Object(g))
}

fn get_buffer(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (_, t) = this_ta(rt, this, "get TypedArray.prototype.buffer")?;
    Ok(Value::Object(t.buffer))
}

fn get_byte_length(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (g, t) = this_ta(rt, this, "get TypedArray.prototype.byteLength")?;
    Ok(num(rt.ta_length(g).map_or(0, |l| l * t.kind.size())))
}

fn get_byte_offset(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (g, t) = this_ta(rt, this, "get TypedArray.prototype.byteOffset")?;
    Ok(num(if rt.ta_length(g).is_some() {
        t.offset
    } else {
        0
    }))
}

fn get_length(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, _) = this_ta(rt, this, "get TypedArray.prototype.length")?;
    Ok(num(rt.ta_length(g).unwrap_or(0)))
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn to_string_tag(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let Value::Object(g) = this else {
        return Ok(Value::Undefined);
    };
    Ok(rt.typed_array(*g).map_or(Value::Undefined, |t| {
        Value::string_in(t.kind.name(), &mut rt.heap)
    }))
}

fn iter(rt: &mut Runtime, this: &Value, kind: IterKind) -> JsResult<Value> {
    let (g, _, _) = validate(rt, this, "TypedArray iteration")?;
    Ok(create_array_iterator(rt, g, kind))
}

/// Relative index: `ToIntegerOrInfinity` then clamp into `0..=len`.
fn rel(rt: &mut Runtime, v: &Value, len: usize, default: usize) -> JsResult<usize> {
    if v.is_undefined() {
        return Ok(default);
    }
    let n = rt.to_integer(v)?;
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    Ok(if n < 0.0 {
        (len as f64 + n).max(0.0) as usize
    } else {
        n.min(len as f64) as usize
    })
}

fn at(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, _, len) = validate(rt, this, "TypedArray.prototype.at")?;
    let n = rt.to_integer(&arg(args, 0))?;
    #[allow(clippy::cast_precision_loss)]
    let k = if n >= 0.0 { n } else { len as f64 + n };
    Ok(rt
        .ta_valid_index(g, k)
        .map_or(Value::Undefined, |i| rt.ta_get(g, i)))
}

fn copy_within(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (g, t, len) = validate(rt, this, "TypedArray.prototype.copyWithin")?;
    let to = rel(rt, &arg(args, 0), len, 0)?;
    let from = rel(rt, &arg(args, 1), len, 0)?;
    let end = rel(rt, &arg(args, 2), len, len)?;
    let count = end.saturating_sub(from).min(len - to);
    if count > 0 {
        let Some(new_len) = rt.ta_length(g) else {
            return rt.type_error("typed array is detached or out of bounds");
        };
        let size = t.kind.size();
        let byte_len = new_len * size;
        let to_b = to * size;
        let from_b = from * size;
        let mut n = count * size;
        if from_b + n > byte_len {
            n = byte_len.saturating_sub(from_b);
        }
        if to_b + n > byte_len {
            n = byte_len.saturating_sub(to_b);
        }
        if let Some(b) = rt.buffer_mut(t.buffer) {
            let base = t.offset;
            let part = base + from_b.min(to_b)..base + from_b.max(to_b) + n;
            let (from, to) = (base + from_b - part.start, base + to_b - part.start);
            b.change(part, |bytes| bytes.copy_within(from..from + n, to));
        }
    }
    Ok(Value::Object(g))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pred {
    Every,
    Some,
    Find,
    FindIndex,
    FindLast,
    FindLastIndex,
    ForEach,
}

fn predicate(rt: &mut Runtime, this: &Value, args: &[Value], pred: Pred) -> JsResult<Value> {
    let (g, _, len) = validate(rt, this, "TypedArray.prototype method")?;
    let callback = arg(args, 0);
    if !rt.is_callable(&callback) {
        return rt.throw_not_callable(&callback);
    }
    let mut cb = rt.callback(&callback, &arg(args, 1));
    let reverse = matches!(pred, Pred::FindLast | Pred::FindLastIndex);
    for step in 0..len {
        let k = if reverse { len - 1 - step } else { step };
        let v = rt.ta_get(g, k);
        let r = rt
            .call_callback(&mut cb, &[Val::from(&v), Val::from(num(k)), Val::object(g)])?
            .truthy(&rt.heap);
        match pred {
            Pred::Every if !r => return Ok(Value::Bool(false)),
            Pred::Some if r => return Ok(Value::Bool(true)),
            Pred::Find | Pred::FindLast if r => return Ok(v),
            Pred::FindIndex | Pred::FindLastIndex if r => return Ok(num(k)),
            _ => {}
        }
    }
    Ok(match pred {
        Pred::Every => Value::Bool(true),
        Pred::Some => Value::Bool(false),
        Pred::FindIndex | Pred::FindLastIndex => Value::Number(-1.0),
        _ => Value::Undefined,
    })
}

/// Repeats `element` in `range`, whose bytes are there.
fn fill_bytes(buffer: &mut BufferData, range: Range<usize>, element: &[u8]) {
    let repeat = |bytes: &mut [u8]| {
        bytes[..element.len()].copy_from_slice(element);
        let mut done = element.len();
        while done < bytes.len() {
            let count = done.min(bytes.len() - done);
            bytes.copy_within(..count, done);
            done += count;
        }
    };
    if let Some(bytes) = buffer.bytes.get_mut(range.clone()) {
        repeat(bytes);
        return;
    }
    // What threads share is written from a part of it.
    let mut part = vec![0; range.len().min(4096)];
    repeat(&mut part);
    for at in range.clone().step_by(part.len()) {
        buffer.put(at, &part[..part.len().min(range.end - at)]);
    }
}

fn fill(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, t, len) = validate(rt, this, "TypedArray.prototype.fill")?;
    let v = to_element(rt, t.kind, &arg(args, 0))?;
    let start = rel(rt, &arg(args, 1), len, 0)?;
    let end = rel(rt, &arg(args, 2), len, len)?;
    let Some(new_len) = rt.ta_length(g) else {
        return rt.type_error("typed array is detached or out of bounds");
    };
    let end = end.min(new_len);
    if start < end {
        let element = encode(t.kind, &v, &rt.heap);
        let range = t.offset + start * element.len()..t.offset + end * element.len();
        if let Some(b) = rt.buffer_mut(t.buffer) {
            fill_bytes(b, range, &element);
        }
    }
    Ok(Value::Object(g))
}

fn filter(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, _, len) = validate(rt, this, "TypedArray.prototype.filter")?;
    let f = arg(args, 0);
    if !rt.is_callable(&f) {
        return rt.throw_not_callable(&f);
    }
    let mut cb = rt.callback(&f, &arg(args, 1));
    let mut kept = Vec::new();
    for k in 0..len {
        rt.loop_tick_building(k as u64, kept.capacity() * size_of::<Value>())?;
        let v = rt.ta_get(g, k);
        if rt
            .call_callback(&mut cb, &[Val::from(&v), Val::from(num(k)), Val::object(g)])?
            .truthy(&rt.heap)
        {
            kept.push(v);
        }
    }
    let a = species_create(rt, g, &[num(kept.len())], Some(kept.len()))?;
    for (i, v) in kept.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)]
        rt.ta_set_element(a, i as f64, v)?;
    }
    Ok(Value::Object(a))
}

#[derive(Clone, Copy)]
enum Search {
    Includes,
    IndexOf,
    LastIndexOf,
}

fn search(rt: &mut Runtime, this: &Value, args: &[Value], s: Search) -> JsResult<Value> {
    let (g, _, len) = validate(rt, this, "TypedArray.prototype search")?;
    let not_found = if matches!(s, Search::Includes) {
        Value::Bool(false)
    } else {
        Value::Number(-1.0)
    };
    if len == 0 {
        return Ok(not_found);
    }
    let target = arg(args, 0);
    if matches!(s, Search::LastIndexOf) {
        #[allow(clippy::cast_precision_loss)]
        let last = len as f64 - 1.0;
        let n = if args.len() > 1 {
            rt.to_integer(&args[1])?
        } else {
            last
        };
        let from = if n >= 0.0 {
            n.min(last)
        } else {
            last + 1.0 + n
        };
        if from < 0.0 {
            return Ok(not_found);
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let from = from as usize;
        for k in (0..=from).rev() {
            rt.loop_tick(k as u64)?;
            #[allow(clippy::cast_precision_loss)]
            let valid = rt.ta_valid_index(g, k as f64).is_some();
            if valid && rt.ta_get(g, k).strict_equals(&target, &rt.heap) {
                return Ok(num(k));
            }
        }
        return Ok(not_found);
    }
    let start = rel(rt, &arg(args, 1), len, 0)?;
    for k in start..len {
        rt.loop_tick(k as u64)?;
        let v = rt.ta_get(g, k);
        #[allow(clippy::cast_precision_loss)]
        let hit = if matches!(s, Search::Includes) {
            v.same_value_zero(&target, &rt.heap)
        } else {
            rt.ta_valid_index(g, k as f64).is_some() && v.strict_equals(&target, &rt.heap)
        };
        if hit {
            return Ok(if matches!(s, Search::Includes) {
                Value::Bool(true)
            } else {
                num(k)
            });
        }
    }
    Ok(not_found)
}

fn join(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, _, len) = validate(rt, this, "TypedArray.prototype.join")?;
    let sep = arg(args, 0);
    let sep = if sep.is_undefined() {
        JsStr::from_text(",", &mut rt.heap)
    } else {
        rt.to_string(&sep)?
    };
    let mut out: Vec<u16> = Vec::new();
    let mut checked = 0;
    for k in 0..len {
        rt.loop_tick_building(k as u64, out.len() * 4)?;
        if k > 0 {
            sep.append_to(&mut out, &rt.heap);
        }
        let v = rt.ta_get(g, k);
        if !v.is_undefined() {
            rt.to_string(&v)?.append_to(&mut out, &rt.heap);
        }
        rt.building(out.len(), &mut checked)?;
    }
    Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
}

fn map(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, _, len) = validate(rt, this, "TypedArray.prototype.map")?;
    let callback = arg(args, 0);
    if !rt.is_callable(&callback) {
        return rt.throw_not_callable(&callback);
    }
    let mut cb = rt.callback(&callback, &arg(args, 1));
    let a = species_create(rt, g, &[num(len)], Some(len))?;
    for k in 0..len {
        rt.loop_tick(k as u64)?;
        let v = rt.ta_get(g, k);
        let m = rt.call_callback(&mut cb, &[Val::from(v), Val::from(num(k)), Val::object(g)])?;
        #[allow(clippy::cast_precision_loss)]
        rt.ta_set_element(a, k as f64, &m.into_value())?;
    }
    Ok(Value::Object(a))
}

fn reduce(rt: &mut Runtime, this: &Value, args: &[Value], right: bool) -> JsResult<Value> {
    let (g, _, len) = validate(rt, this, "TypedArray.prototype.reduce")?;
    let f = arg(args, 0);
    if !rt.is_callable(&f) {
        return rt.throw_not_callable(&f);
    }
    let mut f = rt.callback(&f, &Value::Undefined);
    let mut it = (0..len).map(|k| if right { len - 1 - k } else { k });
    let mut acc = if args.len() > 1 {
        args[1].clone()
    } else {
        match it.next() {
            Some(k) => rt.ta_get(g, k),
            None => return rt.type_error("Reduce of empty array with no initial value"),
        }
    };
    for k in it {
        rt.loop_tick(k as u64)?;
        let v = rt.ta_get(g, k);
        acc = rt
            .call_callback(
                &mut f,
                &[
                    Val::from(acc),
                    Val::from(v),
                    Val::from(num(k)),
                    Val::object(g),
                ],
            )?
            .into_value();
    }
    Ok(acc)
}

fn reverse(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, _, len) = validate(rt, this, "TypedArray.prototype.reverse")?;
    reverse_elements(rt, g, len);
    Ok(Value::Object(g))
}

/// Reverses the `len` elements of `g`.
fn reverse_elements(rt: &mut Runtime, g: Gc, len: usize) {
    let Some(t) = rt.typed_array(g) else { return };
    let size = t.kind.size();
    if let Some(b) = rt.buffer_mut(t.buffer) {
        // All bytes reversed, then each element's put back in order.
        b.change(t.offset..t.offset + len * size, |bytes| {
            bytes.reverse();
            for element in bytes.chunks_exact_mut(size) {
                element.reverse();
            }
        });
    }
}

fn set(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, t) = this_ta(rt, this, "TypedArray.prototype.set")?;
    let offset = rt.to_integer(&arg(args, 1))?;
    if offset < 0.0 {
        return rt.range_error("offset is out of bounds");
    }
    let Some(target_len) = rt.ta_length(g) else {
        return rt.type_error("typed array is detached or out of bounds");
    };
    let source = arg(args, 0);
    if let Value::Object(sg) = source
        && let Some(st) = rt.typed_array(sg)
    {
        let Some(src_len) = rt.ta_length(sg) else {
            return rt.type_error("source typed array is detached or out of bounds");
        };
        if st.kind.is_bigint() != t.kind.is_bigint() {
            return rt.type_error("cannot mix BigInt and Number typed arrays");
        }
        #[allow(clippy::cast_precision_loss)]
        if offset == f64::INFINITY || src_len as f64 + offset > target_len as f64 {
            return rt.range_error("offset is out of bounds");
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let off = offset as usize;
        let size = t.kind.size();
        if st.kind == t.kind {
            rt.copy_bytes(
                (st.buffer, st.offset),
                (t.buffer, t.offset + off * size),
                src_len * size,
            );
        } else if st.buffer == t.buffer {
            // The elements may overlap: all are read before the first is written.
            rt.reserve_heap(src_len * size_of::<Value>())?;
            let vals: Vec<Value> = (0..src_len).map(|i| rt.ta_get(sg, i)).collect();
            for (i, v) in vals.iter().enumerate() {
                rt.ta_put(g, off + i, v);
            }
        } else {
            for i in 0..src_len {
                rt.loop_tick(i as u64)?;
                let v = rt.ta_get(sg, i);
                rt.ta_put(g, off + i, &v);
            }
        }
        return Ok(Value::Undefined);
    }
    let src = rt.to_object(&source)?;
    let src_len = rt.length_of_array_like(src)?;
    #[allow(clippy::cast_precision_loss)]
    if offset == f64::INFINITY || src_len as f64 + offset > target_len as f64 {
        return rt.range_error("offset is out of bounds");
    }
    for i in 0..src_len {
        rt.loop_tick(i)?;
        let k = crate::runtime::ops::index_key(i, &mut rt.atoms);
        let v = rt.get(src, k)?;
        #[allow(clippy::cast_precision_loss)]
        rt.ta_set_element(g, offset + i as f64, &v)?;
    }
    Ok(Value::Undefined)
}

fn slice(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, t, len) = validate(rt, this, "TypedArray.prototype.slice")?;
    let start = rel(rt, &arg(args, 0), len, 0)?;
    let end = rel(rt, &arg(args, 1), len, len)?;
    let count = end.saturating_sub(start);
    let a = species_create(rt, g, &[num(count)], Some(count))?;
    if count > 0 {
        let Some(len2) = rt.ta_length(g) else {
            return rt.type_error("typed array is detached or out of bounds");
        };
        let end = end.min(len2);
        let at = rt.typed_array(a).map(|x| x.kind);
        if at == Some(t.kind) {
            // Byte-wise copy for identical element types.
            let size = t.kind.size();
            let ad = rt.typed_array(a).expect("typed array");
            let mut src = t.offset + start * size;
            let mut dst = ad.offset;
            let count = end.saturating_sub(start) * size;
            if rt.is_copied_at_once(t.buffer, ad.buffer) {
                let room = |buffer, at| rt.buffer(buffer).map_or(0, |b| b.len().saturating_sub(at));
                let count = count.min(room(t.buffer, src)).min(room(ad.buffer, dst));
                rt.copy_bytes((t.buffer, src), (ad.buffer, dst), count);
                return Ok(Value::Object(a));
            }
            // Front to back: parts of the source may be written before they are read.
            let stop = dst + count;
            while dst < stop {
                let byte = rt.buffer(t.buffer).and_then(|b| b.get(src..src + 1));
                let Some(byte) = byte.map(|byte| byte[0]) else {
                    break;
                };
                if !rt
                    .buffer_mut(ad.buffer)
                    .is_some_and(|b| b.put(dst, &[byte]))
                {
                    break;
                }
                src += 1;
                dst += 1;
            }
        } else {
            for (n, k) in (start..end).enumerate() {
                let v = rt.ta_get(g, k);
                #[allow(clippy::cast_precision_loss)]
                rt.ta_set_element(a, n as f64, &v)?;
            }
        }
    }
    Ok(Value::Object(a))
}

/// Sorts little-endian elements in their default order: ascending, `-0` before `+0` and `NaN`
/// last. (Equal elements are the same bytes but for `NaN`s, so stability does not show.)
fn sort_elements(kind: TaKind, bytes: &mut [u8]) {
    macro_rules! sort_as {
        ($t:ty, $size:literal, $order:expr) => {{
            let mut list: Vec<$t> = bytes
                .as_chunks::<$size>()
                .0
                .iter()
                .map(|c| <$t>::from_le_bytes(*c))
                .collect();
            list.sort_unstable_by($order);
            for (c, v) in bytes.as_chunks_mut::<$size>().0.iter_mut().zip(list) {
                *c = v.to_le_bytes();
            }
        }};
    }
    let floats = |a: f64, b: f64| match (a.is_nan(), b.is_nan()) {
        (true, true) => std::cmp::Ordering::Equal,
        (false, false) => a.total_cmp(&b),
        (a, b) => a.cmp(&b),
    };
    match kind {
        TaKind::Uint8 | TaKind::Uint8Clamped => bytes.sort_unstable(),
        TaKind::Int8 => bytes.sort_unstable_by_key(|b| b.cast_signed()),
        TaKind::Int16 => sort_as!(i16, 2, Ord::cmp),
        TaKind::Uint16 => sort_as!(u16, 2, Ord::cmp),
        TaKind::Int32 => sort_as!(i32, 4, Ord::cmp),
        TaKind::Uint32 => sort_as!(u32, 4, Ord::cmp),
        TaKind::BigInt64 => sort_as!(i64, 8, Ord::cmp),
        TaKind::BigUint64 => sort_as!(u64, 8, Ord::cmp),
        TaKind::Float16 => sort_as!(u16, 2, |a, b| floats(
            crate::float16::f16_bits_to_f64(*a),
            crate::float16::f16_bits_to_f64(*b)
        )),
        TaKind::Float32 => {
            sort_as!(f32, 4, |a, b| floats(f64::from(*a), f64::from(*b)));
        }
        TaKind::Float64 => sort_as!(f64, 8, |a, b| floats(*a, *b)),
    }
}

/// Sorts the `len` elements of `g` in their default order.
fn sort_in_place(rt: &mut Runtime, g: Gc, len: usize) -> JsResult<()> {
    let Some(t) = rt.typed_array(g) else {
        return Ok(());
    };
    let count = len * t.kind.size();
    rt.reserve_heap(count)?;
    if let Some(b) = rt.buffer_mut(t.buffer) {
        b.change(t.offset..t.offset + count, |bytes| {
            sort_elements(t.kind, bytes);
        });
    }
    Ok(())
}

/// The values of `g` in the order of the script function `cmp`.
fn sorted_values(rt: &mut Runtime, g: Gc, len: usize, cmp: &Value) -> JsResult<Vec<Value>> {
    // The values and the merge's other half.
    rt.reserve_heap(2 * len * size_of::<Value>())?;
    let values: Vec<Value> = (0..len).map(|i| rt.ta_get(g, i)).collect();
    // Stable merge sort; the comparator may throw.
    let mut cmp = rt.callback(cmp, &Value::Undefined);
    let count = values.len();
    let mut src = values;
    let mut width = 1;
    while width < count {
        let mut dst = Vec::with_capacity(count);
        let mut lo = 0;
        while lo < count {
            let mid = (lo + width).min(count);
            let hi = (lo + 2 * width).min(count);
            let (mut l, mut r) = (lo, mid);
            while l < mid && r < hi {
                let c = rt.call_callback(&mut cmp, &[Val::from(&src[r]), Val::from(&src[l])])?;
                let c = rt.to_number(&c.into_value())?;
                if c < 0.0 {
                    dst.push(src[r].clone());
                    r += 1;
                } else {
                    dst.push(src[l].clone());
                    l += 1;
                }
            }
            dst.extend_from_slice(&src[l..mid]);
            dst.extend_from_slice(&src[r..hi]);
            lo = hi;
        }
        src = dst;
        width *= 2;
    }
    Ok(src)
}

fn sort(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let cmp = arg(args, 0);
    if !cmp.is_undefined() && !rt.is_callable(&cmp) {
        return rt.type_error("The comparison function must be either a function or undefined");
    }
    let (g, _, len) = validate(rt, this, "TypedArray.prototype.sort")?;
    if cmp.is_undefined() {
        sort_in_place(rt, g, len)?;
        return Ok(Value::Object(g));
    }
    let sorted = sorted_values(rt, g, len, &cmp)?;
    for (i, v) in sorted.iter().enumerate() {
        rt.ta_put(g, i, v);
    }
    Ok(Value::Object(g))
}

fn subarray(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, t) = this_ta(rt, this, "TypedArray.prototype.subarray")?;
    let src_len = rt.ta_length(g).unwrap_or(0);
    let begin = rel(rt, &arg(args, 0), src_len, 0)?;
    let end_arg = arg(args, 1);
    let size = t.kind.size();
    let begin_byte = t.offset + begin * size;
    let mut cargs = vec![Value::Object(t.buffer), num(begin_byte)];
    if !(t.length.is_none() && end_arg.is_undefined()) {
        let end = rel(rt, &end_arg, src_len, src_len)?;
        cargs.push(num(end.saturating_sub(begin)));
    }
    let default = rt.intrinsics.typed_arrays[t.kind.index()].0;
    let ctor = rt.species_constructor(g, default)?;
    let a = create_from_ctor(rt, &ctor, &cargs, None)?;
    if rt
        .typed_array(a)
        .is_some_and(|x| x.kind.is_bigint() != t.kind.is_bigint())
    {
        return rt
            .type_error("species constructor returned a typed array of a different content type");
    }
    Ok(Value::Object(a))
}

fn to_locale_string(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (g, _, len) = validate(rt, this, "TypedArray.prototype.toLocaleString")?;
    // ECMA-402: the locales and options are passed on to each element.
    let pass = [super::arg(args, 0), super::arg(args, 1)];
    let mut out = JsStr::empty(&rt.heap);
    let key = rt.atoms.key_str("toLocaleString");
    for k in 0..len {
        rt.loop_tick(k as u64)?;
        if k > 0 {
            let comma = JsStr::from_text(",", &mut rt.heap);
            out = rt.concat_strings(out, comma)?;
        }
        let v = rt.ta_get(g, k);
        if !v.is_nullish() {
            let s = rt.invoke(&v, key, &pass)?;
            let s = rt.to_string(&s)?;
            out = rt.concat_strings(out, s)?;
        }
    }
    Ok(Value::String(out))
}

/// A new array of `kind` with the `len` elements of `g`, an array of that kind. Elements `g`
/// no longer has (its buffer shrank since its length was read) are what storing `undefined`
/// makes.
fn same_kind_copy(rt: &mut Runtime, g: Gc, kind: TaKind, len: usize) -> JsResult<Gc> {
    let proto = rt.ta_proto(kind);
    let a = rt.allocate_typed_array(kind, proto, len as u64)?;
    let have = rt.ta_length(g).unwrap_or(0).min(len);
    if let (Some(from), Some(to)) = (rt.typed_array(g), rt.typed_array(a)) {
        rt.copy_bytes(
            (from.buffer, from.offset),
            (to.buffer, 0),
            have * kind.size(),
        );
    }
    for i in have..len {
        #[allow(clippy::cast_precision_loss)]
        rt.ta_set_element(a, i as f64, &Value::Undefined)?;
    }
    Ok(a)
}

fn to_reversed(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, t, len) = validate(rt, this, "TypedArray.prototype.toReversed")?;
    let a = same_kind_copy(rt, g, t.kind, len)?;
    reverse_elements(rt, a, len);
    Ok(Value::Object(a))
}

fn to_sorted(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let cmp = arg(args, 0);
    if !cmp.is_undefined() && !rt.is_callable(&cmp) {
        return rt.type_error("The comparison function must be either a function or undefined");
    }
    let (g, t, len) = validate(rt, this, "TypedArray.prototype.toSorted")?;
    if cmp.is_undefined() {
        let a = same_kind_copy(rt, g, t.kind, len)?;
        sort_in_place(rt, a, len)?;
        return Ok(Value::Object(a));
    }
    let proto = rt.ta_proto(t.kind);
    let a = rt.allocate_typed_array(t.kind, proto, len as u64)?;
    let sorted = sorted_values(rt, g, len, &cmp)?;
    for (i, v) in sorted.iter().enumerate() {
        rt.ta_put(a, i, v);
    }
    Ok(Value::Object(a))
}

fn with(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, t, len) = validate(rt, this, "TypedArray.prototype.with")?;
    let rel_i = rt.to_integer(&arg(args, 0))?;
    #[allow(clippy::cast_precision_loss)]
    let actual = if rel_i >= 0.0 {
        rel_i
    } else {
        len as f64 + rel_i
    };
    let v = to_element(rt, t.kind, &arg(args, 1))?;
    if rt.ta_valid_index(g, actual).is_none() {
        return rt.range_error("Invalid typed array index");
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let actual = actual as usize;
    let a = same_kind_copy(rt, g, t.kind, len)?;
    rt.ta_put(a, actual, &v);
    Ok(Value::Object(a))
}
