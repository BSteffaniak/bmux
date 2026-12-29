//! What an object is, for hosts that show values to people (a console, a debugger, a REPL).
//!
//! [`Runtime::object_view`] reads an object's internal slots without running any script: no
//! getter, proxy trap or patched built-in method sees it.

use crate::host::SettledState;
use crate::object::{IterKind, ObjectKind};
use crate::runtime::Runtime;
use crate::value::{PropertyKey, Value};

/// An object's kind and what its internal slots hold.
#[derive(Debug, Clone)]
pub enum ObjectView {
    /// An ordinary object, or a kind that has nothing more to show.
    Ordinary,
    /// An array.
    Array {
        /// Its length.
        length: u32,
    },
    /// A function.
    Function {
        /// A class constructor.
        class: bool,
        /// A generator function.
        generator: bool,
        /// An async function.
        asynchronous: bool,
        /// Built in or made by the host, rather than from source text.
        native: bool,
    },
    /// An error object.
    Error,
    /// A wrapper object of the primitive.
    Boxed(Value),
    /// A date: its time value (`NaN` when invalid).
    Date(f64),
    /// A regular expression.
    RegExp {
        /// The pattern, as `source` gives it.
        source: String,
        /// The flags.
        flags: String,
    },
    /// A map's entries in order.
    Map(Vec<(Value, Value)>),
    /// A set's values in order.
    Set(Vec<Value>),
    /// A map or set iterator: what it will still produce.
    CollectionIterator {
        /// It iterates a set rather than a map.
        set: bool,
        /// It produces `[key, value]` pairs.
        pairs: bool,
        /// The entries left (key and value; a set's value twice).
        entries: Vec<(Value, Value)>,
    },
    /// A `WeakMap`.
    WeakMap,
    /// A `WeakSet`.
    WeakSet,
    /// A promise.
    Promise(SettledState),
    /// A proxy: its target and handler, `None` once revoked.
    Proxy(Option<(Value, Value)>),
    /// An arguments object.
    Arguments,
    /// A module namespace.
    Namespace,
    /// An `ArrayBuffer` or `SharedArrayBuffer`.
    ArrayBuffer {
        /// A `SharedArrayBuffer`.
        shared: bool,
        /// Its bytes were transferred away.
        detached: bool,
    },
    /// A typed array.
    TypedArray {
        /// Its constructor's name (`"Uint8Array"`).
        name: &'static str,
        /// Its length (0 when out of its buffer's bounds).
        length: usize,
    },
    /// A `DataView`.
    DataView,
}

/// What is there by a name, for hosts that must not run script to know.
#[derive(Debug, Clone)]
pub enum Found {
    /// Nothing, or nothing yet.
    Nothing,
    /// A value.
    Value(Value),
    /// An accessor, with its getter.
    Getter(Option<Value>),
}

impl Runtime {
    /// The own property `name` of `value`, without running script. Of a proxy, nothing is known.
    /// The value is only as rooted as the object holding it.
    pub fn own_property_quietly(&mut self, value: &Value, name: &str) -> Found {
        let Value::Object(g) = value else {
            return Found::Nothing;
        };
        if matches!(self.heap.obj(*g).kind, ObjectKind::Proxy(_)) {
            return Found::Nothing;
        }
        let key = self.key(name);
        match self.ordinary_get_own_property(*g, key) {
            None => Found::Nothing,
            Some(found) => match (found.value, found.get) {
                (Some(Value::Empty), _) => Found::Nothing,
                (Some(value), _) => Found::Value(value),
                (None, get) => Found::Getter(get.filter(|get| matches!(get, Value::Object(_)))),
            },
        }
    }

    /// Where the properties of `value` go on: its prototype, or that of the class of a primitive.
    /// None for a proxy, whose trap would have to say it.
    #[must_use]
    pub fn prototype_quietly(&self, value: &Value) -> Option<Value> {
        match value {
            Value::Object(g) => {
                let object = self.heap.obj(*g);
                let is_proxy = matches!(object.kind, ObjectKind::Proxy(_));
                object.proto.filter(|_| !is_proxy).map(Value::Object)
            }
            Value::Undefined | Value::Null | Value::Empty => None,
            primitive => Some(Value::Object(self.proto_of_primitive(primitive))),
        }
    }

