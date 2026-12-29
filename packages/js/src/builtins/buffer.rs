//! `ArrayBuffer`, `SharedArrayBuffer`, `DataView` and `Atomics`.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{arg, getter, make_ctor};
use crate::atoms::symbols;
use crate::bigint::BigInt;
use crate::object::{BufferData, ObjectKind, TaKind, ViewData};
use crate::runtime::Runtime;
use crate::shape::CONFIGURABLE;
use crate::shared::{SharedBytes, Waited};
use crate::value::{Gc, JsResult, Value};

/// Largest buffer this engine allocates (larger requests throw a `RangeError`).
const MAX_BUFFER: u64 = 1 << 31;

#[allow(clippy::too_many_lines)] // A flat list of definitions.
pub fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let abp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.array_buffer_prototype = abp;
    let ab = make_ctor(rt, "ArrayBuffer", 1, array_buffer_ctor, abp);
    rt.intrinsics.array_buffer = ab;
    rt.define_method(ab, "isView", 1, is_view);
    getter(rt, ab, symbols::SPECIES.into(), "[Symbol.species]", species);
    let gs: &[(&str, crate::object::NativeFnPtr)] = &[
        ("byteLength", ab_byte_length),
        ("maxByteLength", ab_max_byte_length),
        ("resizable", ab_resizable),
        ("detached", ab_detached),
    ];
    for (n, f) in gs {
        let k = rt.atoms.key_str(n);
        getter(rt, abp, k, n, *f);
    }
    rt.define_method(abp, "resize", 1, ab_resize);
    rt.define_method(abp, "slice", 2, ab_slice);
    rt.define_method(abp, "transfer", 0, ab_transfer);
    rt.define_method(abp, "transferToFixedLength", 0, ab_transfer_fixed);
    let string_value = Value::string_in("ArrayBuffer", &mut rt.heap);
    rt.define_value(
        abp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );

    let sabp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    let sab = make_ctor(rt, "SharedArrayBuffer", 1, shared_buffer_ctor, sabp);
    rt.intrinsics.shared_array_buffer = sab;
    rt.intrinsics.shared_array_buffer_prototype = sabp;
    getter(
        rt,
        sab,
        symbols::SPECIES.into(),
        "[Symbol.species]",
        species,
    );
    let gs: &[(&str, crate::object::NativeFnPtr)] = &[
        ("byteLength", sab_byte_length),
        ("growable", sab_growable),
        ("maxByteLength", sab_max_byte_length),
    ];
    for (n, f) in gs {
        let k = rt.atoms.key_str(n);
        getter(rt, sabp, k, n, *f);
    }
    rt.define_method(sabp, "grow", 1, sab_grow);
    rt.define_method(sabp, "slice", 2, sab_slice);
    let string_value = Value::string_in("SharedArrayBuffer", &mut rt.heap);
    rt.define_value(
        sabp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );

    let dvp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    let dv = make_ctor(rt, "DataView", 1, data_view_ctor, dvp);
    rt.intrinsics.data_view = dv;
    rt.intrinsics.data_view_prototype = dvp;
    let gs: &[(&str, crate::object::NativeFnPtr)] = &[
        ("buffer", dv_buffer),
        ("byteLength", dv_byte_length),
        ("byteOffset", dv_byte_offset),
    ];
    for (n, f) in gs {
        let k = rt.atoms.key_str(n);
        getter(rt, dvp, k, n, *f);
    }
    macro_rules! view_methods {
        ($($get:expr, $set:expr, $kind:expr);* $(;)?) => {
            $(
                rt.define_method(dvp, $get, 1, |rt, this, args, _| view_get(rt, this, args, $kind));
                rt.define_method(dvp, $set, 2, |rt, this, args, _| view_set(rt, this, args, $kind));
            )*
        };
    }
    view_methods! {
        "getInt8", "setInt8", TaKind::Int8;
        "getUint8", "setUint8", TaKind::Uint8;
        "getInt16", "setInt16", TaKind::Int16;
        "getUint16", "setUint16", TaKind::Uint16;
        "getInt32", "setInt32", TaKind::Int32;
        "getUint32", "setUint32", TaKind::Uint32;
        "getFloat16", "setFloat16", TaKind::Float16;
        "getFloat32", "setFloat32", TaKind::Float32;
        "getFloat64", "setFloat64", TaKind::Float64;
        "getBigInt64", "setBigInt64", TaKind::BigInt64;
        "getBigUint64", "setBigUint64", TaKind::BigUint64;
    }
    let string_value = Value::string_in("DataView", &mut rt.heap);
    rt.define_value(
        dvp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );

    let atomics = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    let g = rt.intrinsics.global;
    let k = rt.atoms.key_str("Atomics");
    rt.define_value(
        g,
        k,
        Value::Object(atomics),
        crate::shape::WRITABLE | CONFIGURABLE,
    );
    let string_value = Value::string_in("Atomics", &mut rt.heap);
    rt.define_value(
        atomics,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
    let ops: &[(&str, u32, crate::object::NativeFnPtr)] = &[
        ("add", 3, |rt, _, a, _| atomic_rmw(rt, a, Rmw::Add)),
        ("and", 3, |rt, _, a, _| atomic_rmw(rt, a, Rmw::And)),
        ("compareExchange", 4, atomics_compare_exchange),
        ("exchange", 3, |rt, _, a, _| {
            atomic_rmw(rt, a, Rmw::Exchange)
        }),
        ("isLockFree", 1, atomics_is_lock_free),
        ("load", 2, atomics_load),
        ("notify", 3, atomics_notify),
        ("or", 3, |rt, _, a, _| atomic_rmw(rt, a, Rmw::Or)),
        ("store", 3, atomics_store),
        ("sub", 3, |rt, _, a, _| atomic_rmw(rt, a, Rmw::Sub)),
        ("wait", 4, atomics_wait),
        ("xor", 3, |rt, _, a, _| atomic_rmw(rt, a, Rmw::Xor)),
    ];
    for (n, l, f) in ops {
        rt.define_method(atomics, n, *l, *f);
    }
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn species(_: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(this.clone())
}

impl Runtime {
    /// The buffer data of `g`, if it is an `ArrayBuffer` or `SharedArrayBuffer`.
    pub(crate) fn buffer(&self, g: Gc) -> Option<&BufferData> {
        match &self.heap.obj(g).kind {
            ObjectKind::ArrayBuffer(b) => Some(b),
            _ => None,
        }
    }

    pub(crate) fn buffer_mut(&mut self, g: Gc) -> Option<&mut BufferData> {
        match &mut self.heap.obj_mut(g).kind {
            ObjectKind::ArrayBuffer(b) => Some(b),
            _ => None,
        }
    }

    pub(crate) fn is_detached(&self, g: Gc) -> bool {
        self.buffer(g).is_some_and(|b| b.detached)
    }

    /// `AllocateArrayBuffer` / `AllocateSharedArrayBuffer`.
    pub(crate) fn allocate_buffer(
        &mut self,
        proto: Gc,
        len: u64,
        max: Option<u64>,
        shared: bool,
    ) -> JsResult<Gc> {
        if let Some(m) = max
            && len > m
        {
            return self.range_error("byte length exceeds maxByteLength");
        }
        if len > MAX_BUFFER || max.is_some_and(|m| m > MAX_BUFFER) {
            return self.range_error("Array buffer allocation failed");
        }
        // The bytes count against the heap bound before they are allocated.
        self.check_heap_room(usize::try_from(len).unwrap_or(usize::MAX))?;
        let len = usize::try_from(len).unwrap_or(0);
        let max_len = max.map(|m| usize::try_from(m).unwrap_or(0));
        if shared {
            // All that it can grow to is there from the start.
            self.check_heap_room(max_len.unwrap_or(len))?;
            return Ok(self.buffer_with(proto, Arc::new(SharedBytes::new(len, max_len))));
        }
        Ok(self.new_object_with(
            Some(proto),
            ObjectKind::ArrayBuffer(Box::new(BufferData {
                bytes: vec![0u8; len],
                detached: false,
                max_len,
                shared: None,
            })),
        ))
    }

    /// A `SharedArrayBuffer` of `shared`.
    pub(crate) fn buffer_with(&mut self, proto: Gc, shared: Arc<SharedBytes>) -> Gc {
        self.new_object_with(
            Some(proto),
            ObjectKind::ArrayBuffer(Box::new(BufferData {
                bytes: Vec::new(),
                detached: false,
                max_len: shared.max(),
                shared: Some(shared),
            })),
        )
    }

    /// A buffer that takes `bytes` over.
    pub(crate) fn buffer_of(&mut self, bytes: Vec<u8>) -> JsResult<Gc> {
        if bytes.len() as u64 > MAX_BUFFER {
            return self.range_error("Array buffer allocation failed");
        }
        self.check_heap_room(bytes.len())?;
        let proto = self.intrinsics.array_buffer_prototype;
        Ok(self.new_object_with(
            Some(proto),
            ObjectKind::ArrayBuffer(Box::new(BufferData {
                bytes,
                detached: false,
                max_len: None,
                shared: None,
            })),
        ))
    }

    /// Copies `count` bytes between buffers (`(buffer, offset)`, both in range), as if through
    /// a copy when they are one buffer.
    pub(crate) fn copy_bytes(&mut self, from: (Gc, usize), to: (Gc, usize), count: usize) {
        if count == 0 {
            // The places may be behind the end.
            return;
        }
        let is_shared = |b: &BufferData| b.shared.is_some();
        if self.buffer(from.0).is_some_and(is_shared) || self.buffer(to.0).is_some_and(is_shared) {
            let bytes = self
                .buffer(from.0)
                .and_then(|b| b.get(from.1..from.1 + count));
            let bytes = bytes.unwrap_or_default().into_owned();
            if let Some(b) = self.buffer_mut(to.0) {
                b.put(to.1, &bytes);
            }
            return;
        }
        let mut target = match self.buffer_mut(to.0) {
            Some(b) if from.0 == to.0 => {
                b.bytes.copy_within(from.1..from.1 + count, to.1);
                return;
            }
            Some(b) => std::mem::take(&mut b.bytes),
            None => return,
        };
        if let Some(b) = self.buffer(from.0) {
            target[to.1..to.1 + count].copy_from_slice(&b.bytes[from.1..from.1 + count]);
        }
        if let Some(b) = self.buffer_mut(to.0) {
            b.bytes = target;
        }
    }

    /// Detaches an `ArrayBuffer` (host hook and `transfer`).
    pub(crate) fn detach_buffer(&mut self, g: Gc) -> JsResult<()> {
        match self.buffer_mut(g) {
            Some(b) if b.shared.is_none() => {
                b.bytes = Vec::new();
                b.detached = true;
                Ok(())
            }
            _ => self.type_error("not a detachable ArrayBuffer"),
        }
    }
}

fn this_buffer(rt: &mut Runtime, this: &Value, shared: bool, method: &str) -> JsResult<Gc> {
    if let Value::Object(g) = this
        && let Some(b) = rt.buffer(*g)
        && b.shared.is_some() == shared
    {
        return Ok(*g);
    }
    rt.type_error(&format!("{method} called on incompatible receiver"))
}

fn max_len_option(rt: &mut Runtime, options: &Value) -> JsResult<Option<u64>> {
    let Value::Object(o) = options else {
        return Ok(None);
    };
    let k = rt.atoms.key_str("maxByteLength");
    let m = rt.get(*o, k)?;
    if m.is_undefined() {
        return Ok(None);
    }
    Ok(Some(rt.to_index(&m)?))
}

fn array_buffer_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Constructor ArrayBuffer requires 'new'");
    };
    let len = rt.to_index(&arg(args, 0))?;
    let max = max_len_option(rt, &arg(args, 1))?;
    if max.is_some_and(|m| len > m) {
        return rt.range_error("byte length exceeds maxByteLength");
    }
    let d = rt.intrinsics.array_buffer_prototype;
    let proto = rt.proto_from_ctor(Some(nt), d)?;
    Ok(Value::Object(rt.allocate_buffer(proto, len, max, false)?))
}

