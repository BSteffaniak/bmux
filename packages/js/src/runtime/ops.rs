//! Object internal methods, exotic objects, proxies and type conversions.

use crate::atoms::{names, symbols};
use crate::bigint::BigInt;
use crate::object::{ObjectKind, Slot};
use crate::shape::{ACCESSOR, Attrs, CONFIGURABLE, ENUMERABLE, WEC, WRITABLE};
use crate::string::JsStr;
use crate::value::{Atom, Gc, JsResult, PropertyKey, Throw, Val, Value};

use super::Runtime;

/// A property descriptor with optional fields.
#[derive(Debug, Clone, Default)]
pub struct PropDesc {
    /// `[[Value]]`
    pub value: Option<Value>,
    /// `[[Writable]]`
    pub writable: Option<bool>,
    /// `[[Get]]` (undefined or callable)
    pub get: Option<Value>,
    /// `[[Set]]`
    pub set: Option<Value>,
    /// `[[Enumerable]]`
    pub enumerable: Option<bool>,
    /// `[[Configurable]]`
    pub configurable: Option<bool>,
}

impl PropDesc {
    /// A complete data descriptor.
    #[must_use]
    pub const fn data(value: Value, attrs: Attrs) -> Self {
        Self {
            value: Some(value),
            writable: Some(attrs & WRITABLE != 0),
            get: None,
            set: None,
            enumerable: Some(attrs & ENUMERABLE != 0),
            configurable: Some(attrs & CONFIGURABLE != 0),
        }
    }

    /// Whether this is an accessor descriptor.
    #[must_use]
    pub const fn is_accessor(&self) -> bool {
        self.get.is_some() || self.set.is_some()
    }

    /// Whether this is a data descriptor.
    #[must_use]
    pub const fn is_data(&self) -> bool {
        self.value.is_some() || self.writable.is_some()
    }

    fn from_slot(slot: &Slot, attrs: Attrs) -> Self {
        match slot {
            Slot::Data(v) => Self::data(v.get(), attrs),
            // Forced before descriptors are read (`Runtime::force_lazy_prototype`).
            Slot::LazyPrototype | Slot::LazyBuiltin(_) => Self::data(Value::Undefined, attrs),
            // Materialized before descriptors are read (`ordinary_get_own_property`).
            Slot::LazyAccessor(_) => Self {
                value: None,
                writable: None,
                get: Some(Value::Undefined),
                set: Some(Value::Undefined),
                enumerable: Some(attrs & ENUMERABLE != 0),
                configurable: Some(attrs & CONFIGURABLE != 0),
            },
            Slot::Accessor { get, set } => Self {
                value: None,
                writable: None,
                get: Some(get.map_or(Value::Undefined, Value::Object)),
                set: Some(set.map_or(Value::Undefined, Value::Object)),
                enumerable: Some(attrs & ENUMERABLE != 0),
                configurable: Some(attrs & CONFIGURABLE != 0),
            },
        }
    }

    fn attrs(&self) -> Attrs {
        let mut a = 0;
        if self.enumerable == Some(true) {
            a |= ENUMERABLE;
        }
        if self.configurable == Some(true) {
            a |= CONFIGURABLE;
        }
        if self.is_accessor() {
            a |= ACCESSOR;
        } else if self.writable == Some(true) {
            a |= WRITABLE;
        }
        a
    }
}

const fn opt_gc(v: Option<&Value>) -> Option<Gc> {
    match v {
        Some(Value::Object(g)) => Some(*g),
        _ => None,
    }
}

impl Runtime {
    // ----- basic helpers -----

    /// Defines (or replaces) an own data property without checks.
    pub(crate) fn define_value(&mut self, g: Gc, key: PropertyKey, v: Value, attrs: Attrs) {
        if matches!(key, PropertyKey::Atom(_)) && self.heap.obj(g).slots_full() {
            self.heap.reserve_slots(g, 1);
        }
        let shapes = &mut self.shapes;
        let o = self.heap.obj_mut(g);
        match key {
            PropertyKey::Index(i) => {
                o.put_element(i, Slot::Data(Val::from(v)), attrs);
                if let ObjectKind::Array { length, .. } = &mut o.kind
                    && i >= *length
                {
                    *length = i + 1;
                }
            }
            PropertyKey::Atom(a) => o.put_named(shapes, a, Slot::Data(Val::from(v)), attrs),
        }
    }

    /// Defines a builtin method (writable, configurable, non-enumerable).
    pub(crate) fn define_method(
        &mut self,
        g: Gc,
        name: &'static str,
        length: u32,
        f: crate::object::NativeFnPtr,
    ) {
        if g == self.intrinsics.global {
            self.define_method_eager(g, name, length, f);
            return;
        }
        let key = self.atoms.intern_str(name);
        self.define_lazy_method(g, key, length, f);
    }

    /// Defines a builtin method whose function object is made on first observable access (see
    /// `materialize_slot`), named after its key (`[description]` for a symbol).
    #[inline] // Into `define_method`, which a new realm calls some thousand times.
    pub(crate) fn define_lazy_method(
        &mut self,
        g: Gc,
        key: Atom,
        length: u32,
        f: crate::object::NativeFnPtr,
    ) {
        let index = self.lazy_builtins.add(crate::runtime::LazyBuiltin {
            f: crate::runtime::LazyFn::Builtin(f),
            length,
            realm: self.realm,
        });
        self.heap.put_named(
            g,
            &mut self.shapes,
            key,
            Slot::LazyBuiltin(index),
            WRITABLE | CONFIGURABLE,
        );
    }

    /// Defines a builtin method, creating its function object now (for methods the realm
    /// refers to directly).
    pub(crate) fn define_method_eager(
        &mut self,
        g: Gc,
        name: &str,
        length: u32,
        f: crate::object::NativeFnPtr,
    ) -> Gc {
        let fun = self.native_fn(name, length, f, false);
        let key = self.atoms.key_str(name);
        self.define_value(g, key, Value::Object(fun), WRITABLE | CONFIGURABLE);
        fun
    }

    /// Defines a builtin method keyed by a symbol.
    pub(crate) fn define_symbol_method(
        &mut self,
        g: Gc,
        sym: Atom,
        name: &str,
        length: u32,
        f: crate::object::NativeFnPtr,
    ) -> Gc {
        let fun = self.native_fn(name, length, f, false);
        self.define_value(
            g,
            PropertyKey::Atom(sym),
            Value::Object(fun),
            WRITABLE | CONFIGURABLE,
        );
        fun
    }

    /// Defines a builtin accessor.
    pub(crate) fn define_accessor(
        &mut self,
        g: Gc,
        key: PropertyKey,
        getter: Option<Gc>,
        setter: Option<Gc>,
        attrs: Attrs,
    ) {
        if matches!(key, PropertyKey::Atom(_)) && self.heap.obj(g).slots_full() {
            self.heap.reserve_slots(g, 1);
        }
        let slot = Slot::Accessor {
            get: getter,
            set: setter,
        };
        let shapes = &mut self.shapes;
        match key {
            PropertyKey::Index(i) => {
                self.heap.obj_mut(g).put_element(i, slot, attrs | ACCESSOR);
            }
            PropertyKey::Atom(a) => {
                let packed = self.heap.pack(slot);
                self.heap
                    .obj_mut(g)
                    .put_named_packed(shapes, a, packed, attrs | ACCESSOR);
            }
        }
    }

    /// A key's value form (string or symbol).
    pub(crate) fn key_to_value(&mut self, key: PropertyKey) -> Value {
        match key {
            // An index's canonical string is its number's (spelled into the cell, and cached).
            PropertyKey::Index(i) => Value::String(self.number_string(f64::from(i))),
            PropertyKey::Atom(a) => {
                if self.atoms.is_symbol(a) {
                    Value::Symbol(a)
                } else {
                    Value::String(self.atom_string(a))
                }
            }
        }
    }

    pub(crate) fn key_is_symbol(&self, key: PropertyKey) -> bool {
        matches!(key, PropertyKey::Atom(a) if self.atoms.is_symbol(a))
    }

    /// Display text for a key (error messages).
    pub(crate) fn key_name(&self, key: PropertyKey) -> String {
        match key {
            PropertyKey::Index(i) => i.to_string(),
            PropertyKey::Atom(a) => self.atoms.debug_name(a),
        }
    }

    /// Whether `v` is callable.
    #[must_use]
    pub fn is_callable(&self, v: &Value) -> bool {
        match v {
            Value::Object(g) => self.heap.obj(*g).is_callable(),
            _ => false,
        }
    }

    /// Whether `v` is a constructor.
    pub(crate) fn is_constructor(&self, v: &Value) -> bool {
        let Value::Object(mut g) = *v else {
            return false;
        };
        loop {
            return match &self.heap.obj(g).kind {
                ObjectKind::Function(c) => c.code().is_constructor(),
                ObjectKind::Native(n) => n.constructor,
                ObjectKind::Bound(b) => {
                    g = b.target;
                    continue;
                }
                ObjectKind::Proxy(p) => p.constructor,
                _ => false,
            };
        }
    }

    pub(super) fn proxy_parts(&mut self, g: Gc) -> JsResult<Option<(Gc, Gc)>> {
        if let ObjectKind::Proxy(p) = &self.heap.obj(g).kind {
            let p = *p;
            // A chain of proxies recurses once per proxy.
            self.check_stack()?;
            return match (p.target, p.handler) {
                (Some(t), Some(h)) => Ok(Some((t, h))),
                _ => self.type_error("proxy has been revoked"),
            };
        }
        Ok(None)
    }

    /// Whether a proxy trap's result for `key` needs no invariant check against `target`:
    /// the target is an ordinary object (or array, function) that has no own property `key`
    /// or only a configurable one. Saves building a property descriptor after every trap
    /// call. `hidden` is for a `has` trap reporting the property absent, which also needs an
    /// extensible target when the property exists.
    fn trap_unconstrained(&self, target: Gc, key: PropertyKey, hidden: bool) -> bool {
        let o = self.heap.obj(target);
        let plain = match o.kind {
            ObjectKind::Ordinary | ObjectKind::Function(_) | ObjectKind::Native(_) => true,
            ObjectKind::Array { .. } => key != PropertyKey::Atom(names::LENGTH),
            _ => false,
        };
        if !plain {
            return false;
        }
        let state = match (key, o.shape()) {
            // A shaped target's named properties and their attributes are its shape's, so
            // what it has for a name is cached by shape (ids are never reused).
            (PropertyKey::Atom(a), Some(shape)) => {
                let cell = &self.target_cache[cache_index(shape, a, self.target_cache.len())];
                let [s, n, state] = cell.get();
                if s == shape + 1 && n == a.0 {
                    state
                } else {
                    let state = Self::target_state(o.get_own(&self.shapes, key).as_ref());
                    cell.set([shape + 1, a.0, state]);
                    state
                }
            }
            _ => Self::target_state(o.get_own(&self.shapes, key).as_ref()),
        };
        match state {
            TARGET_ABSENT => true,
            TARGET_CONFIGURABLE => !hidden || o.extensible(),
            _ => false,
        }
    }

    /// What a proxy target's own property (if any) means for the trap invariants.
    const fn target_state(own: Option<&crate::object::OwnProperty>) -> u32 {
        match own {
            None => TARGET_ABSENT,
            Some(p) if p.attrs & crate::shape::CONFIGURABLE != 0 => TARGET_CONFIGURABLE,
            Some(_) => TARGET_FIXED,
        }
    }

    /// The trap `name` of a proxy handler when the handler is an ordinary shaped object that
    /// has it as an own data property: reading it then runs no code and has no other
    /// observable effect, so the property's slot is cached by the handler's shape (which
    /// fixes the slot and that it holds data). `None` leaves anything else (an accessor, an
    /// inherited or absent trap, a proxy or exotic handler) to the full `[[Get]]`.
    fn own_data_trap(&mut self, handler: Gc, name: Atom) -> Option<Value> {
        let obj = self.heap.obj(handler);
        if !matches!(obj.kind, ObjectKind::Ordinary) {
            return None;
        }
        let shape = obj.shape()?;
        let at = cache_index(shape, name, self.trap_cache.len());
        let [cached_shape, cached_name, cached_slot] = self.trap_cache[at];
        if cached_shape == shape + 1 && cached_name == name.0 {
            return obj.data_at(cached_slot).map(Val::into_value);
        }
        let (slot, own) = obj.get_named(&self.shapes, name)?;
        let Slot::Data(value) = own.slot else {
            return None;
        };
        self.trap_cache[at] = [shape + 1, name.0, slot];
        Some(value.into_value())
    }