    /// The names of the own properties of `value` in the order they were made, without the numbers
    /// of elements. Of a proxy, none are known.
    #[must_use]
    pub fn own_names(&self, value: &Value) -> Vec<String> {
        let Value::Object(g) = value else {
            return Vec::new();
        };
        let object = self.heap.obj(*g);
        let mut names = Vec::new();
        match &object.kind {
            ObjectKind::Proxy(_) => return names,
            ObjectKind::Namespace(module) => {
                let bindings = module.bindings.iter();
                return bindings
                    .map(|(name, _)| self.key_name((*name).into()))
                    .collect();
            }
            ObjectKind::Array { .. } | ObjectKind::String(_) => names.push("length".to_string()),
            _ => {}
        }
        let all = object.named_keys(&self.shapes).into_iter();
        let all = all.filter(|(name, _)| !self.atoms.is_symbol(*name));
        names.extend(all.map(|(name, _)| self.key_name(name.into())));
        names
    }

    /// The variable `name` that scripts declared with `let`, `const` or `class`, if there is one:
    /// [`Found::Nothing`] when it has no value yet.
    pub fn global_binding_quietly(&mut self, name: &str) -> Option<Found> {
        let PropertyKey::Atom(name) = self.key(name) else {
            return None;
        };
        Some(match &self.global_lex.get(name)?.value {
            Value::Empty => Found::Nothing,
            value => Found::Value(value.clone()),
        })
    }

    /// The names of all those variables.
    #[must_use]
    pub fn global_binding_names(&self) -> Vec<String> {
        let names = self.global_lex.names();
        names.map(|name| self.key_name(name.into())).collect()
    }

    /// Whether `value` inherits from `Error.prototype`, like the instances of old-style error
    /// classes, without running script: a proxy ends the search.
    #[must_use]
    pub fn inherits_from_error(&self, value: &Value) -> bool {
        let Value::Object(g) = value else {
            return false;
        };
        let mut at = self.heap.obj(*g).proto;
        while let Some(holder) = at {
            if holder == self.intrinsics.error_prototype {
                return true;
            }
            at = self.heap.obj(holder).proto;
        }
        false
    }