fn shared_buffer_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Constructor SharedArrayBuffer requires 'new'");
    };
    let len = rt.to_index(&arg(args, 0))?;
    let max = max_len_option(rt, &arg(args, 1))?;
    if max.is_some_and(|m| len > m) {
        return rt.range_error("byte length exceeds maxByteLength");
    }
    let d = rt.intrinsics.shared_array_buffer_prototype;
    let proto = rt.proto_from_ctor(Some(nt), d)?;
    Ok(Value::Object(rt.allocate_buffer(proto, len, max, true)?))
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn is_view(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Bool(match arg(args, 0) {
        Value::Object(g) => matches!(
            rt.heap.obj(g).kind,
            ObjectKind::TypedArray(_) | ObjectKind::DataView(_)
        ),
        _ => false,
    }))
}

#[allow(clippy::cast_precision_loss)]
const fn num(n: usize) -> Value {
    Value::Number(n as f64)
}

fn ab_byte_length(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let g = this_buffer(rt, this, false, "ArrayBuffer.prototype.byteLength")?;
    Ok(num(rt.buffer(g).map_or(0, BufferData::len)))
}

fn ab_max_byte_length(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let g = this_buffer(rt, this, false, "ArrayBuffer.prototype.maxByteLength")?;
    let b = rt.buffer(g).expect("buffer");
    Ok(num(if b.detached {
        0
    } else {
        b.max_len.unwrap_or_else(|| b.len())
    }))
}