    pub(super) fn trap(&mut self, handler: Gc, name: Atom) -> JsResult<Option<Value>> {
        let f = match self.own_data_trap(handler, name) {
            Some(f) => f,
            None => self.get(handler, name.into())?,
        };
        if f.is_nullish() {
            return Ok(None);
        }
        if !self.is_callable(&f) {
            return self.type_error("proxy trap is not a function");
        }
        Ok(Some(f))
    }

    // ----- [[GetPrototypeOf]] / [[SetPrototypeOf]] -----

    /// `[[GetPrototypeOf]]`.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws or violates an invariant.
    pub fn get_prototype_of(&mut self, g: Gc) -> JsResult<Option<Gc>> {
        if let Some((t, h)) = self.proxy_parts(g)? {
            let Some(trap) = self.trap(h, names::GET_PROTOTYPE_OF)? else {
                return self.get_prototype_of(t);
            };
            let r = self.call(&trap, &Value::Object(h), &[Value::Object(t)])?;
            let proto = match r {
                Value::Object(p) => Some(p),
                Value::Null => None,
                _ => {
                    return self.type_error("getPrototypeOf trap returned neither object nor null");
                }
            };
            if !self.is_extensible(t)? && self.get_prototype_of(t)? != proto {
                return self
                    .type_error("getPrototypeOf trap result differs for non-extensible target");
            }
            return Ok(proto);
        }
        Ok(self.heap.obj(g).proto)
    }

    /// `[[SetPrototypeOf]]`.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws or violates an invariant.
    pub fn set_prototype_of(&mut self, g: Gc, proto: Option<Gc>) -> JsResult<bool> {
        if let Some((t, h)) = self.proxy_parts(g)? {
            let Some(trap) = self.trap(h, names::SET_PROTOTYPE_OF)? else {
                return self.set_prototype_of(t, proto);
            };
            let pv = proto.map_or(Value::Null, Value::Object);
            let r = self
                .call(&trap, &Value::Object(h), &[Value::Object(t), pv])?
                .truthy(&self.heap);
            if !r {
                return Ok(false);
            }
            if !self.is_extensible(t)? && self.get_prototype_of(t)? != proto {
                return self.type_error("setPrototypeOf trap violated invariant");
            }
            return Ok(true);
        }
        let o = self.heap.obj(g);
        if o.proto == proto {
            return Ok(true);
        }
        if !o.extensible() {
            return Ok(false);
        }
        if matches!(o.kind, ObjectKind::Namespace(_)) {
            return Ok(false);
        }
        // Immutable prototype exotic: Object.prototype.
        if g == self.intrinsics.object_prototype {
            return Ok(false);
        }
        let mut p = proto;
        while let Some(pg) = p {
            if pg == g {
                return Ok(false);
            }
            if matches!(self.heap.obj(pg).kind, ObjectKind::Proxy(_)) {
                break;
            }
            p = self.heap.obj(pg).proto;
        }
        self.heap.set_proto(g, proto, &self.shapes);
        Ok(true)
    }

    /// `[[IsExtensible]]`.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws or violates an invariant.
    pub fn is_extensible(&mut self, g: Gc) -> JsResult<bool> {
        if let Some((t, h)) = self.proxy_parts(g)? {
            let Some(trap) = self.trap(h, names::IS_EXTENSIBLE)? else {
                return self.is_extensible(t);
            };
            let r = self
                .call(&trap, &Value::Object(h), &[Value::Object(t)])?
                .truthy(&self.heap);
            if r != self.is_extensible(t)? {
                return self.type_error("isExtensible trap violated invariant");
            }
            return Ok(r);
        }
        Ok(self.heap.obj(g).extensible())
    }

    /// `[[PreventExtensions]]`.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws or violates an invariant.
    pub fn prevent_extensions(&mut self, g: Gc) -> JsResult<bool> {
        if let Some((t, h)) = self.proxy_parts(g)? {
            let Some(trap) = self.trap(h, names::PREVENT_EXTENSIONS)? else {
                return self.prevent_extensions(t);
            };
            let r = self
                .call(&trap, &Value::Object(h), &[Value::Object(t)])?
                .truthy(&self.heap);
            if r && self.is_extensible(t)? {
                return self.type_error("preventExtensions trap violated invariant");
            }
            return Ok(r);
        }
        if self.sandbox_of(g).is_some() || matches!(self.heap.obj(g).kind, ObjectKind::Guarded(_)) {
            return Ok(false);
        }
        // A typed array whose length can still change (IsTypedArrayFixedLength false: length
        // tracking, or over a resizable non-shared buffer) stays extensible.
        if let ObjectKind::TypedArray(t) = &self.heap.obj(g).kind {
            let fixed = t.length.is_some()
                && match &self.heap.obj(t.buffer).kind {
                    ObjectKind::ArrayBuffer(b) => b.max_len.is_none() || b.shared.is_some(),
                    _ => true,
                };
            if !fixed {
                return Ok(false);
            }
        }
        let o = self.heap.obj_mut(g);
        o.set_extensible(false);
        Ok(true)
    }

    // ----- [[GetOwnProperty]] -----

    /// `[[GetOwnProperty]]`.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws or violates an invariant.
    pub fn get_own_property(&mut self, g: Gc, key: PropertyKey) -> JsResult<Option<PropDesc>> {
        if let Some((t, h)) = self.proxy_parts(g)? {
            return self.proxy_get_own_property(t, h, key);
        }
        if let Some(sandbox) = self.sandbox_of(g)
            && let Some(d) = self.get_own_property(sandbox, key)?
        {
            return Ok(Some(d));
        }
        let d = self.ordinary_get_own_property(g, key);
        if let Some(PropDesc {
            value: Some(Value::Empty),
            ..
        }) = &d
        {
            return self.reference_error("Cannot access binding before initialization");
        }
        Ok(d)
    }

    pub(crate) fn ordinary_get_own_property(
        &mut self,
        g: Gc,
        key: PropertyKey,
    ) -> Option<PropDesc> {
        self.force_lazy_prototype(g, key);
        let o = self.heap.obj(g);
        match &o.kind {
            ObjectKind::TypedArray(_) => {
                if let Some(n) = self.numeric_key(key) {
                    return self
                        .ta_valid_index(g, n)
                        .map(|i| PropDesc::data(self.ta_get(g, i), WEC));
                }
            }
            ObjectKind::Array {
                length,
                length_writable,
            } if key == PropertyKey::Atom(names::LENGTH) => {
                let attrs = if *length_writable { WRITABLE } else { 0 };
                return Some(PropDesc::data(Value::from(*length), attrs));
            }
            ObjectKind::String(s) => {
                if key == PropertyKey::Atom(names::LENGTH) {
                    return Some(PropDesc::data(
                        Value::from(u32::try_from(s.len(&self.heap)).unwrap_or(0)),
                        0,
                    ));
                }
                if let PropertyKey::Index(i) = key
                    && (i as usize) < s.len(&self.heap)
                {
                    let c =
                        JsStr::from_units(vec![s.units(&self.heap)[i as usize]], &mut self.heap);
                    return Some(PropDesc::data(Value::String(c), ENUMERABLE));
                }
            }
            ObjectKind::Arguments {
                env: Some(env),
                map,
            } => {
                if let PropertyKey::Index(i) = key
                    && let Some(Some(slot)) = map.get(i as usize)
                    && let Some(p) = o.get_element(i)
                {
                    let v = self.heap.env(*env).slots[*slot as usize].get();
                    return Some(PropDesc::data(v, p.attrs));
                }
            }
            ObjectKind::Namespace(_) => return self.namespace_get_own(g, key),
            ObjectKind::List(_) => {
                if let Some(item) = self.list_own_property(g, key) {
                    return Some(item);
                }
            }
            _ => {}
        }
        let p = self.heap.obj(g).get_own(&self.shapes, key)?;
        if matches!(p.slot, Slot::LazyBuiltin(_)) {
            let v = self.materialize_slot(g, key);
            return Some(PropDesc::data(v, p.attrs));
        }
        if let (Slot::LazyAccessor(index), PropertyKey::Atom(a)) = (&p.slot, key) {
            let (index, attrs) = (*index, p.attrs);
            let (get, set) = self.materialize_accessor(g, a, index);
            return Some(PropDesc::from_slot(&Slot::Accessor { get, set }, attrs));
        }
        Some(PropDesc::from_slot(&p.slot, p.attrs))
    }

    /// The value of the plain own data property `key` of `g`, else `undefined`. Runs no script and
    /// creates nothing.
    #[must_use]
    pub fn own_value(&self, g: Gc, key: PropertyKey) -> Value {
        let own = self.heap.obj(g).get_own(&self.shapes, key);
        own.map_or(Value::Undefined, |p| p.slot.value())
    }

    fn proxy_get_own_property(
        &mut self,
        t: Gc,
        h: Gc,
        key: PropertyKey,
    ) -> JsResult<Option<PropDesc>> {
        let Some(trap) = self.trap(h, names::GET_OWN_PROPERTY_DESCRIPTOR)? else {
            return self.get_own_property(t, key);
        };
        let kv = self.key_to_value(key);
        let r = self.call(&trap, &Value::Object(h), &[Value::Object(t), kv])?;
        let target_desc = self.get_own_property(t, key)?;
        if r.is_undefined() {
            let Some(td) = target_desc else {
                return Ok(None);
            };
            if td.configurable == Some(false) {
                return self
                    .type_error("getOwnPropertyDescriptor trap hid a non-configurable property");
            }
            if !self.is_extensible(t)? {
                return self.type_error(
                    "getOwnPropertyDescriptor trap hid a property of a non-extensible target",
                );
            }
            return Ok(None);
        }
        if !r.is_object() {
            return self
                .type_error("getOwnPropertyDescriptor trap returned neither object nor undefined");
        }
        let ext = self.is_extensible(t)?;
        let mut desc = self.to_property_descriptor(&r)?;
        complete_descriptor(&mut desc);
        if !is_compatible_descriptor(ext, &desc, target_desc.as_ref(), &self.heap) {
            return self
                .type_error("getOwnPropertyDescriptor trap returned an incompatible descriptor");
        }
        if desc.configurable == Some(false) {
            match &target_desc {
                None => return self.type_error(
                    "getOwnPropertyDescriptor trap reported non-configurable for missing property",
                ),
                Some(td) if td.configurable == Some(true) => {
                    return self.type_error("getOwnPropertyDescriptor trap reported non-configurable for configurable property");
                }
                Some(td) => {
                    if desc.writable == Some(false) && td.writable == Some(true) {
                        return self.type_error("getOwnPropertyDescriptor trap reported non-writable for writable property");
                    }
                }
            }
        }
        Ok(Some(desc))
    }

    // ----- [[DefineOwnProperty]] -----

    /// `[[DefineOwnProperty]]`.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws, or an array length is invalid.
    pub fn define_own_property(
        &mut self,
        g: Gc,
        key: PropertyKey,
        desc: PropDesc,
    ) -> JsResult<bool> {
        if let Some((t, h)) = self.proxy_parts(g)? {
            return self.proxy_define(t, h, key, desc);
        }
        if let Some(n) = self.ta_numeric(g, key) {
            return self.ta_define(g, n, &desc);
        }
        match &self.heap.obj(g).kind {
            ObjectKind::Array { .. } => self.array_define(g, key, desc),
            ObjectKind::String(s) => {
                let len = s.len(&self.heap);
                if key == PropertyKey::Atom(names::LENGTH)
                    || matches!(key, PropertyKey::Index(i) if (i as usize) < len)
                {
                    let current = self.ordinary_get_own_property(g, key);
                    return Ok(validate_only(false, &desc, current.as_ref(), &self.heap));
                }
                Ok(self.ordinary_define(g, key, desc))
            }
            ObjectKind::Arguments { env: Some(_), .. } => Ok(self.arguments_define(g, key, desc)),
            ObjectKind::Namespace(_) => Ok(self.namespace_define(g, key, &desc)),
            ObjectKind::List(_) if matches!(key, PropertyKey::Index(_)) => Ok(false),
            &ObjectKind::Context(sandbox) => self.context_define((g, sandbox), key, desc),
            &ObjectKind::Guarded(guard) => {
                let value = desc.value.clone().unwrap_or_default();
                let desc = self.from_property_descriptor(&desc);
                self.guarded_set((g, guard), key, value, Some(desc))
            }
            _ => Ok(self.ordinary_define(g, key, desc)),
        }
    }