    /// What kind of object `value` is, as the name of its class; `""` for a primitive. Unlike
    /// [`Self::object_view`], this copies nothing out of it.
    #[must_use]
    pub fn object_type(&self, value: &Value) -> &'static str {
        let Value::Object(g) = value else {
            return "";
        };
        match &self.heap.obj(*g).kind {
            ObjectKind::Array { .. } => "Array",
            ObjectKind::Function(closure) => {
                let code = closure.closure_code();
                let code = code.named();
                match (code.is_async, code.is_generator) {
                    (true, true) => "AsyncGeneratorFunction",
                    (true, false) => "AsyncFunction",
                    (false, true) => "GeneratorFunction",
                    (false, false) => "Function",
                }
            }
            ObjectKind::Native(_) | ObjectKind::Bound(_) => "Function",
            ObjectKind::Error(_) => "Error",
            ObjectKind::Boolean(_) => "Boolean",
            ObjectKind::Number(_) => "Number",
            ObjectKind::String(_) => "String",
            ObjectKind::Symbol(_) => "Symbol",
            ObjectKind::BigInt(_) => "BigInt",
            ObjectKind::Date(_) => "Date",
            ObjectKind::RegExp(_) => "RegExp",
            ObjectKind::Map(_) => "Map",
            ObjectKind::Set(_) => "Set",
            ObjectKind::MapIterator { target, .. } => {
                let set =
                    target.is_some_and(|t| matches!(self.heap.obj(t).kind, ObjectKind::Set(_)));
                if set { "Set Iterator" } else { "Map Iterator" }
            }
            ObjectKind::WeakMap(_) => "WeakMap",
            ObjectKind::WeakSet(_) => "WeakSet",
            ObjectKind::Promise(_) => "Promise",
            ObjectKind::Proxy(_) => "Proxy",
            ObjectKind::Generator(_) => "Generator",
            ObjectKind::Arguments { .. } => "Arguments",
            ObjectKind::Namespace(_) => "Module",
            ObjectKind::ArrayBuffer(b) if b.shared.is_some() => "SharedArrayBuffer",
            ObjectKind::ArrayBuffer(_) => "ArrayBuffer",
            ObjectKind::TypedArray(t) => t.kind.name(),
            ObjectKind::DataView(_) => "DataView",
            _ => "Object",
        }
    }

    /// What object `value` is, without running script; `None` for a primitive. The values in
    /// it are only as rooted as the object holding them.
    #[must_use]
    pub fn object_view(&self, value: &Value) -> Option<ObjectView> {
        let Value::Object(g) = value else {
            return None;
        };
        Some(match &self.heap.obj(*g).kind {
            ObjectKind::Array { length, .. } => ObjectView::Array { length: *length },
            ObjectKind::Function(closure) => {
                let code = closure.closure_code();
                let code = code.named();
                ObjectView::Function {
                    class: closure.is_class_constructor,
                    generator: code.is_generator,
                    asynchronous: code.is_async,
                    native: false,
                }
            }
            ObjectKind::Native(_) | ObjectKind::Bound(_) => ObjectView::Function {
                class: false,
                generator: false,
                asynchronous: false,
                native: true,
            },
            ObjectKind::Error(_) => ObjectView::Error,
            ObjectKind::Boolean(b) => ObjectView::Boxed(Value::Bool(*b)),
            ObjectKind::Number(n) => ObjectView::Boxed(Value::Number(*n)),
            ObjectKind::String(s) => ObjectView::Boxed(Value::String(*s)),
            ObjectKind::Symbol(s) => ObjectView::Boxed(Value::Symbol(*s)),
            ObjectKind::BigInt(b) => ObjectView::Boxed(Value::from(*b)),
            ObjectKind::Date(t) => ObjectView::Date(*t),
            ObjectKind::RegExp(r) => ObjectView::RegExp {
                source: String::from_utf16_lossy(&crate::builtins::regexp::escape_units(
                    r.source.units(&self.heap),
                )),
                flags: self.string_text(r.flags),
            },
            ObjectKind::Map(data) => {
                ObjectView::Map(data.entries.iter().flatten().cloned().collect())
            }
            ObjectKind::Set(data) => ObjectView::Set(
                data.entries
                    .iter()
                    .flatten()
                    .map(|(value, _)| value.clone())
                    .collect(),
            ),
            ObjectKind::MapIterator {
                target,
                index,
                kind,
            } => {
                let mut entries = Vec::new();
                let mut set = false;
                if let Some(target) = target
                    && let kind @ (ObjectKind::Map(data) | ObjectKind::Set(data)) =
                        &self.heap.obj(*target).kind
                {
                    set = matches!(kind, ObjectKind::Set(_));
                    let mut at = *index;
                    while let Some((key, value)) = data.next_from(&mut at) {
                        let value = if set { key } else { value };
                        entries.push((key.clone(), value.clone()));
                    }
                }
                if *kind == IterKind::Values {
                    for (key, value) in &mut entries {
                        *key = value.clone();
                    }
                }
                ObjectView::CollectionIterator {
                    set,
                    pairs: *kind == IterKind::Entries,
                    entries,
                }
            }
            ObjectKind::WeakMap(_) => ObjectView::WeakMap,
            ObjectKind::WeakSet(_) => ObjectView::WeakSet,
            ObjectKind::Promise(_) => ObjectView::Promise(
                self.promise_state_of(value)
                    .unwrap_or(SettledState::Pending),
            ),
            ObjectKind::Proxy(p) => ObjectView::Proxy(
                p.target
                    .zip(p.handler)
                    .map(|(t, h)| (Value::Object(t), Value::Object(h))),
            ),
            ObjectKind::Arguments { .. } => ObjectView::Arguments,
            ObjectKind::Namespace(_) => ObjectView::Namespace,
            ObjectKind::ArrayBuffer(b) => ObjectView::ArrayBuffer {
                shared: b.shared.is_some(),
                detached: b.detached,
            },
            ObjectKind::TypedArray(t) => ObjectView::TypedArray {
                name: t.kind.name(),
                length: self.ta_length(*g).unwrap_or(0),
            },
            ObjectKind::DataView(_) => ObjectView::DataView,
            _ => ObjectView::Ordinary,
        })
    }
}