fn ab_resizable(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let g = this_buffer(rt, this, false, "ArrayBuffer.prototype.resizable")?;
    Ok(Value::Bool(
        rt.buffer(g).is_some_and(|b| b.max_len.is_some()),
    ))
}

fn ab_detached(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let g = this_buffer(rt, this, false, "ArrayBuffer.prototype.detached")?;
    Ok(Value::Bool(rt.is_detached(g)))
}

fn ab_resize(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let g = this_buffer(rt, this, false, "ArrayBuffer.prototype.resize")?;
    if rt.buffer(g).is_some_and(|b| b.max_len.is_none()) {
        return rt.type_error("ArrayBuffer is not resizable");
    }
    let n = rt.to_index(&arg(args, 0))?;
    if rt.is_detached(g) {
        return rt.type_error("ArrayBuffer is detached");
    }
    let max = rt.buffer(g).and_then(|b| b.max_len).unwrap_or(0);
    if n > max as u64 {
        return rt.range_error("new length exceeds maxByteLength");
    }
    resize_bytes(rt, g, usize::try_from(n).unwrap_or(0))?;
    Ok(Value::Undefined)
}

/// Makes the buffer `g` hold `len` bytes; new ones are zero, and count against the heap bound
/// before they are allocated.
fn resize_bytes(rt: &mut Runtime, g: Gc, len: usize) -> JsResult<()> {
    let more = len.saturating_sub(rt.buffer(g).map_or(0, BufferData::len));
    rt.reserve_heap(more)?;
    rt.heap.note_growth(more);
    if let Some(b) = rt.buffer_mut(g) {
        b.bytes.reserve_exact(more);
        b.bytes.resize(len, 0);
    }
    Ok(())
}