    /// Asks `guard`, which `g` has, what to store as `key` of it, and stores that.
    fn guarded_set(
        &mut self,
        (g, guard): (Gc, Gc),
        key: PropertyKey,
        value: Value,
        desc: Option<Value>,
    ) -> JsResult<bool> {
        let name = self.key_to_value(key);
        let args = [name, value, desc.unwrap_or_default()];
        let stored = self.call(&Value::Object(guard), &Value::Undefined, &args)?;
        self.define_value(g, key, stored, WEC);
        Ok(true)
    }

    /// `OrdinaryDefineOwnProperty` / `ValidateAndApplyPropertyDescriptor`.
    pub(crate) fn ordinary_define(&mut self, g: Gc, key: PropertyKey, desc: PropDesc) -> bool {
        let current = self.ordinary_get_own_property(g, key);
        let extensible = self.heap.obj(g).extensible();
        let Some(current) = current else {
            if !extensible {
                return false;
            }
            if desc.is_accessor() {
                let attrs = desc.attrs() | ACCESSOR;
                self.define_accessor(
                    g,
                    key,
                    opt_gc(desc.get.as_ref()),
                    opt_gc(desc.set.as_ref()),
                    attrs,
                );
            } else {
                let attrs = desc.attrs() & !ACCESSOR;
                self.define_value(g, key, desc.value.unwrap_or_default(), attrs);
            }
            return true;
        };
        if !validate_only(extensible, &desc, Some(&current), &self.heap) {
            return false;
        }
        // Apply.
        let cur_accessor = current.is_accessor();
        let enumerable = desc.enumerable.or(current.enumerable).unwrap_or(false);
        let configurable = desc.configurable.or(current.configurable).unwrap_or(false);
        let mut attrs = 0;
        if enumerable {
            attrs |= ENUMERABLE;
        }
        if configurable {
            attrs |= CONFIGURABLE;
        }
        if desc.is_accessor() || (cur_accessor && !desc.is_data()) {
            let (cg, cs) = if cur_accessor {
                (opt_gc(current.get.as_ref()), opt_gc(current.set.as_ref()))
            } else {
                (None, None)
            };
            let get = desc.get.as_ref().map_or(cg, |v| opt_gc(Some(v)));
            let set = desc.set.as_ref().map_or(cs, |v| opt_gc(Some(v)));
            self.define_accessor(g, key, get, set, attrs | ACCESSOR);
        } else {
            let writable = desc
                .writable
                .unwrap_or_else(|| !cur_accessor && current.writable.unwrap_or(false));
            if writable {
                attrs |= WRITABLE;
            }
            let value = desc.value.unwrap_or_else(|| {
                if cur_accessor {
                    Value::Undefined
                } else {
                    current.value.unwrap_or_default()
                }
            });
            self.define_value(g, key, value, attrs);
        }
        true
    }

    #[allow(clippy::too_many_lines)] // A flat list of definitions / one arm per case.
    fn array_define(&mut self, g: Gc, key: PropertyKey, mut desc: PropDesc) -> JsResult<bool> {
        let (length, length_writable) = match &self.heap.obj(g).kind {
            ObjectKind::Array {
                length,
                length_writable,
            } => (*length, *length_writable),
            _ => (0, true),
        };
        match key {
            PropertyKey::Atom(names::LENGTH) => {
                let Some(v) = desc.value.take() else {
                    let current = self.ordinary_get_own_property(g, key);
                    if desc.is_accessor() {
                        return Ok(false);
                    }
                    if !validate_only(false, &desc, current.as_ref(), &self.heap) {
                        return Ok(false);
                    }
                    if desc.writable == Some(false)
                        && let ObjectKind::Array {
                            length_writable, ..
                        } = &mut self.heap.obj_mut(g).kind
                    {
                        *length_writable = false;
                    }
                    return Ok(true);
                };
                let new_len = self.to_uint32(&v)?;
                let num = self.to_number(&v)?;
                #[allow(clippy::float_cmp)]
                if f64::from(new_len) != num {
                    return self.range_error("invalid array length");
                }
                // The coercions may have changed the length or made it read-only.
                let (length, length_writable) = match &self.heap.obj(g).kind {
                    ObjectKind::Array {
                        length,
                        length_writable,
                    } => (*length, *length_writable),
                    _ => (length, length_writable),
                };
                let current = PropDesc::data(
                    Value::from(length),
                    if length_writable { WRITABLE } else { 0 },
                );
                let check = PropDesc {
                    value: Some(Value::from(new_len)),
                    ..desc.clone()
                };
                if !validate_only(false, &check, Some(&current), &self.heap) {
                    return Ok(false);
                }
                if new_len >= length {
                    if let ObjectKind::Array {
                        length,
                        length_writable,
                    } = &mut self.heap.obj_mut(g).kind
                    {
                        *length = new_len;
                        if desc.writable == Some(false) {
                            *length_writable = false;
                        }
                    }
                    return Ok(true);
                }
                if !length_writable {
                    return Ok(false);
                }
                let o = self.heap.obj_mut(g);
                let stuck = o.truncate_elements(new_len);
                let final_len = stuck.map_or(new_len, |k| k + 1);
                if let ObjectKind::Array {
                    length,
                    length_writable,
                } = &mut o.kind
                {
                    *length = final_len;
                    if desc.writable == Some(false) {
                        *length_writable = false;
                    }
                }
                Ok(stuck.is_none())
            }
            PropertyKey::Index(i) => {
                if i >= length && !length_writable {
                    return Ok(false);
                }
                // Fast path: plain data element on a dense array.
                if desc.value.is_some()
                    && desc.writable == Some(true)
                    && desc.enumerable == Some(true)
                    && desc.configurable == Some(true)
                    && self.heap.obj(g).extensible()
                {
                    let ok = {
                        let o = self.heap.obj(g);
                        match o.get_element(i) {
                            None => true,
                            Some(p) => p.attrs == WEC && !matches!(p.slot, Slot::Accessor { .. }),
                        }
                    };
                    if ok {
                        self.define_value(g, key, desc.value.unwrap_or_default(), WEC);
                        return Ok(true);
                    }
                }
                if !self.ordinary_define(g, key, desc) {
                    return Ok(false);
                }
                if let ObjectKind::Array { length, .. } = &mut self.heap.obj_mut(g).kind
                    && i >= *length
                {
                    *length = i + 1;
                }
                Ok(true)
            }
            PropertyKey::Atom(_) => Ok(self.ordinary_define(g, key, desc)),
        }
    }

    fn arguments_define(&mut self, g: Gc, key: PropertyKey, desc: PropDesc) -> bool {
        let mapped = match (&self.heap.obj(g).kind, key) {
            (
                ObjectKind::Arguments {
                    env: Some(env),
                    map,
                },
                PropertyKey::Index(i),
            ) => map.get(i as usize).copied().flatten().map(|s| (*env, s, i)),
            _ => None,
        };
        let mut new_desc = desc.clone();
        if let Some((env, slot, _)) = mapped
            && desc.is_data()
            && desc.value.is_none()
            && desc.writable == Some(false)
        {
            new_desc.value = Some(self.heap.env(env).slots[slot as usize].get());
        }
        if !self.ordinary_define(g, key, new_desc) {
            return false;
        }
        if let Some((env, slot, i)) = mapped {
            if desc.is_accessor() {
                self.unmap_argument(g, i);
            } else {
                if let Some(v) = desc.value {
                    self.heap.env_mut(env).slots[slot as usize] = Val::from(v);
                }
                if desc.writable == Some(false) {
                    self.unmap_argument(g, i);
                }
            }
        }
        true
    }

    fn unmap_argument(&mut self, g: Gc, i: u32) {
        if let ObjectKind::Arguments { map, .. } = &mut self.heap.obj_mut(g).kind
            && let Some(m) = map.get_mut(i as usize)
        {
            *m = None;
        }
    }

    fn proxy_define(&mut self, t: Gc, h: Gc, key: PropertyKey, desc: PropDesc) -> JsResult<bool> {
        let Some(trap) = self.trap(h, names::DEFINE_PROPERTY)? else {
            return self.define_own_property(t, key, desc);
        };
        let desc_obj = self.from_property_descriptor(&desc);
        let kv = self.key_to_value(key);
        let r = self
            .call(&trap, &Value::Object(h), &[Value::Object(t), kv, desc_obj])?
            .truthy(&self.heap);
        if !r {
            return Ok(false);
        }
        let target_desc = self.get_own_property(t, key)?;
        let ext = self.is_extensible(t)?;
        let setting_nc = desc.configurable == Some(false);
        match target_desc {
            None => {
                if !ext {
                    return self.type_error(
                        "defineProperty trap added a property to a non-extensible target",
                    );
                }
                if setting_nc {
                    return self.type_error(
                        "defineProperty trap reported non-configurable for missing property",
                    );
                }
            }
            Some(td) => {
                if !is_compatible_descriptor(ext, &desc, Some(&td), &self.heap) {
                    return self.type_error("defineProperty trap: incompatible descriptor");
                }
                if setting_nc && td.configurable == Some(true) {
                    return self.type_error("defineProperty trap: configurability mismatch");
                }
                if td.is_data()
                    && td.configurable == Some(false)
                    && td.writable == Some(true)
                    && desc.writable == Some(false)
                {
                    return self.type_error("defineProperty trap: writability mismatch");
                }
            }
        }
        Ok(true)
    }

    // ----- [[HasProperty]] -----

    /// `[[HasProperty]]`.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws or violates an invariant.
    pub fn has_property(&mut self, g: Gc, key: PropertyKey) -> JsResult<bool> {
        let mut cur = g;
        loop {
            // Ordinary storage answers without a descriptor (as `[[Get]]` does).
            let o = self.heap.obj(cur);
            let ordinary = !matches!(
                (&o.kind, key),
                (
                    ObjectKind::Proxy(_)
                        | ObjectKind::String(_)
                        | ObjectKind::Arguments { env: Some(_), .. }
                        | ObjectKind::Namespace(_)
                        | ObjectKind::Context(_)
                        | ObjectKind::TypedArray(_)
                        | ObjectKind::List(_),
                    _,
                ) | (ObjectKind::Array { .. }, PropertyKey::Atom(names::LENGTH))
            );
            if ordinary {
                if o.get_own(&self.shapes, key).is_some() {
                    return Ok(true);
                }
                match o.proto {
                    Some(p) => {
                        cur = p;
                        continue;
                    }
                    None => return Ok(false),
                }
            }
            if let Some((t, h)) = self.proxy_parts(cur)? {
                let Some(trap) = self.trap(h, names::HAS)? else {
                    return self.has_property(t, key);
                };
                let kv = self.key_to_value(key);
                let r = self
                    .call(&trap, &Value::Object(h), &[Value::Object(t), kv])?
                    .truthy(&self.heap);
                if !r
                    && !self.trap_unconstrained(t, key, true)
                    && let Some(td) = self.get_own_property(t, key)?
                {
                    if td.configurable == Some(false) {
                        return self.type_error("has trap hid a non-configurable property");
                    }
                    if !self.is_extensible(t)? {
                        return self
                            .type_error("has trap hid a property of a non-extensible target");
                    }
                }
                return Ok(r);
            }
            if let Some(n) = self.ta_numeric(cur, key) {
                return Ok(self.ta_valid_index(cur, n).is_some());
            }
            let has_own = if self.sandbox_of(cur).is_some() {
                self.get_own_property(cur, key)?.is_some()
            } else {
                self.ordinary_get_own_property(cur, key).is_some()
            };
            if has_own {
                return Ok(true);
            }
            match self.heap.obj(cur).proto {
                Some(p) => cur = p,
                None => return Ok(false),
            }
        }
    }

