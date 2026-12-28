//! Why an object did not take, lose or define a property, in the words of Node and browsers.
//!
//! The object is asked again for the message once the attempt has failed, in ways that no script
//! notices: getters and proxies are not called. So nothing is paid for it before.

use crate::atoms::{names, symbols};
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::runtime::ops::PropDesc;
use crate::value::{Gc, JsResult, PropertyKey, Value};

/// How far prototypes are asked.
const MOST_PROTOTYPES: usize = 10_000;

/// What a chain of prototypes has for a name.
enum Found {
    Property(PropDesc),
    /// A proxy with a function for what was tried, which refused it.
    Trap,
    Nothing,
}

impl Runtime {
    /// The error of an assignment to the property `key` of `base` that failed.
    #[cold]
    pub(crate) fn refuse_set<T>(&mut self, base: &Value, key: PropertyKey) -> JsResult<T> {
        let name = self.key_name(key);
        let (start, is_primitive) = match base {
            Value::Object(g) => (*g, false),
            _ => (self.proto_of_primitive(base), true),
        };
        let found = match base {
            Value::String(text) => {
                let is_own = match key {
                    PropertyKey::Index(i) => (i as usize) < text.len(&self.heap),
                    PropertyKey::Atom(atom) => atom == names::LENGTH,
                };
                if is_own {
                    let text = text.to_rust_string(&self.heap);
                    return self.type_error(&format!(
                        "Cannot assign to read only property '{name}' of string '{text}'"
                    ));
                }
                self.find(start, key, Some("set"))
            }
            _ => self.find(start, key, Some("set")),
        };
        let is_open = !is_primitive && self.heap.obj(self.behind(start)).extensible();
        let message = match found {
            Found::Trap => format!("'set' on proxy: trap returned falsish for property '{name}'"),
            Found::Property(p) if p.is_accessor() => {
                let object = self.object_text(base);
                format!("Cannot set property {name} of {object} which has only a getter")
            }
            Found::Property(p) if p.writable == Some(false) || is_open => {
                let kind = if self.is_callable(base) {
                    "function"
                } else {
                    "object"
                };
                let object = self.object_text(base);
                format!("Cannot assign to read only property '{name}' of {kind} '{object}'")
            }
            _ if is_primitive => {
                let kind = self.type_of(base);
                let text = match base {
                    Value::Symbol(symbol) => self.atoms.debug_name(*symbol),
                    _ => self.to_string(base)?.to_rust_string(&self.heap),
                };
                format!("Cannot create property '{name}' on {kind} '{text}'")
            }
            _ => format!("Cannot add property {name}, object is not extensible"),
        };
        self.type_error(&message)
    }

    /// The error of a property `key` that `g` did not let go.
    #[cold]
    pub(crate) fn refuse_delete<T>(&mut self, g: Gc, key: PropertyKey) -> JsResult<T> {
        let name = self.key_name(key);
        if self.has_trap(g, "deleteProperty") {
            return self.type_error(&format!(
                "'deleteProperty' on proxy: trap returned falsish for property '{name}'"
            ));
        }
        let object = self.object_text(&Value::Object(g));
        self.type_error(&format!("Cannot delete property '{name}' of {object}"))
    }

    /// The error of a property `key` that could not be defined on `g`.
    #[cold]
    pub(crate) fn refuse_define<T>(&mut self, g: Gc, key: PropertyKey) -> JsResult<T> {
        let name = self.key_name(key);
        if self.has_trap(g, "defineProperty") {
            return self.type_error(&format!(
                "'defineProperty' on proxy: trap returned falsish for property '{name}'"
            ));
        }
        let own = self.behind(g);
        let message = if self.ordinary_get_own_property(own, key).is_some() {
            format!("Cannot redefine property: {name}")
        } else {
            format!("Cannot define property {name}, object is not extensible")
        };
        self.type_error(&message)
    }

    /// What `g` and its prototypes have for `key`, or that one of them is a proxy which has a
    /// function `trap`. Without a `trap`, there is nothing to find behind a proxy.
    fn find(&mut self, g: Gc, key: PropertyKey, trap: Option<&str>) -> Found {
        let mut next = Some(g);
        // With proxies among them, prototypes can go round in circles.
        for _ in 0..MOST_PROTOTYPES {
            let Some(g) = next else {
                break;
            };
            let is_proxy = matches!(self.heap.obj(g).kind, ObjectKind::Proxy(_));
            let g = match trap {
                Some(trap) if self.has_trap(g, trap) => return Found::Trap,
                None if is_proxy => break,
                _ => self.behind(g),
            };
            if let Some(property) = self.ordinary_get_own_property(g, key) {
                return Found::Property(property);
            }
            next = self.heap.obj(g).proto;
        }
        Found::Nothing
    }