/// Resolves `start`/`end` arguments against a length (the `slice` clamping rule).
fn clamp_range(rt: &mut Runtime, args: &[Value], len: usize) -> JsResult<(usize, usize)> {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let rel = |rt: &mut Runtime, v: &Value, d: usize| -> JsResult<usize> {
        if v.is_undefined() {
            return Ok(d);
        }
        let n = rt.to_integer(v)?;
        Ok(if n < 0.0 {
            (len as f64 + n).max(0.0) as usize
        } else {
            n.min(len as f64) as usize
        })
    };
    let first = rel(rt, &arg(args, 0), 0)?;
    let last = rel(rt, &arg(args, 1), len)?;
    Ok((first, last.max(first)))
}

fn buffer_slice(rt: &mut Runtime, this: &Value, args: &[Value], shared: bool) -> JsResult<Value> {
    let name = if shared {
        "SharedArrayBuffer"
    } else {
        "ArrayBuffer"
    };
    let g = this_buffer(rt, this, shared, &format!("{name}.prototype.slice"))?;
    if rt.is_detached(g) {
        return rt.type_error("ArrayBuffer is detached");
    }
    let len = rt.buffer(g).map_or(0, BufferData::len);
    let (first, last) = clamp_range(rt, args, len)?;
    let new_len = last - first;
    let default = if shared {
        rt.intrinsics.shared_array_buffer
    } else {
        rt.intrinsics.array_buffer
    };
    let ctor = rt.species_constructor(g, default)?;
    let new = rt.construct(&ctor, &[num(new_len)], None)?;
    let Value::Object(ng) = new else {
        return rt.type_error("species constructor did not return an object");
    };
    match rt.buffer(ng) {
        Some(b) if b.shared.is_some() == shared => {}
        _ => return rt.type_error("species constructor did not return a matching buffer"),
    }
    if rt.is_detached(ng) {
        return rt.type_error("new ArrayBuffer is detached");
    }
    if ng == g {
        return rt.type_error("species constructor returned the same buffer");
    }
    if rt.buffer(ng).map_or(0, BufferData::len) < new_len {
        return rt.type_error("new ArrayBuffer is too small");
    }
    if rt.is_detached(g) {
        return rt.type_error("ArrayBuffer is detached");
    }
    let cur_len = rt.buffer(g).map_or(0, BufferData::len);
    let first = first.min(cur_len);
    let end = (first + new_len).min(cur_len);
    rt.copy_bytes((g, first), (ng, 0), end.saturating_sub(first));
    Ok(new)
}