    /// `HasOwnProperty`.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws.
    pub fn has_own_property(&mut self, g: Gc, key: PropertyKey) -> JsResult<bool> {
        // Ordinary storage answers without a descriptor (a lazy slot is present as it is).
        let o = self.heap.obj(g);
        let ordinary = !matches!(
            (&o.kind, key),
            (
                ObjectKind::Proxy(_)
                    | ObjectKind::String(_)
                    | ObjectKind::Arguments { env: Some(_), .. }
                    | ObjectKind::Namespace(_)
                    | ObjectKind::Context(_)
                    | ObjectKind::TypedArray(_)
                    | ObjectKind::List(_),
                _,
            ) | (ObjectKind::Array { .. }, PropertyKey::Atom(names::LENGTH))
        );
        if ordinary {
            match o.get_own(&self.shapes, key) {
                None => return Ok(false),
                Some(p) if !matches!(&p.slot, Slot::Data(v) if v.is_empty()) => return Ok(true),
                Some(_) => {}
            }
        }
        Ok(self.get_own_property(g, key)?.is_some())
    }

    // ----- [[Get]] -----

    /// `[[Get]]` with the object as receiver.
    ///
    /// # Errors
    ///
    /// * A getter or proxy trap throws.
    pub fn get(&mut self, g: Gc, key: PropertyKey) -> JsResult<Value> {
        self.get_with_receiver(g, key, &Value::Object(g))
    }

    /// `[[Get]]` with an explicit receiver.
    ///
    /// # Errors
    ///
    /// * A getter or proxy trap throws.
    pub fn get_with_receiver(
        &mut self,
        g: Gc,
        key: PropertyKey,
        receiver: &Value,
    ) -> JsResult<Value> {
        let mut cur = g;
        loop {
            // Fast path for ordinary storage.
            let o = self.heap.obj(cur);
            let found = match (&o.kind, key) {
                (
                    ObjectKind::Proxy(_)
                    | ObjectKind::String(_)
                    | ObjectKind::Arguments { env: Some(_), .. }
                    | ObjectKind::Namespace(_)
                    | ObjectKind::Context(_)
                    | ObjectKind::TypedArray(_)
                    | ObjectKind::List(_),
                    _,
                )
                | (ObjectKind::Array { .. }, PropertyKey::Atom(names::LENGTH)) => None,
                _ => Some(o.get_own(&self.shapes, key)),
            };
            match found {
                Some(Some(p)) => {
                    return match p.slot {
                        Slot::Data(v) => Ok(v.into_value()),
                        Slot::Accessor { get: Some(f), .. } => {
                            self.call(&Value::Object(f), receiver, &[])
                        }
                        Slot::Accessor { get: None, .. } => Ok(Value::Undefined),
                        Slot::LazyPrototype | Slot::LazyBuiltin(_) => {
                            Ok(self.materialize_slot(cur, key))
                        }
                        Slot::LazyAccessor(index) => {
                            let PropertyKey::Atom(atom) = key else {
                                return Ok(Value::Undefined);
                            };
                            match self.materialize_accessor(cur, atom, index) {
                                (Some(getter), _) => {
                                    self.call(&Value::Object(getter), receiver, &[])
                                }
                                (None, _) => Ok(Value::Undefined),
                            }
                        }
                    };
                }
                Some(None) => match o.proto {
                    Some(p) => {
                        cur = p;
                        continue;
                    }
                    None => return Ok(Value::Undefined),
                },
                None => {}
            }
            if let Some((t, h)) = self.proxy_parts(cur)? {
                return self.proxy_get(t, h, key, receiver);
            }
            if let Some(sandbox) = self.sandbox_of(cur)
                && let Some(holder) = self.find_in_sandbox(sandbox, key)?
            {
                return self.get_from_sandbox((cur, sandbox), holder, key);
            }
            if let Some(length) = self.list_length(cur, key) {
                return Ok(length);
            }
            if let Some(n) = self.ta_numeric(cur, key) {
                return Ok(self
                    .ta_valid_index(cur, n)
                    .map_or(Value::Undefined, |i| self.ta_get(cur, i)));
            }
            match self.ordinary_get_own_property(cur, key) {
                Some(d) => {
                    if let Some(v) = d.value {
                        if matches!(v, Value::Empty) {
                            return self
                                .reference_error("Cannot access binding before initialization");
                        }
                        return Ok(v);
                    }
                    return match d.get {
                        Some(f) if !f.is_undefined() => self.call(&f, receiver, &[]),
                        _ => Ok(Value::Undefined),
                    };
                }
                None => match self.heap.obj(cur).proto {
                    Some(p) => cur = p,
                    None => return Ok(Value::Undefined),
                },
            }
        }
    }

    fn proxy_get(&mut self, t: Gc, h: Gc, key: PropertyKey, receiver: &Value) -> JsResult<Value> {
        let Some(trap) = self.trap(h, names::GET)? else {
            return self.get_with_receiver(t, key, receiver);
        };
        let kv = self.key_to_value(key);
        let r = self.call(
            &trap,
            &Value::Object(h),
            &[Value::Object(t), kv, receiver.clone()],
        )?;
        if self.trap_unconstrained(t, key, false) {
            return Ok(r);
        }
        if let Some(td) = self.get_own_property(t, key)?
            && td.configurable == Some(false)
        {
            if td.is_data()
                && td.writable == Some(false)
                && !r.same_value(td.value.as_ref().unwrap_or(&Value::Undefined), &self.heap)
            {
                return self.type_error("get trap result differs from non-writable property");
            }
            if td.is_accessor()
                && td.get.as_ref().is_none_or(Value::is_undefined)
                && !r.is_undefined()
            {
                return self.type_error("get trap returned a value for an accessor without getter");
            }
        }
        Ok(r)
    }

    /// `GetV`: property access on any value.
    ///
    /// # Errors
    ///
    /// * The value is null/undefined, or a getter throws.
    pub fn get_v(&mut self, v: &Value, key: PropertyKey) -> JsResult<Value> {
        match v {
            Value::Object(g) => self.get_with_receiver(*g, key, v),
            Value::String(s) => {
                if key == PropertyKey::Atom(names::LENGTH) {
                    return Ok(Value::from(
                        u32::try_from(s.len(&self.heap)).unwrap_or(u32::MAX),
                    ));
                }
                if let PropertyKey::Index(i) = key
                    && let Some(u) = s.at(i as usize, &self.heap)
                {
                    return Ok(Value::String(JsStr::from_units(vec![u], &mut self.heap)));
                }
                let p = self.intrinsics.string_prototype;
                self.get_with_receiver(p, key, v)
            }
            Value::Undefined | Value::Null | Value::Empty => {
                let name = self.key_name(key);
                let what = if v.is_undefined() {
                    "undefined"
                } else {
                    "null"
                };
                self.type_error(&format!(
                    "Cannot read properties of {what} (reading '{name}')"
                ))
            }
            _ => {
                let p = self.proto_of_primitive(v);
                self.get_with_receiver(p, key, v)
            }
        }
    }

    pub(crate) const fn proto_of_primitive(&self, v: &Value) -> Gc {
        let i = &self.intrinsics;
        match v {
            Value::Bool(_) => i.boolean_prototype,
            Value::Number(_) => i.number_prototype,
            Value::String(_) => i.string_prototype,
            Value::Symbol(_) => i.symbol_prototype,
            Value::BigInt(_) => i.bigint_prototype,
            _ => i.object_prototype,
        }
    }

    // ----- [[Set]] -----