    /// Whether `g` is a proxy with a function `name`.
    fn has_trap(&mut self, g: Gc, name: &str) -> bool {
        let ObjectKind::Proxy(proxy) = &self.heap.obj(g).kind else {
            return false;
        };
        let Some(handler) = proxy.handler else {
            return false;
        };
        let key = self.key(name);
        self.quiet_value(handler, key)
            .is_some_and(|trap| self.is_callable(&trap))
    }

    /// The object that a proxy stands for, or `g` itself. (Each was there before the proxy, so
    /// this ends.)
    fn behind(&self, mut g: Gc) -> Gc {
        while let ObjectKind::Proxy(proxy) = &self.heap.obj(g).kind
            && let Some(target) = proxy.target
        {
            g = target;
        }
        g
    }

    /// The value of a property of `g` or a prototype, if no function gives it.
    fn quiet_value(&mut self, g: Gc, key: PropertyKey) -> Option<Value> {
        match self.find(g, key, None) {
            Found::Property(property) => property.value,
            Found::Trap | Found::Nothing => None,
        }
    }

    fn quiet_text(&mut self, g: Gc, key: PropertyKey) -> Option<String> {
        match self.quiet_value(g, key)? {
            Value::String(text) => Some(text.to_rust_string(&self.heap)),
            _ => None,
        }
    }

    /// `value` in a message: the text of a function or error, `#<Name>` with the name of its
    /// class, or `[object Name]` for what has a `toString` of its own.
    fn object_text(&mut self, value: &Value) -> String {
        let g = match value {
            Value::Object(g) => self.behind(*g),
            Value::String(_) => return "[object String]".to_string(),
            Value::Number(_) => return "[object Number]".to_string(),
            Value::Bool(_) => return "[object Boolean]".to_string(),
            _ => return "[object Object]".to_string(),
        };
        let tag = match &self.heap.obj(g).kind {
            ObjectKind::Function(closure) => {
                let (from, to) = closure.code().span;
                let source = closure.code().source();
                let text = source.and_then(|source| source.get(from as usize..to as usize));
                return text.map_or_else(|| native_text(""), ToString::to_string);
            }
            ObjectKind::Native(_) => {
                let name = self.quiet_text(g, names::NAME.into());
                return native_text(&name.unwrap_or_default());
            }
            ObjectKind::Bound(_) => return native_text(""),
            ObjectKind::Error(_) => return self.quiet_error(g),
            ObjectKind::Array { .. } => "Array",
            ObjectKind::Boolean(_) => "Boolean",
            ObjectKind::Number(_) => "Number",
            ObjectKind::String(_) => "String",
            ObjectKind::Date(_) => "Date",
            ObjectKind::RegExp(_) => "RegExp",
            _ => "Object",
        };
        let usual = self.intrinsics.object_prototype;
        let usual = self.quiet_value(usual, names::TO_STRING.into());
        let own = self.quiet_value(g, names::TO_STRING.into());
        if let (Some(Value::Object(usual)), Some(Value::Object(own))) = (usual, own)
            && usual == own
            && let Some(Value::Object(class)) = self.quiet_value(g, names::CONSTRUCTOR.into())
            && self.heap.obj(class).is_callable()
            && let Some(name) = self.quiet_text(class, names::NAME.into())
            && !name.is_empty()
        {
            return format!("#<{name}>");
        }
        let own = self.quiet_text(g, symbols::TO_STRING_TAG.into());
        format!("[object {}]", own.as_deref().unwrap_or(tag))
    }

    /// `Error.prototype.toString` of `g`.
    fn quiet_error(&mut self, g: Gc) -> String {
        let name = match self.find(g, names::NAME.into(), None) {
            Found::Nothing => "Error".to_string(),
            _ => self.quiet_text(g, names::NAME.into()).unwrap_or_default(),
        };
        let message = self.quiet_text(g, names::MESSAGE.into());
        let message = message.unwrap_or_default();
        match (name.is_empty(), message.is_empty()) {
            (true, _) => message,
            (_, true) => name,
            _ => format!("{name}: {message}"),
        }
    }
}

fn native_text(name: &str) -> String {
    format!("function {name}() {{ [native code] }}")
}