fn ab_slice(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    buffer_slice(rt, this, args, false)
}

fn sab_slice(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    buffer_slice(rt, this, args, true)
}

fn transfer(rt: &mut Runtime, this: &Value, args: &[Value], preserve: bool) -> JsResult<Value> {
    let g = this_buffer(rt, this, false, "ArrayBuffer.prototype.transfer")?;
    let new_len = match arg(args, 0) {
        Value::Undefined => None,
        v => Some(rt.to_index(&v)?),
    };
    if rt.is_detached(g) {
        return rt.type_error("ArrayBuffer is detached");
    }
    let (old, max) = {
        let b = rt.buffer(g).expect("buffer");
        (b.bytes.len(), b.max_len)
    };
    let new_len = new_len.unwrap_or(old as u64);
    let max = if preserve {
        max.map(|m| m as u64)
    } else {
        None
    };
    let proto = rt.intrinsics.array_buffer_prototype;
    let ng = rt.allocate_buffer(proto, new_len, max, false)?;
    let bytes = std::mem::take(&mut rt.buffer_mut(g).expect("buffer").bytes);
    if let Some(b) = rt.buffer_mut(ng) {
        let n = b.bytes.len().min(bytes.len());
        b.bytes[..n].copy_from_slice(&bytes[..n]);
    }
    rt.detach_buffer(g)?;
    Ok(Value::Object(ng))
}

fn ab_transfer(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    transfer(rt, this, args, true)
}

fn ab_transfer_fixed(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    transfer(rt, this, args, false)
}

fn sab_byte_length(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let g = this_buffer(rt, this, true, "SharedArrayBuffer.prototype.byteLength")?;
    Ok(num(rt.buffer(g).map_or(0, BufferData::len)))
}

fn sab_growable(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let g = this_buffer(rt, this, true, "SharedArrayBuffer.prototype.growable")?;
    Ok(Value::Bool(
        rt.buffer(g).is_some_and(|b| b.max_len.is_some()),
    ))
}

fn sab_max_byte_length(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let g = this_buffer(rt, this, true, "SharedArrayBuffer.prototype.maxByteLength")?;
    let b = rt.buffer(g).expect("buffer");
    Ok(num(b.max_len.unwrap_or_else(|| b.len())))
}

fn sab_grow(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let g = this_buffer(rt, this, true, "SharedArrayBuffer.prototype.grow")?;
    if rt.buffer(g).is_some_and(|b| b.max_len.is_none()) {
        return rt.type_error("SharedArrayBuffer is not growable");
    }
    let n = rt.to_index(&arg(args, 0))?;
    let (cur, max) = {
        let b = rt.buffer(g).expect("buffer");
        (b.len(), b.max_len.unwrap_or(0))
    };
    if n > max as u64 || n < cur as u64 {
        return rt.range_error("invalid length for SharedArrayBuffer.prototype.grow");
    }
    // Another thread may have been faster.
    let shared = rt.buffer(g).and_then(|b| b.shared.as_ref());
    if !shared.is_some_and(|shared| shared.grow(usize::try_from(n).unwrap_or(0))) {
        return rt.range_error("invalid length for SharedArrayBuffer.prototype.grow");
    }
    Ok(Value::Undefined)
}

// ----- DataView -----