    /// `[[Set]]`.
    ///
    /// # Errors
    ///
    /// * A setter or proxy trap throws.
    pub fn set(&mut self, g: Gc, key: PropertyKey, v: Value, receiver: &Value) -> JsResult<bool> {
        if matches!(self.heap.obj(g).kind, ObjectKind::Namespace(_)) && !self.key_is_symbol(key) {
            return Ok(false);
        }
        // Fast path: receiver is the object, own writable data property, ordinary storage.
        // `absent`: the lookup found no own property of that name (an addition need not look
        // again).
        let mut absent = false;
        if let Value::Object(r) = receiver
            && *r == g
        {
            let o = self.heap.obj_mut(g);
            match (&o.kind, key) {
                (
                    ObjectKind::Ordinary | ObjectKind::Function(_) | ObjectKind::Error(_),
                    PropertyKey::Atom(a),
                ) => {
                    let own = o.get_named(&self.shapes, a);
                    absent = own.is_none();
                    if let Some((i, p)) = own
                        && p.attrs & ACCESSOR == 0
                    {
                        if p.attrs & WRITABLE == 0 {
                            return Ok(false);
                        }
                        if o.shape().is_some() {
                            o.set_slot_at(i, Val::from(v));
                            return Ok(true);
                        }
                        // A dictionary-mode object's own writable data property: stored in
                        // place (no descriptor, no redefinition).
                        if matches!(p.slot, Slot::Data(_))
                            && let Some((slot, _)) = o.dict_entry_mut(i, a)
                        {
                            *slot = Slot::Data(Val::from(v));
                            return Ok(true);
                        }
                    }
                }
                (&ObjectKind::Guarded(guard), _) => {
                    return self.guarded_set((g, guard), key, v, None);
                }
                (ObjectKind::Array { .. } | ObjectKind::Ordinary, PropertyKey::Index(i)) => {
                    if let Some(vec) = o.elements.dense_vec()
                        && vec.get(i as usize).is_some_and(|e| !e.is_empty())
                    {
                        o.try_put_dense(i, Val::from(v));
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
        if let (Value::Object(r), PropertyKey::Atom(a)) = (receiver, key)
            && *r == g
            && self.try_add_named(g, a, &v, absent)
        {
            return Ok(true);
        }
        self.set_slow(g, key, v, receiver)
    }

    /// `[[Set]]` of a new property on an ordinary extensible object whose prototype chain
    /// (of ordinary objects) has no accessor or read-only property with that name: adds the
    /// property. Returns false (doing nothing) when the general algorithm is needed.
    ///
    /// Additions to shaped objects that are not prototypes go through the shared set cache
    /// (`Runtime::set_cached`, the entries the interpreter's polymorphic set sites use): a
    /// transition recorded for the object's shape, prototype and the name in the current
    /// prototype epoch means the name is new to the shape and no prototype keeps it from being
    /// added: none has it, or the first that does has it as a writable value.
    /// `absent` says the caller already found that `g` has no own property `a`.
    fn try_add_named(&mut self, g: Gc, a: crate::value::Atom, v: &Value, absent: bool) -> bool {
        let o = self.heap.obj(g);
        if !o.extensible()
            || !matches!(
                o.kind,
                ObjectKind::Ordinary | ObjectKind::Function(_) | ObjectKind::Error(_)
            )
        {
            return false;
        }
        let cacheable = o.shape().filter(|_| !o.is_proto());
        if let Some(shape) = cacheable
            && let Some(e) = self.set_cached(g, shape, a)
            && e.kind == crate::bytecode::IcKind::Transition
            && e.epoch == self.shapes.epoch()
            && self.shapes.is_live(e.holder)
        {
            if o.slots_full() {
                self.heap.reserve_slots(g, 1);
            }
            self.heap.obj_mut(g).push_slot(e.holder, Val::from(v));
            self.heap.note_growth(24);
            return true;
        }
        let o = self.heap.obj(g);
        if !absent && o.get_named(&self.shapes, a).is_some() {
            return false;
        }
        let proto = o.proto;
        if !self.chain_allows(g, proto, a) {
            return false;
        }
        let epoch = self.shapes.epoch();
        let before = cacheable.map(|shape| (shape, self.shapes.count(shape)));
        self.heap
            .put_new_named(g, &mut self.shapes, a, Slot::Data(Val::from(v)), WEC);
        if let Some((shape, count)) = before
            && let Some(next) = self.heap.obj(g).shape()
            && self.shapes.count(next) == count + 1
        {
            let proto = super::interp::proto_key(proto);
            self.note_set_cached(
                shape,
                proto,
                a,
                crate::bytecode::IcEntry {
                    kind: crate::bytecode::IcKind::Transition,
                    shape: shape + 1,
                    slot: count,
                    holder: next,
                    proto,
                    epoch,
                },
            );
        }
        true
    }

    /// `[[Set]]` of `a` on dictionary-mode ordinary object `g` as its own receiver, when it
    /// needs no descriptor: an own writable data property is stored in place, and a name new
    /// to an extensible `g` whose prototype chain has no accessor or read-only property of
    /// that name is added. Returns false (doing nothing) when the general algorithm is
    /// needed (or `g` is not a dictionary-mode ordinary object).
    pub(super) fn try_set_dict(&mut self, g: Gc, a: Atom, v: &Value) -> bool {
        let o = self.heap.obj(g);
        if o.shape().is_some()
            || !matches!(
                o.kind,
                ObjectKind::Ordinary | ObjectKind::Function(_) | ObjectKind::Error(_)
            )
        {
            return false;
        }
        if let Some((index, own)) = o.get_named(&self.shapes, a) {
            if own.attrs & (ACCESSOR | WRITABLE) != WRITABLE || !matches!(own.slot, Slot::Data(_)) {
                return false;
            }
            return self
                .heap
                .obj_mut(g)
                .dict_entry_mut(index, a)
                .map(|(slot, _)| *slot = Slot::Data(Val::from(v)))
                .is_some();
        }
        if !o.extensible() {
            return false;
        }
        let proto = o.proto;
        if !self.chain_allows(g, proto, a) {
            return false;
        }
        self.heap
            .put_new_named(g, &mut self.shapes, a, Slot::Data(Val::from(v)), WEC);
        true
    }

    /// Whether nothing on receiver `g`'s prototype chain (from `proto`, its prototype) keeps
    /// `[[Set]]` from adding a name new to it: no prototype has the name, or the first that does
    /// has it as a writable value. An accessor, a read-only value or an exotic object leaves it to the general
    /// algorithm.
    ///
    /// If so, the shared lookup cache remembers it (`chain_is_open`), so later additions of the
    /// name to any receiver with the same prototype skip the walk within the prototype epoch. The
    /// epoch changes whenever any object used as a prototype gains, loses or reconfigures a property or changes its own
    /// prototype, and when a collection frees a prototype (whose cell index the entry names).
    fn chain_allows(&mut self, g: Gc, proto: Option<Gc>, a: Atom) -> bool {
        if self.chain_is_open(g, a) {
            return true;
        }
        let mut cur = proto;
        while let Some(p) = cur {
            let po = self.heap.obj(p);
            let ordinary = match po.kind {
                ObjectKind::Ordinary | ObjectKind::Function(_) | ObjectKind::Error(_) => true,
                ObjectKind::Array { .. } => a != names::LENGTH,
                _ => false,
            };
            if !ordinary {
                return false;
            }
            if let Some((_, prop)) = po.get_named(&self.shapes, a) {
                if prop.attrs & ACCESSOR != 0 || prop.attrs & WRITABLE == 0 {
                    return false;
                }
                break;
            }
            cur = po.proto;
        }
        self.note_chain_open(proto, a);
        true
    }

    /// Whether the shared lookup cache holds, for receiver `g`'s prototype and `a` in the current
    /// prototype epoch, that nothing on the prototype chain keeps `a` from being added to a
    /// receiver: up to the first object that has `a`, as a writable value, every one keeps its
    /// named properties in its own storage (no proxy or other exotic object; an array prototype
    /// counts only for names other than `length`).
    #[inline]
    pub(super) fn chain_is_open(&self, g: Gc, a: Atom) -> bool {
        self.set_cached(g, super::interp::CHAIN_SHAPE, a)
            .is_some_and(|e| {
                e.kind == crate::bytecode::IcKind::Absent && e.epoch == self.shapes.epoch()
            })
    }

    /// Records [`Runtime::chain_is_open`]'s entry for prototype `proto` and `a` (the caller
    /// walked the chain).
    pub(super) fn note_chain_open(&mut self, proto: Option<Gc>, a: Atom) {
        let proto = super::interp::proto_key(proto);
        let epoch = self.shapes.epoch();
        self.note_set_cached(
            super::interp::CHAIN_SHAPE,
            proto,
            a,
            crate::bytecode::IcEntry {
                kind: crate::bytecode::IcKind::Absent,
                shape: super::interp::CHAIN_SHAPE + 1,
                proto,
                epoch,
                ..crate::bytecode::IcEntry::default()
            },
        );
    }

    fn set_slow(&mut self, g: Gc, key: PropertyKey, v: Value, receiver: &Value) -> JsResult<bool> {
        let mut cur = g;
        let own_desc = loop {
            if let Some((t, h)) = self.proxy_parts(cur)? {
                return self.proxy_set(t, h, key, v, receiver);
            }
            if let Some(sandbox) = self.sandbox_of(cur) {
                if matches!(receiver, Value::Object(r) if *r == cur) {
                    return self.context_set((cur, sandbox), key, v);
                }
                if let Some(d) = self.get_own_property(cur, key)? {
                    break Some(d);
                }
            }
            if let Some(n) = self.ta_numeric(cur, key) {
                if matches!(receiver, Value::Object(r) if *r == cur) {
                    self.ta_set_element(cur, n, &v)?;
                    return Ok(true);
                }
                if self.ta_valid_index(cur, n).is_none() {
                    return Ok(true);
                }
            }
            if let Some(d) = self.ordinary_get_own_property(cur, key) {
                break Some(d);
            }
            match self.heap.obj(cur).proto {
                Some(p) => cur = p,
                None => break None,
            }
        };
        let own_desc = own_desc.unwrap_or_else(|| PropDesc::data(Value::Undefined, WEC));
        if own_desc.is_data() {
            if own_desc.writable == Some(false) {
                return Ok(false);
            }
            let Value::Object(r) = receiver else {
                return Ok(false);
            };
            let r = *r;
            if let Some(existing) = self.get_own_property(r, key)? {
                if existing.is_accessor() || existing.writable == Some(false) {
                    return Ok(false);
                }
                return self.define_own_property(
                    r,
                    key,
                    PropDesc {
                        value: Some(v),
                        ..PropDesc::default()
                    },
                );
            }
            return self.define_own_property(r, key, PropDesc::data(v, WEC));
        }
        match own_desc.set {
            Some(f) if !f.is_undefined() => {
                self.call(&f, receiver, &[v])?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn proxy_set(
        &mut self,
        t: Gc,
        h: Gc,
        key: PropertyKey,
        v: Value,
        receiver: &Value,
    ) -> JsResult<bool> {
        let Some(trap) = self.trap(h, names::SET)? else {
            return self.set(t, key, v, receiver);
        };
        let kv = self.key_to_value(key);
        let r = self
            .call(
                &trap,
                &Value::Object(h),
                &[Value::Object(t), kv, v.clone(), receiver.clone()],
            )?
            .truthy(&self.heap);
        if !r {
            return Ok(false);
        }
        if self.trap_unconstrained(t, key, false) {
            return Ok(true);
        }
        if let Some(td) = self.get_own_property(t, key)?
            && td.configurable == Some(false)
        {
            if td.is_data()
                && td.writable == Some(false)
                && !v.same_value(td.value.as_ref().unwrap_or(&Value::Undefined), &self.heap)
            {
                return self.type_error("set trap changed a non-writable property");
            }
            if td.is_accessor() && td.set.as_ref().is_none_or(Value::is_undefined) {
                return self.type_error("set trap succeeded for an accessor without setter");
            }
        }
        Ok(true)
    }

    /// `PutValue` semantics on any base value; throws in strict mode on failure.
    ///
    /// # Errors
    ///
    /// * The base is null/undefined, a setter throws, or the assignment fails in strict code.
    pub fn put_v(
        &mut self,
        base: &Value,
        key: PropertyKey,
        v: Value,
        strict: bool,
    ) -> JsResult<()> {
        let ok = match base {
            Value::Object(g) => self.set(*g, key, v, base)?,
            Value::Undefined | Value::Null => {
                let name = self.key_name(key);
                return self.type_error(&format!(
                    "cannot set properties of {} (setting '{name}')",
                    if base.is_undefined() {
                        "undefined"
                    } else {
                        "null"
                    }
                ));
            }
            _ => {
                let p = self.proto_of_primitive(base);
                self.set(p, key, v, base)?
            }
        };
        if !ok && strict {
            return self.refuse_set(base, key);
        }
        Ok(())
    }

    // ----- [[Delete]] -----

    /// `[[Delete]]`.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws or violates an invariant.
    pub fn delete(&mut self, g: Gc, key: PropertyKey) -> JsResult<bool> {
        if let Some((t, h)) = self.proxy_parts(g)? {
            let Some(trap) = self.trap(h, names::DELETE_PROPERTY)? else {
                return self.delete(t, key);
            };
            let kv = self.key_to_value(key);
            let r = self
                .call(&trap, &Value::Object(h), &[Value::Object(t), kv])?
                .truthy(&self.heap);
            if !r {
                return Ok(false);
            }
            if let Some(td) = self.get_own_property(t, key)? {
                if td.configurable == Some(false) {
                    return self
                        .type_error("deleteProperty trap deleted a non-configurable property");
                }
                if !self.is_extensible(t)? {
                    return self.type_error(
                        "deleteProperty trap deleted a property of a non-extensible target",
                    );
                }
            }
            return Ok(true);
        }
        if matches!(self.heap.obj(g).kind, ObjectKind::Namespace(_)) {
            return Ok(self.namespace_get_own(g, key).is_none());
        }
        if let Some(sandbox) = self.sandbox_of(g)
            && !self.delete(sandbox, key)?
        {
            return Ok(false);
        }
        if let Some(n) = self.ta_numeric(g, key) {
            return Ok(self.ta_valid_index(g, n).is_none());
        }
        let Some(d) = self.ordinary_get_own_property(g, key) else {
            return Ok(true);
        };
        // (Its items and names are not properties to delete.)
        let is_list = matches!(self.heap.obj(g).kind, ObjectKind::List(_));
        if is_list && self.heap.obj(g).get_own(&self.shapes, key).is_none() {
            return Ok(false);
        }
        if d.configurable != Some(true) {
            return Ok(false);
        }
        let shapes = &self.shapes;
        let o = self.heap.obj_mut(g);
        match key {
            PropertyKey::Index(i) => {
                o.remove_element(i);
                if let ObjectKind::Arguments { map, .. } = &mut o.kind
                    && let Some(m) = map.get_mut(i as usize)
                {
                    *m = None;
                }
            }
            PropertyKey::Atom(a) => {
                o.remove_named(shapes, a);
            }
        }
        Ok(true)
    }

    // ----- [[OwnPropertyKeys]] -----

    /// `[[OwnPropertyKeys]]`: indices ascending, then strings, then symbols in creation order.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws or violates an invariant.
    pub fn own_property_keys(&mut self, g: Gc) -> JsResult<Vec<PropertyKey>> {
        if let Some((t, h)) = self.proxy_parts(g)? {
            return self.proxy_own_keys(t, h);
        }
        if let Some(sandbox) = self.sandbox_of(g) {
            return self.context_keys((g, sandbox));
        }
        // One key per index: a typed array's or a string's are many times its elements.
        let listed = self.list_items(g).map_or(0, <[Value]>::len);
        let o = self.heap.obj(g);
        let count = match &o.kind {
            ObjectKind::List(_) => listed,
            ObjectKind::TypedArray(_) => self.ta_length(g).unwrap_or(0),
            ObjectKind::String(s) => s.len(&self.heap),
            _ => o.dense().map_or(0, crate::heap::DenseVec::len),
        };
        if count > 4096 {
            self.check_heap_room(count * size_of::<PropertyKey>())?;
        }
        Ok(self.ordinary_own_keys(g))
    }

    pub(crate) fn ordinary_own_keys(&self, g: Gc) -> Vec<PropertyKey> {
        let o = self.heap.obj(g);
        if let ObjectKind::Namespace(ns) = &o.kind {
            let mut out: Vec<PropertyKey> = ns
                .bindings
                .iter()
                .map(|(a, _)| PropertyKey::Atom(*a))
                .collect();
            out.push(PropertyKey::Atom(symbols::TO_STRING_TAG));
            return out;
        }
        let mut out = Vec::new();
        if matches!(o.kind, ObjectKind::TypedArray(_)) {
            for i in 0..self.ta_length(g).unwrap_or(0) {
                out.push(PropertyKey::Index(u32::try_from(i).unwrap_or(u32::MAX)));
            }
        }
        if let ObjectKind::String(s) = &o.kind {
            for i in 0..s.len(&self.heap) {
                out.push(PropertyKey::Index(u32::try_from(i).unwrap_or(u32::MAX)));
            }
        }
        if let ObjectKind::List(list) = &o.kind {
            let count = u32::try_from(list.items.len()).unwrap_or(u32::MAX);
            out.extend((0..count).map(PropertyKey::Index));
        }
        let elems = o.element_keys();
        if let ObjectKind::String(s) = &o.kind {
            out.extend(
                elems
                    .into_iter()
                    .filter(|&i| i as usize >= s.len(&self.heap))
                    .map(PropertyKey::Index),
            );
        } else {
            out.extend(elems.into_iter().map(PropertyKey::Index));
        }
        let named = o.named_keys(&self.shapes);
        let (mut strs, mut syms): (Vec<_>, Vec<_>) = (Vec::new(), Vec::new());
        match &o.kind {
            ObjectKind::Array { .. } | ObjectKind::String(_) => {
                strs.push(PropertyKey::Atom(names::LENGTH));
            }
            _ => {}
        }
        for (a, _) in named {
            if self.atoms.is_symbol(a) {
                syms.push(PropertyKey::Atom(a));
            } else {
                strs.push(PropertyKey::Atom(a));
            }
        }
        out.append(&mut strs);
        out.append(&mut syms);
        out
    }

    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    fn proxy_own_keys(&mut self, t: Gc, h: Gc) -> JsResult<Vec<PropertyKey>> {
        let Some(trap) = self.trap(h, names::OWN_KEYS)? else {
            return self.own_property_keys(t);
        };
        let r = self.call(&trap, &Value::Object(h), &[Value::Object(t)])?;
        let Value::Object(arr) = r else {
            return self.type_error("ownKeys trap result is not an object");
        };
        let len = self.length_of_array_like(arr)?;
        let mut keys = Vec::new();
        for i in 0..len {
            self.native_tick()?;
            let v = self.get(
                arr,
                PropertyKey::Index(u32::try_from(i).unwrap_or(u32::MAX)),
            )?;
            if !matches!(v, Value::String(_) | Value::Symbol(_)) {
                return self.type_error("ownKeys trap result contains a non-key");
            }
            let k = self.to_property_key(&v)?;
            if keys.contains(&k) {
                return self.type_error("ownKeys trap result contains duplicates");
            }
            keys.push(k);
        }
        let ext = self.is_extensible(t)?;
        let target_keys = self.own_property_keys(t)?;
        let mut nonconfig = Vec::new();
        let mut config = Vec::new();
        for k in target_keys {
            let d = self.get_own_property(t, k)?;
            if d.is_some_and(|d| d.configurable == Some(false)) {
                nonconfig.push(k);
            } else {
                config.push(k);
            }
        }
        if ext && nonconfig.is_empty() {
            return Ok(keys);
        }
        let mut unchecked = keys.clone();
        for k in &nonconfig {
            let Some(i) = unchecked.iter().position(|x| x == k) else {
                return self.type_error("ownKeys trap result omits a non-configurable key");
            };
            unchecked.remove(i);
        }
        if ext {
            return Ok(keys);
        }
        for k in &config {
            let Some(i) = unchecked.iter().position(|x| x == k) else {
                return self
                    .type_error("ownKeys trap result omits a key of a non-extensible target");
            };
            unchecked.remove(i);
        }
        if !unchecked.is_empty() {
            return self.type_error("ownKeys trap added keys to a non-extensible target");
        }
        Ok(keys)
    }

    // ----- descriptors -----

    /// `ToPropertyDescriptor`.
    ///
    /// # Errors
    ///
    /// * Not an object, a getter throws, or the descriptor mixes data and accessor fields.
    pub fn to_property_descriptor(&mut self, v: &Value) -> JsResult<PropDesc> {
        let Value::Object(g) = v else {
            return self.type_error("property description must be an object");
        };
        let g = *g;
        let mut d = PropDesc::default();
        let fields = [
            names::ENUMERABLE,
            names::CONFIGURABLE,
            names::VALUE,
            names::WRITABLE,
            names::GET,
            names::SET,
        ];
        for (i, f) in fields.iter().enumerate() {
            if self.has_property(g, (*f).into())? {
                let val = self.get(g, (*f).into())?;
                match i {
                    0 => d.enumerable = Some(val.truthy(&self.heap)),
                    1 => d.configurable = Some(val.truthy(&self.heap)),
                    2 => d.value = Some(val),
                    3 => d.writable = Some(val.truthy(&self.heap)),
                    4 => {
                        if !val.is_undefined() && !self.is_callable(&val) {
                            return self.type_error("getter must be a function");
                        }
                        d.get = Some(val);
                    }
                    _ => {
                        if !val.is_undefined() && !self.is_callable(&val) {
                            return self.type_error("setter must be a function");
                        }
                        d.set = Some(val);
                    }
                }
            }
        }
        if d.is_accessor() && d.is_data() {
            return self.type_error("invalid property descriptor: cannot both specify accessors and a value or writable attribute");
        }
        Ok(d)
    }

    /// `FromPropertyDescriptor`.
    pub fn from_property_descriptor(&mut self, d: &PropDesc) -> Value {
        let o = self.new_object();
        if let Some(v) = &d.value {
            self.define_value(o, names::VALUE.into(), v.clone(), WEC);
        }
        if let Some(w) = d.writable {
            self.define_value(o, names::WRITABLE.into(), Value::Bool(w), WEC);
        }
        if let Some(g) = &d.get {
            self.define_value(o, names::GET.into(), g.clone(), WEC);
        }
        if let Some(s) = &d.set {
            self.define_value(o, names::SET.into(), s.clone(), WEC);
        }
        if let Some(e) = d.enumerable {
            self.define_value(o, names::ENUMERABLE.into(), Value::Bool(e), WEC);
        }
        if let Some(c) = d.configurable {
            self.define_value(o, names::CONFIGURABLE.into(), Value::Bool(c), WEC);
        }
        Value::Object(o)
    }

    /// `DefinePropertyOrThrow`.
    ///
    /// # Errors
    ///
    /// * The definition fails.
    pub fn define_property_or_throw(
        &mut self,
        g: Gc,
        key: PropertyKey,
        d: PropDesc,
    ) -> JsResult<()> {
        if !self.define_own_property(g, key, d)? {
            return self.refuse_define(g, key);
        }
        Ok(())
    }

    /// `CreateDataProperty`.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws.
    pub fn create_data_property(&mut self, g: Gc, key: PropertyKey, v: Value) -> JsResult<bool> {
        if self.plain_data_define(g, key) {
            self.define_value(g, key, v, WEC);
            return Ok(true);
        }
        self.define_own_property(g, key, PropDesc::data(v, WEC))
    }

    /// Whether `CreateDataProperty(g, key, ...)` reduces to storing the value: `g` is an
    /// ordinary object (or an array and `key` an index it may take), and `key` is absent
    /// from an extensible object or a data property that is already writable, enumerable
    /// and configurable. No descriptor is built for it.
    fn plain_data_define(&self, g: Gc, key: PropertyKey) -> bool {
        let o = self.heap.obj(g);
        let ok_kind = match (&o.kind, key) {
            (ObjectKind::Ordinary, _) => true,
            (
                ObjectKind::Array {
                    length,
                    length_writable,
                },
                PropertyKey::Index(i),
            ) => i != u32::MAX && (i < *length || *length_writable),
            _ => false,
        };
        if !ok_kind {
            return false;
        }
        let current = match key {
            PropertyKey::Atom(a) => o.get_named(&self.shapes, a).map(|(_, p)| p),
            PropertyKey::Index(i) => o.get_element(i),
        };
        match current {
            None => o.extensible(),
            Some(p) => p.attrs == WEC && matches!(p.slot, Slot::Data(_)),
        }
    }

    /// `CreateDataPropertyOrThrow`.
    ///
    /// # Errors
    ///
    /// * The definition fails.
    pub fn create_data_property_or_throw(
        &mut self,
        g: Gc,
        key: PropertyKey,
        v: Value,
    ) -> JsResult<()> {
        if !self.create_data_property(g, key, v)? {
            return self.refuse_define(g, key);
        }
        Ok(())
    }

    // ----- conversions -----

    /// `ToObject`.
    ///
    /// # Errors
    ///
    /// * The value is null or undefined.
    pub fn to_object(&mut self, v: &Value) -> JsResult<Gc> {
        let kind = match v {
            Value::Object(g) => return Ok(*g),
            Value::Undefined | Value::Null | Value::Empty => {
                return self.type_error("cannot convert undefined or null to object");
            }
            Value::Bool(b) => ObjectKind::Boolean(*b),
            Value::Number(n) => ObjectKind::Number(*n),
            Value::String(s) => ObjectKind::String(*s),
            Value::Symbol(s) => ObjectKind::Symbol(*s),
            Value::BigInt(b) => ObjectKind::BigInt(*b),
        };
        let p = self.proto_of_primitive(v);
        Ok(self.new_object_with(Some(p), kind))
    }

    /// `ToPrimitive` with a hint (`None` = default).
    ///
    /// # Errors
    ///
    /// * A conversion method throws or no method returns a primitive.
    pub fn to_primitive(&mut self, v: &Value, hint: Option<&str>) -> JsResult<Value> {
        let Value::Object(g) = v else {
            return Ok(v.clone());
        };
        let g = *g;
        let exotic = self.get(g, symbols::TO_PRIMITIVE.into())?;
        if !exotic.is_nullish() {
            if !self.is_callable(&exotic) {
                return self.type_error("Symbol.toPrimitive is not a function");
            }
            let h = Value::string_in(hint.unwrap_or("default"), &mut self.heap);
            let r = self.call(&exotic, v, &[h])?;
            if r.is_object() {
                return self.type_error("cannot convert object to primitive value");
            }
            return Ok(r);
        }
        let order = if hint == Some("string") {
            [names::TO_STRING, names::VALUE_OF]
        } else {
            [names::VALUE_OF, names::TO_STRING]
        };
        for m in order {
            let f = self.get(g, m.into())?;
            if self.is_callable(&f) {
                let r = self.call(&f, v, &[])?;
                if !r.is_object() {
                    return Ok(r);
                }
            }
        }
        self.type_error("cannot convert object to primitive value")
    }

    /// `ToNumber`.
    ///
    /// # Errors
    ///
    /// * Symbols and `BigInt`s cannot be converted; conversion methods may throw.
    pub fn to_number(&mut self, v: &Value) -> JsResult<f64> {
        Ok(match v {
            Value::Number(n) => *n,
            Value::Undefined | Value::Empty => f64::NAN,
            Value::Null => 0.0,
            Value::Bool(b) => f64::from(u8::from(*b)),
            Value::String(s) => self.heap.with_units(*s, crate::number::string_to_number),
            Value::Symbol(_) => {
                return self.type_error("Cannot convert a Symbol value to a number");
            }
            Value::BigInt(_) => {
                return self.type_error("cannot convert a BigInt value to a number");
            }
            Value::Object(_) => {
                let p = self.to_primitive(v, Some("number"))?;
                return self.to_number(&p);
            }
        })
    }

    /// `ToNumeric`: a number or a `BigInt`.
    ///
    /// # Errors
    ///
    /// * Conversion methods may throw; symbols cannot be converted.
    pub fn to_numeric(&mut self, v: &Value) -> JsResult<Value> {
        let p = self.to_primitive(v, Some("number"))?;
        if let Value::BigInt(_) = p {
            return Ok(p);
        }
        Ok(Value::Number(self.to_number(&p)?))
    }

    /// `ToIntegerOrInfinity`.
    ///
    /// # Errors
    ///
    /// * Conversion may throw.
    pub fn to_integer(&mut self, v: &Value) -> JsResult<f64> {
        let n = self.to_number(v)?;
        Ok(crate::number::to_integer_or_infinity(n))
    }

    /// `ToUint32`.
    ///
    /// # Errors
    ///
    /// * Conversion may throw.
    pub fn to_uint32(&mut self, v: &Value) -> JsResult<u32> {
        Ok(crate::number::to_uint32(self.to_number(v)?))
    }

    /// `ToInt32`.
    ///
    /// # Errors
    ///
    /// * Conversion may throw.
    pub fn to_int32(&mut self, v: &Value) -> JsResult<i32> {
        Ok(crate::number::to_int32(self.to_number(v)?))
    }

    /// `ToLength`.
    ///
    /// # Errors
    ///
    /// * Conversion may throw.
    pub fn to_length(&mut self, v: &Value) -> JsResult<u64> {
        let n = self.to_integer(v)?;
        if n <= 0.0 {
            return Ok(0);
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Ok(n.min(9_007_199_254_740_991.0) as u64)
    }

    /// `ToIndex`.
    ///
    /// # Errors
    ///
    /// * Out of range or conversion throws.
    pub fn to_index(&mut self, v: &Value) -> JsResult<u64> {
        if v.is_undefined() {
            return Ok(0);
        }
        let n = self.to_integer(v)?;
        if !(0.0..=9_007_199_254_740_991.0).contains(&n) {
            return self.range_error("index out of range");
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Ok(n as u64)
    }

    /// `Number::toString(n)` as a string, from a small cache of recent conversions (pages
    /// convert the same indexes, sizes and counters over and over).
    pub(crate) fn number_string(&mut self, n: f64) -> JsStr {
        const SLOTS: usize = 512;
        let bits = n.to_bits();
        // Fibonacci hashing of the bits picks the slot.
        #[allow(clippy::cast_possible_truncation)]
        let slot = (bits.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 55) as usize % SLOTS;
        if let Some((key, Some(s))) = self.number_strings.get(slot)
            && *key == bits
        {
            return *s;
        }
        let s = if n.fract() == 0.0 && n.abs() < 1e15 {
            // Integers (the common case) are spelled as ASCII straight into a one-byte cell.
            let mut buf = [0u8; 17];
            let mut at = buf.len();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // |n| < 10^15.
            let mut m = n.abs() as u64;
            loop {
                at -= 1;
                buf[at] = b'0' + u8::try_from(m % 10).unwrap_or(0);
                m /= 10;
                if m == 0 {
                    break;
                }
            }
            if n < 0.0 {
                at -= 1;
                buf[at] = b'-';
            }
            JsStr(self.heap.alloc_ascii(&buf[at..]))
        } else {
            JsStr::from_text(crate::number::number_to_string(n), &mut self.heap)
        };
        if self.number_strings.is_empty() {
            self.number_strings = vec![(0, None); SLOTS];
        }
        self.number_strings[slot] = (bits, Some(s));
        s
    }

    /// The shared string of `null`, `true` or `false` (`ToString` results): an atom's string,
    /// interned on first use (`Runtime::literal_atoms[i]`).
    fn literal_string(&mut self, i: usize, text: &str) -> JsStr {
        let a = if let Some(a) = self.literal_atoms[i] {
            a
        } else {
            let a = self.atoms.intern_str(text);
            self.literal_atoms[i] = Some(a);
            a
        };
        self.atom_string(a)
    }

    /// `ToString`.
    ///
    /// # Errors
    ///
    /// * Symbols cannot be converted; conversion methods may throw.
    pub fn to_string(&mut self, v: &Value) -> JsResult<JsStr> {
        Ok(match v {
            Value::String(s) => *s,
            Value::Undefined | Value::Empty => self.atom_string(names::UNDEFINED),
            Value::Null => self.literal_string(0, "null"),
            Value::Bool(true) => self.literal_string(1, "true"),
            Value::Bool(false) => self.literal_string(2, "false"),
            Value::Number(n) => self.number_string(*n),
            Value::BigInt(b) => {
                JsStr::from_text(b.get(&self.heap).to_string_radix(10), &mut self.heap)
            }
            Value::Symbol(_) => {
                return self.type_error("Cannot convert a Symbol value to a string");
            }
            Value::Object(_) => {
                let p = self.to_primitive(v, Some("string"))?;
                return self.to_string(&p);
            }
        })
    }

    /// `ToPropertyKey`.
    ///
    /// # Errors
    ///
    /// * Conversion may throw.
    pub fn to_property_key(&mut self, v: &Value) -> JsResult<PropertyKey> {
        match v {
            Value::String(s) => Ok(self.key_js(*s)),
            Value::Symbol(s) => Ok(PropertyKey::Atom(*s)),
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Value::Number(n)
                if *n >= 0.0
                    && *n < 4_294_967_295.0
                    && n.fract() == 0.0
                    && n.to_bits() != (-0.0f64).to_bits() =>
            {
                Ok(PropertyKey::Index(*n as u32))
            }
            Value::Object(_) => {
                let p = self.to_primitive(v, Some("string"))?;
                self.to_property_key(&p)
            }
            _ => {
                let s = self.to_string(v)?;
                Ok(self.key_js(s))
            }
        }
    }

    /// `typeof`.
    #[must_use]
    /// `typeof` as a string value (the eight results are interned once).
    pub(crate) fn type_of_string(&mut self, v: &Value) -> JsStr {
        let name = self.type_of(v);
        let i = TYPEOF_NAMES.iter().position(|n| *n == name).unwrap_or(0);
        let atom = self.typeof_atoms[i];
        self.atom_string(atom)
    }

    pub fn type_of(&self, v: &Value) -> &'static str {
        match v {
            Value::Undefined | Value::Empty => "undefined",
            Value::Null => "object",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Symbol(_) => "symbol",
            Value::BigInt(_) => "bigint",
            Value::Object(g) => {
                if self.heap.obj(*g).is_callable() {
                    "function"
                } else {
                    "object"
                }
            }
        }
    }

    /// `IsLooselyEqual`.
    ///
    /// # Errors
    ///
    /// * Conversion methods may throw.
    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    pub fn loose_equals(&mut self, a: &Value, b: &Value) -> JsResult<bool> {
        Ok(match (a, b) {
            (Value::Undefined | Value::Null, Value::Undefined | Value::Null) => true,
            (Value::Undefined | Value::Null, _) | (_, Value::Undefined | Value::Null) => false,
            (Value::Number(_), Value::String(s)) => {
                let n = crate::number::string_to_number(s.units(&self.heap));
                return self.loose_equals(a, &Value::Number(n));
            }
            (Value::String(s), Value::Number(_)) => {
                let n = crate::number::string_to_number(s.units(&self.heap));
                return self.loose_equals(&Value::Number(n), b);
            }
            (Value::BigInt(x), Value::String(s)) | (Value::String(s), Value::BigInt(x)) => {
                string_to_bigint(*s, &self.heap).is_some_and(|y| *x.get(&self.heap) == y)
            }
            (Value::Bool(x), _) => {
                return self.loose_equals(&Value::Number(f64::from(u8::from(*x))), b);
            }
            (_, Value::Bool(y)) => {
                return self.loose_equals(a, &Value::Number(f64::from(u8::from(*y))));
            }
            (
                Value::Object(_),
                Value::Number(_) | Value::String(_) | Value::BigInt(_) | Value::Symbol(_),
            ) => {
                let p = self.to_primitive(a, None)?;
                return self.loose_equals(&p, b);
            }
            (
                Value::Number(_) | Value::String(_) | Value::BigInt(_) | Value::Symbol(_),
                Value::Object(_),
            ) => {
                let p = self.to_primitive(b, None)?;
                return self.loose_equals(a, &p);
            }
            (Value::BigInt(x), Value::Number(n)) | (Value::Number(n), Value::BigInt(x)) => {
                bigint_equals_number(x.get(&self.heap), *n)
            }
            _ => a.strict_equals(b, &self.heap),
        })
    }

    /// `LengthOfArrayLike`.
    ///
    /// # Errors
    ///
    /// * A getter or conversion throws.
    pub fn length_of_array_like(&mut self, g: Gc) -> JsResult<u64> {
        if let ObjectKind::Array { length, .. } = &self.heap.obj(g).kind {
            return Ok(u64::from(*length));
        }
        let v = self.get(g, names::LENGTH.into())?;
        self.to_length(&v)
    }

    /// `CreateListFromArrayLike`.
    ///
    /// # Errors
    ///
    /// * Not an object, or a getter throws.
    pub fn list_from_array_like(&mut self, v: &Value) -> JsResult<Vec<Value>> {
        let Value::Object(g) = v else {
            return self.type_error("CreateListFromArrayLike called on non-object");
        };
        let g = *g;
        let len = self.length_of_array_like(g)?;
        if len > 10_000_000 {
            return self.range_error("too many arguments");
        }
        let count = usize::try_from(len).unwrap_or(0);
        self.check_heap_room(count * size_of::<Value>())?;
        let mut out = Vec::with_capacity(count);
        for i in 0..len {
            self.loop_tick(i)?;
            let k = index_key(i, &mut self.atoms);
            out.push(self.get(g, k)?);
        }
        Ok(out)
    }

    /// `GetMethod`.
    ///
    /// # Errors
    ///
    /// * The property is neither nullish nor callable, or a getter throws.
    pub fn get_method(&mut self, v: &Value, key: PropertyKey) -> JsResult<Option<Value>> {
        let f = self.get_v(v, key)?;
        if f.is_nullish() {
            return Ok(None);
        }
        if !self.is_callable(&f) {
            let n = self.key_name(key);
            return self.type_error(&format!("{n} is not a function"));
        }
        Ok(Some(f))
    }

    /// `Invoke`.
    ///
    /// # Errors
    ///
    /// * The method is missing or throws.
    pub fn invoke(&mut self, v: &Value, key: PropertyKey, args: &[Value]) -> JsResult<Value> {
        let f = self.get_v(v, key)?;
        self.call(&f, v, args)
    }

    /// `OrdinaryHasInstance`.
    ///
    /// # Errors
    ///
    /// * The prototype is not an object, or a trap throws.
    pub fn ordinary_has_instance(&mut self, c: &Value, o: &Value) -> JsResult<bool> {
        if !self.is_callable(c) {
            return Ok(false);
        }
        let Value::Object(cg) = c else {
            return Ok(false);
        };
        if let ObjectKind::Bound(b) = &self.heap.obj(*cg).kind {
            let t = Value::Object(b.target);
            self.check_stack()?;
            return self.instance_of(o, &t);
        }
        let Value::Object(mut og) = o.clone() else {
            return Ok(false);
        };
        let p = self.get(*cg, names::PROTOTYPE.into())?;
        let Value::Object(p) = p else {
            return self.type_error("function has non-object prototype in instanceof check");
        };
        loop {
            match self.get_prototype_of(og)? {
                None => return Ok(false),
                Some(x) if x == p => return Ok(true),
                Some(x) => og = x,
            }
        }
    }

    /// `instanceof` with a bytecode function on the right whose `@@hasInstance` is the
    /// default one and whose `prototype` is a plain data property, read without the generic
    /// lookups: `None` for anything else (a proxy on the left, a lazy `prototype`, an own or
    /// replaced `@@hasInstance`).
    fn plain_instance_of(&self, o: &Value, c: &Value) -> Option<bool> {
        let Value::Object(cg) = c else {
            return None;
        };
        let proto = self.plain_has_instance_prototype(*cg)?;
        let Value::Object(og) = o else {
            return Some(false);
        };
        let mut og = *og;
        loop {
            let ob = self.heap.obj(og);
            if matches!(ob.kind, ObjectKind::Proxy(_)) {
                return None;
            }
            match ob.proto {
                None => return Some(false),
                Some(x) if x == proto => return Some(true),
                Some(x) => og = x,
            }
        }
    }

    /// The `prototype` that `instanceof` compares against for constructor `cg`, when its
    /// `@@hasInstance` is the default one. The checks along the constructor's prototype chain
    /// are cached by the constructor's shape and prototype and the prototype epoch (which
    /// moves when any object used as a prototype changes its layout or prototype), so a hit
    /// only reads the `prototype` slot.
    fn plain_has_instance_prototype(&self, cg: Gc) -> Option<Gc> {
        let co = self.heap.obj(cg);
        if !matches!(co.kind, ObjectKind::Function(_)) {
            return None;
        }
        // Shape 0 never matches: a dictionary-mode constructor is not cached.
        let key = [
            co.shape().map_or(0, |s| s + 1),
            co.proto.map_or(0, |p| p.index() + 1),
            self.shapes.epoch(),
        ];
        let at = cg.index() as usize % self.instanceof_cache.len();
        let [shape, proto, epoch, slot] = self.instanceof_cache[at].get();
        if key[0] != 0 && [shape, proto, epoch] == key {
            return co.data_at(slot)?.as_object();
        }
        // The constructor and the functions it inherits from up to `Function.prototype` (a
        // class hierarchy's constructors) must have no `@@hasInstance` of their own.
        let mut f = co;
        for _ in 0..32 {
            if !matches!(f.kind, ObjectKind::Function(_))
                || f.get_named(&self.shapes, symbols::HAS_INSTANCE).is_some()
            {
                return None;
            }
            match f.proto {
                Some(p) if p == self.intrinsics.function_prototype => break,
                Some(p) => f = self.heap.obj(p),
                None => return None,
            }
        }
        if f.proto != Some(self.intrinsics.function_prototype) {
            return None;
        }
        let fp = self.heap.obj(self.intrinsics.function_prototype);
        let (_, hi) = fp.get_named(&self.shapes, symbols::HAS_INSTANCE)?;
        let Slot::Data(handler) = hi.slot else {
            return None;
        };
        let hg = handler.get().as_object()?;
        if !matches!(&self.heap.obj(hg).kind, ObjectKind::Native(n)
            if matches!(n.imp, crate::object::NativeImpl::Builtin(f)
                if std::ptr::fn_addr_eq(f, crate::builtins::function::HAS_INSTANCE)))
        {
            return None;
        }
        let (slot, pp) = co.get_named(&self.shapes, names::PROTOTYPE)?;
        let Slot::Data(proto_value) = pp.slot else {
            return None;
        };
        // `Function.prototype[@@hasInstance]` is neither writable nor configurable, so the
        // checks above stay true until a layout or prototype changes.
        if key[0] != 0 {
            self.instanceof_cache[at].set([key[0], key[1], key[2], slot]);
        }
        proto_value.get().as_object()
    }

    /// `InstanceofOperator`.
    ///
    /// # Errors
    ///
    /// * The right side is not an object or callable, or a method throws.
    pub fn instance_of(&mut self, o: &Value, c: &Value) -> JsResult<bool> {
        if let Some(r) = self.plain_instance_of(o, c) {
            return Ok(r);
        }
        if !c.is_object() {
            return self.type_error("right-hand side of 'instanceof' is not an object");
        }
        if let Some(h) = self.get_method(c, symbols::HAS_INSTANCE.into())? {
            // The default `Function.prototype[@@hasInstance]` is `OrdinaryHasInstance`.
            if let Value::Object(hg) = &h
                && let ObjectKind::Native(n) = &self.heap.obj(*hg).kind
                && matches!(n.imp, crate::object::NativeImpl::Builtin(f)
                    if std::ptr::fn_addr_eq(f, crate::builtins::function::HAS_INSTANCE))
            {
                return self.ordinary_has_instance(c, o);
            }
            let r = self.call(&h, c, std::slice::from_ref(o))?;
            return Ok(r.truthy(&self.heap));
        }
        if !self.is_callable(c) {
            return self.type_error("right-hand side of 'instanceof' is not callable");
        }
        self.ordinary_has_instance(c, o)
    }

    /// `SpeciesConstructor`.
    ///
    /// # Errors
    ///
    /// * The constructor or species is invalid.
    pub fn species_constructor(&mut self, o: Gc, default: Gc) -> JsResult<Value> {
        let c = self.get(o, names::CONSTRUCTOR.into())?;
        if c.is_undefined() {
            return Ok(Value::Object(default));
        }
        let Value::Object(cg) = c else {
            return self.type_error("constructor is not an object");
        };
        let s = self.get(cg, symbols::SPECIES.into())?;
        if s.is_nullish() {
            return Ok(Value::Object(default));
        }
        if self.is_constructor(&s) {
            return Ok(s);
        }
        self.type_error("species is not a constructor")
    }

    /// `GetPrototypeFromConstructor`.
    ///
    /// # Errors
    ///
    /// * A getter throws.
    pub fn proto_from_ctor(&mut self, new_target: Option<&Value>, default: Gc) -> JsResult<Gc> {
        match new_target {
            Some(Value::Object(nt)) => {
                let p = self.get(*nt, names::PROTOTYPE.into())?;
                if let Value::Object(p) = p {
                    return Ok(p);
                }
                // The default prototype comes from new.target's realm (GetFunctionRealm; a
                // revoked proxy, possibly behind bound functions, has none).
                let realm = self.function_realm(*nt)?;
                Ok(self.counterpart_intrinsic(default, realm))
            }
            _ => Ok(default),
        }
    }

    /// Creates an iterator result object.
    pub fn iter_result(&mut self, value: Value, done: bool) -> Value {
        let o = self.new_object();
        self.define_value(o, names::VALUE.into(), value, WEC);
        self.define_value(o, names::DONE.into(), Value::Bool(done), WEC);
        Value::Object(o)
    }

    /// Throws `TypeError` unless `v` is an object.
    pub(crate) fn require_object(&mut self, v: &Value, what: &str) -> JsResult<Gc> {
        match v {
            Value::Object(g) => Ok(*g),
            _ => self.type_error(&format!("{what} is not an object")),
        }
    }

    /// `ToBigInt`.
    ///
    /// # Errors
    ///
    /// * The value cannot be converted.
    pub fn to_bigint(&mut self, v: &Value) -> JsResult<crate::string::JsBigInt> {
        let p = self.to_primitive(v, Some("number"))?;
        match &p {
            Value::BigInt(b) => Ok(*b),
            Value::Bool(b) => Ok(self.heap.alloc_bigint(BigInt::from_i64(i64::from(*b)))),
            Value::String(s) => match string_to_bigint(*s, &self.heap) {
                Some(b) => Ok(self.heap.alloc_bigint(b)),
                None => self.syntax_error("cannot convert string to BigInt"),
            },
            Value::Number(_) => self.type_error("cannot convert number to BigInt"),
            Value::Symbol(_) => self.type_error("cannot convert symbol to BigInt"),
            _ => self.type_error("cannot convert to BigInt"),
        }
    }
}

/// A proxy target with no own property of the name (see `Runtime::trap_unconstrained`).
const TARGET_ABSENT: u32 = 0;
/// A proxy target with a configurable own property of the name.
const TARGET_CONFIGURABLE: u32 = 1;
/// A proxy target with a non-configurable own property of the name (the trap's result is
/// checked against it).
const TARGET_FIXED: u32 = 2;

/// The entry of (shape, name) in a direct-mapped cache of `len` entries (a power of two):
/// the top bits of the pair multiplied by a Fibonacci-hashing constant.
const fn cache_index(shape: u32, name: Atom, len: usize) -> usize {
    let key = (name.0 as u64) << 32 | shape as u64;
    let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    // The top `log2(len)` bits: below `len`, so the cast keeps them.
    #[allow(clippy::cast_possible_truncation)]
    let at = (h >> (64 - len.trailing_zeros())) as usize;
    at
}

/// An index key for a `u64` index (strings for indices beyond u32 range).
pub fn index_key(i: u64, atoms: &mut crate::atoms::Atoms) -> PropertyKey {
    if i < 4_294_967_295 {
        PropertyKey::Index(u32::try_from(i).unwrap_or(0))
    } else {
        atoms.key_str(&i.to_string())
    }
}

/// Every `typeof` result, in the order of `Runtime::typeof_atoms`.
pub const TYPEOF_NAMES: [&str; 8] = [
    "undefined",
    "object",
    "boolean",
    "number",
    "string",
    "symbol",
    "bigint",
    "function",
];

/// `StringToBigInt` (`None` also for more digits than a `BigInt` holds).
#[must_use]
pub fn string_to_bigint(s: JsStr, heap: &crate::heap::Heap) -> Option<BigInt> {
    let t = crate::number::trim_whitespace(s.units(heap));
    let text = String::from_utf16(t).ok()?;
    if text.is_empty() {
        return Some(BigInt::zero());
    }
    let (radix, digits) = if text.len() > 2 && text.starts_with('0') {
        // `get`: the second character may be multi-byte ("0é").
        match text.get(..2).unwrap_or("") {
            "0x" | "0X" => (16, &text[2..]),
            "0o" | "0O" => (8, &text[2..]),
            "0b" | "0B" => (2, &text[2..]),
            _ => (10, text.as_str()),
        }
    } else {
        (10, text.as_str())
    };
    if radix == 10 {
        let (neg, d) = match digits.as_bytes().first() {
            Some(b'-') => (true, &digits[1..]),
            Some(b'+') => (false, &digits[1..]),
            _ => (false, digits),
        };
        if d.is_empty() || !d.bytes().all(|b| b.is_ascii_digit()) || crate::bigint::too_long(d, 10)
        {
            return None;
        }
        let v = BigInt::parse_digits(d, 10)?;
        return Some(if neg { v.neg() } else { v });
    }
    if crate::bigint::too_long(digits, radix) {
        return None;
    }
    BigInt::parse_digits(digits, radix)
}

fn bigint_equals_number(x: &BigInt, n: f64) -> bool {
    if !n.is_finite() || n.fract() != 0.0 {
        return false;
    }
    *x == BigInt::from_f64(n)
}

const fn complete_descriptor(d: &mut PropDesc) {
    if d.is_accessor() {
        if d.get.is_none() {
            d.get = Some(Value::Undefined);
        }
        if d.set.is_none() {
            d.set = Some(Value::Undefined);
        }
    } else {
        if d.value.is_none() {
            d.value = Some(Value::Undefined);
        }
        if d.writable.is_none() {
            d.writable = Some(false);
        }
    }
    if d.enumerable.is_none() {
        d.enumerable = Some(false);
    }
    if d.configurable.is_none() {
        d.configurable = Some(false);
    }
}

fn is_compatible_descriptor(
    extensible: bool,
    desc: &PropDesc,
    current: Option<&PropDesc>,
    heap: &crate::heap::Heap,
) -> bool {
    validate_only(extensible, desc, current, heap)
}

/// The validation half of `ValidateAndApplyPropertyDescriptor`.
pub(super) fn validate_only(
    extensible: bool,
    desc: &PropDesc,
    current: Option<&PropDesc>,
    heap: &crate::heap::Heap,
) -> bool {
    let Some(cur) = current else {
        return extensible;
    };
    if cur.configurable == Some(false) {
        if desc.configurable == Some(true) {
            return false;
        }
        if let Some(e) = desc.enumerable
            && Some(e) != cur.enumerable
        {
            return false;
        }
        if desc.is_accessor() || desc.is_data() {
            if desc.is_accessor() != cur.is_accessor() {
                return false;
            }
            if cur.is_accessor() {
                if let Some(g) = &desc.get
                    && !g.same_value(cur.get.as_ref().unwrap_or(&Value::Undefined), heap)
                {
                    return false;
                }
                if let Some(s) = &desc.set
                    && !s.same_value(cur.set.as_ref().unwrap_or(&Value::Undefined), heap)
                {
                    return false;
                }
            } else if cur.writable == Some(false) {
                if desc.writable == Some(true) {
                    return false;
                }
                if let Some(v) = &desc.value
                    && !v.same_value(cur.value.as_ref().unwrap_or(&Value::Undefined), heap)
                {
                    return false;
                }
            }
        }
    }
    true
}

impl From<Throw> for crate::runtime::JsError {
    fn from(t: Throw) -> Self {
        match t {
            Throw::Terminate(t) => Self::Terminated(t),
            Throw::Value(v) => Self::Thrown {
                name: String::new(),
                message: String::new(),
                value: v,
            },
        }
    }
}