fn data_view_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Constructor DataView requires 'new'");
    };
    let Value::Object(buf) = arg(args, 0) else {
        return rt.type_error("DataView requires an ArrayBuffer");
    };
    if rt.buffer(buf).is_none() {
        return rt.type_error("DataView requires an ArrayBuffer");
    }
    let offset = rt.to_index(&arg(args, 1))?;
    if rt.is_detached(buf) {
        return rt.type_error("ArrayBuffer is detached");
    }
    let buf_len = rt.buffer(buf).map_or(0, BufferData::len) as u64;
    if offset > buf_len {
        return rt.range_error("start offset is outside the bounds of the buffer");
    }
    let tracking = arg(args, 2).is_undefined();
    let resizable = rt.buffer(buf).is_some_and(|b| b.max_len.is_some());
    let length = if tracking {
        if resizable {
            None
        } else {
            Some(buf_len - offset)
        }
    } else {
        let l = rt.to_index(&arg(args, 2))?;
        if offset + l > buf_len {
            return rt.range_error("invalid DataView length");
        }
        Some(l)
    };
    let d = rt.intrinsics.data_view_prototype;
    let proto = rt.proto_from_ctor(Some(nt), d)?;
    if rt.is_detached(buf) {
        return rt.type_error("ArrayBuffer is detached");
    }
    let buf_len = rt.buffer(buf).map_or(0, BufferData::len) as u64;
    if offset > buf_len || length.is_some_and(|l| offset + l > buf_len) {
        return rt.range_error("DataView is out of bounds");
    }
    Ok(Value::Object(rt.new_object_with(
        Some(proto),
        ObjectKind::DataView(Box::new(ViewData {
            buffer: buf,
            offset: usize::try_from(offset).unwrap_or(0),
            length: length.map(|l| usize::try_from(l).unwrap_or(0)),
        })),
    )))
}

fn this_view(rt: &mut Runtime, this: &Value) -> JsResult<ViewData> {
    if let Value::Object(g) = this
        && let ObjectKind::DataView(v) = &rt.heap.obj(*g).kind
    {
        return Ok((**v).clone());
    }
    rt.type_error("not a DataView")
}

/// The view's byte length, or `None` when out of bounds (or detached).
fn view_len(rt: &Runtime, v: &ViewData) -> Option<usize> {
    let b = rt.buffer(v.buffer)?;
    if b.detached {
        return None;
    }
    let room = b.len().checked_sub(v.offset)?;
    match v.length {
        Some(l) if l <= room => Some(l),
        Some(_) => None,
        None => Some(room),
    }
}

fn dv_buffer(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Object(this_view(rt, this)?.buffer))
}

fn dv_byte_length(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let v = this_view(rt, this)?;
    Ok(num(view_len(rt, &v).unwrap_or(0)))
}

fn dv_byte_offset(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let v = this_view(rt, this)?;
    Ok(num(if view_len(rt, &v).is_some() {
        v.offset
    } else {
        0
    }))
}

fn view_get(rt: &mut Runtime, this: &Value, args: &[Value], kind: TaKind) -> JsResult<Value> {
    let v = this_view(rt, this)?;
    let idx = rt.to_index(&arg(args, 0))?;
    let little = arg(args, 1).truthy(&rt.heap);
    let Some(len) = view_len(rt, &v) else {
        return rt.type_error("DataView is out of bounds");
    };
    if idx + kind.size() as u64 > len as u64 {
        return rt.range_error("offset is outside the bounds of the DataView");
    }
    let at = v.offset + usize::try_from(idx).unwrap_or(0);
    let mut raw = rt
        .buffer(v.buffer)
        .and_then(|b| b.get(at..at + kind.size()))
        .map_or_else(|| vec![0; kind.size()], Cow::into_owned);
    if !little {
        raw.reverse();
    }
    Ok(super::typed_array::decode(kind, &raw, &mut rt.heap))
}

fn view_set(rt: &mut Runtime, this: &Value, args: &[Value], kind: TaKind) -> JsResult<Value> {
    let v = this_view(rt, this)?;
    let idx = rt.to_index(&arg(args, 0))?;
    let value = super::typed_array::to_element(rt, kind, &arg(args, 1))?;
    let little = arg(args, 2).truthy(&rt.heap);
    let Some(len) = view_len(rt, &v) else {
        return rt.type_error("DataView is out of bounds");
    };
    if idx + kind.size() as u64 > len as u64 {
        return rt.range_error("offset is outside the bounds of the DataView");
    }
    let at = v.offset + usize::try_from(idx).unwrap_or(0);
    let mut raw = super::typed_array::encode(kind, &value, &rt.heap);
    if !little {
        raw.reverse();
    }
    if let Some(b) = rt.buffer_mut(v.buffer) {
        b.put(at, &raw[..kind.size()]);
    }
    Ok(Value::Undefined)
}

// ----- Atomics -----

/// `ValidateIntegerTypedArray` + `ValidateAtomicAccess`: (array, kind, element index).
fn atomic_target(
    rt: &mut Runtime,
    args: &[Value],
    waitable: bool,
    wait_only: bool,
) -> JsResult<(Gc, TaKind, usize)> {
    let Value::Object(g) = arg(args, 0) else {
        return rt.type_error("Atomics operation requires an integer typed array");
    };
    let Some(t) = rt.typed_array(g) else {
        return rt.type_error("Atomics operation requires an integer typed array");
    };
    let ok = if waitable {
        matches!(t.kind, TaKind::Int32 | TaKind::BigInt64)
    } else {
        !matches!(
            t.kind,
            TaKind::Float16 | TaKind::Float32 | TaKind::Float64 | TaKind::Uint8Clamped
        )
    };
    if !ok {
        return rt.type_error("Atomics operation on an unsupported typed array");
    }
    let Some(len) = rt.ta_length(g) else {
        return rt.type_error("typed array is detached or out of bounds");
    };
    if waitable && rt.buffer(t.buffer).is_none_or(|b| b.shared.is_none()) && wait_only {
        return rt.type_error("Atomics.wait requires a shared typed array");
    }
    let idx = rt.to_index(&arg(args, 1))?;
    if idx >= len as u64 {
        return rt.range_error("Atomics access index out of range");
    }
    Ok((g, t.kind, usize::try_from(idx).unwrap_or(0)))
}

/// `RevalidateAtomicAccess`.
fn revalidate(rt: &mut Runtime, g: Gc, idx: usize) -> JsResult<()> {
    match rt.ta_length(g) {
        Some(len) if idx < len => Ok(()),
        Some(_) => rt.range_error("Atomics access index out of range"),
        None => rt.type_error("typed array is detached or out of bounds"),
    }
}

/// The shared memory of element `idx` of `g`, if it is shared, and where it is there.
fn shared_place(rt: &Runtime, g: Gc, idx: usize) -> Option<(Arc<SharedBytes>, usize)> {
    let (_, buffer, at) = rt.ta_place(g, idx)?;
    Some((Arc::clone(rt.buffer(buffer)?.shared.as_ref()?), at.start))
}

/// The bits of `value` as an element.
fn bits_of(rt: &mut Runtime, kind: TaKind, value: &BigInt) -> u64 {
    let value = from_int(kind, value, &mut rt.heap);
    let value = super::typed_array::coerce_int(kind, &value, &mut rt.heap);
    let raw = super::typed_array::encode(kind, &value, &rt.heap);
    let mut bytes = [0; 8];
    bytes[..kind.size()].copy_from_slice(&raw[..kind.size()]);
    u64::from_le_bytes(bytes)
}

#[derive(Clone, Copy)]
enum Rmw {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Exchange,
}

fn atomic_rmw(rt: &mut Runtime, args: &[Value], op: Rmw) -> JsResult<Value> {
    let (g, kind, idx) = atomic_target(rt, args, false, false)?;
    let v = to_element_int(rt, kind, &arg(args, 2))?;
    revalidate(rt, g, idx)?;
    if let Some((shared, at)) = shared_place(rt, g, idx) {
        let v = bits_of(rt, kind, &v);
        let old = shared.update(at, kind.size(), |old| {
            Some(match op {
                Rmw::Add => old.wrapping_add(v),
                Rmw::Sub => old.wrapping_sub(v),
                Rmw::And => old & v,
                Rmw::Or => old | v,
                Rmw::Xor => old ^ v,
                Rmw::Exchange => v,
            })
        });
        let old = old.unwrap_or_default().to_le_bytes();
        return Ok(super::typed_array::decode(kind, &old, &mut rt.heap));
    }
    let old = rt.ta_get(g, idx);
    let old_v = to_element_int(rt, kind, &old)?;
    let new = match op {
        Rmw::Add => old_v.add(&v),
        Rmw::Sub => old_v.sub(&v),
        Rmw::And => old_v.and(&v),
        Rmw::Or => old_v.or(&v),
        Rmw::Xor => old_v.xor(&v),
        Rmw::Exchange => v,
    };
    let nv = from_int(kind, &new, &mut rt.heap);
    rt.ta_put(g, idx, &nv);
    Ok(old)
}

/// Converts to the element's integer value (as a `BigInt`) for read-modify-write.
fn to_element_int(rt: &mut Runtime, kind: TaKind, v: &Value) -> JsResult<BigInt> {
    if kind.is_bigint() {
        let b = rt.to_bigint(v)?;
        return Ok(rt.heap.bigint(b).clone());
    }
    let n = rt.to_integer(v)?;
    Ok(if n.is_finite() {
        BigInt::from_f64(n)
    } else {
        BigInt::zero()
    })
}

fn from_int(kind: TaKind, b: &BigInt, heap: &mut crate::heap::Heap) -> Value {
    if kind.is_bigint() {
        return Value::bigint_in(b.clone(), heap);
    }
    #[allow(clippy::cast_precision_loss)]
    Value::Number(b.as_int_n(64).to_i64_wrapping() as f64)
}

fn atomics_load(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, _, idx) = atomic_target(rt, args, false, false)?;
    revalidate(rt, g, idx)?;
    Ok(rt.ta_get(g, idx))
}

fn atomics_store(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (g, kind, idx) = atomic_target(rt, args, false, false)?;
    let v = if kind.is_bigint() {
        Value::BigInt(rt.to_bigint(&arg(args, 2))?)
    } else {
        Value::Number(rt.to_integer(&arg(args, 2))? + 0.0)
    };
    revalidate(rt, g, idx)?;
    rt.ta_put(g, idx, &v);
    Ok(v)
}

fn atomics_compare_exchange(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (g, kind, idx) = atomic_target(rt, args, false, false)?;
    let expected = to_element_int(rt, kind, &arg(args, 2))?;
    let replacement = to_element_int(rt, kind, &arg(args, 3))?;
    revalidate(rt, g, idx)?;
    if let Some((shared, at)) = shared_place(rt, g, idx) {
        let (expected, replacement) = (
            bits_of(rt, kind, &expected),
            bits_of(rt, kind, &replacement),
        );
        let old = shared.update(at, kind.size(), |old| {
            (old == expected).then_some(replacement)
        });
        let old = old.unwrap_or_default().to_le_bytes();
        return Ok(super::typed_array::decode(kind, &old, &mut rt.heap));
    }
    let old = rt.ta_get(g, idx);
    let old_raw = super::typed_array::encode(kind, &old, &rt.heap);
    let exp_raw = super::typed_array::encode(
        kind,
        &super::typed_array::coerce_int(
            kind,
            &from_int(kind, &expected, &mut rt.heap),
            &mut rt.heap,
        ),
        &rt.heap,
    );
    if old_raw == exp_raw {
        let replacement = from_int(kind, &replacement, &mut rt.heap);
        rt.ta_put(g, idx, &replacement);
    }
    Ok(old)
}

fn atomics_is_lock_free(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let n = rt.to_integer(&arg(args, 0))?;
    Ok(Value::Bool([1.0, 2.0, 4.0, 8.0].contains(&n)))
}

fn atomics_wait(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (g, kind, idx) = atomic_target(rt, args, true, true)?;
    let v = to_element_int(rt, kind, &arg(args, 2))?;
    let t = rt.to_number(&arg(args, 3))?;
    if rt.can_block
        && let Some((shared, at)) = shared_place(rt, g, idx)
    {
        let expected = bits_of(rt, kind, &v);
        // One that is too long for the clock never ends.
        let time = Duration::try_from_secs_f64(t.max(0.0) / 1000.0);
        let until = time.ok().filter(|_| !t.is_nan());
        let until = until.and_then(|time| Instant::now().checked_add(time));
        let mut ended = Ok(());
        let waited = shared.wait(at, kind.size(), expected, until, || {
            ended = rt.check_interrupt();
            ended.is_err()
        });
        ended?;
        let waited = match waited {
            Waited::Woken => "ok",
            Waited::Differs => "not-equal",
            Waited::TimedOut | Waited::Interrupted => "timed-out",
        };
        return Ok(Value::string_in(waited, &mut rt.heap));
    }
    let current = rt.ta_get(g, idx);
    let cur = to_element_int(rt, kind, &current)?;
    if cur != v.as_int_n(if kind.is_bigint() { 64 } else { 32 }) {
        return Ok(Value::string_in("not-equal", &mut rt.heap));
    }
    // A single agent cannot be woken by anyone else: only a finite timeout can end the wait.
    if t.is_nan() || t == f64::INFINITY {
        return rt.type_error("Atomics.wait would block forever");
    }
    Ok(Value::string_in("timed-out", &mut rt.heap))
}

fn atomics_notify(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (g, _, idx) = atomic_target(rt, args, true, false)?;
    let count = match arg(args, 2) {
        Value::Undefined => f64::INFINITY,
        count => rt.to_integer(&count)?.max(0.0),
    };
    // Nobody waits for what is not shared.
    let Some((shared, at)) = shared_place(rt, g, idx) else {
        return Ok(Value::Number(0.0));
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Saturates.
    let count = count as usize;
    Ok(num(shared.notify(at, count)))
}
