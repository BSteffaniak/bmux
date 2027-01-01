//! Lists of host objects that scripts get and do not make (a page's `NodeList` and
//! `HTMLCollection`): objects with an index for each item, which may be live.
//!
//! A live list asks its source for the items when something reads it after its clock went on, so
//! it costs nothing while nobody does, and reads as fast as an array in between.

use std::rc::Rc;

use crate::atoms::names;
use crate::runtime::Runtime;
use crate::runtime::ops::PropDesc;
use crate::shape::{CONFIGURABLE, ENUMERABLE};
use crate::value::{Atom, Gc, PropertyKey, Value};

/// Says how often what a live list shows has changed.
pub type ListClock = Rc<dyn Fn() -> u64>;

/// What [`Runtime::new_list`] makes.
#[derive(Default)]
pub struct NewList {
    /// The prototype, which should have a `length` for scripts that look for one there.
    pub proto: Option<Value>,
    /// The items at first. (Not those of a live list.)
    pub items: Vec<Value>,
    /// A function that returns an array of the items there are now.
    pub source: Option<Value>,
    /// A function that returns what the list has for a name that neither it nor its prototypes
    /// have, or `undefined`.
    pub names: Option<Value>,
    /// The source is asked again when this gives another number; each time, without it.
    pub clock: Option<ListClock>,
}

/// The items of a list.
pub struct ListData {
    pub(crate) items: Vec<Value>,
    pub(crate) source: Option<Gc>,
    pub(crate) names: Option<Gc>,
    clock: Option<ListClock>,
    /// What the clock gave when `items` were asked for.
    seen: Option<u64>,
}

impl std::fmt::Debug for ListData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListData")
            .field("items", &self.items)
            .field("is_live", &self.source.is_some())
            .finish_non_exhaustive()
    }
}

impl ListData {
    /// Whether `items` are those there are now.
    #[inline]
    fn is_fresh(&self) -> bool {
        self.source.is_none()
            || (self.seen.is_some() && self.seen == self.clock.as_ref().map(|clock| clock()))
    }

    /// What it holds apart from its own size.
    pub(crate) const fn heap_bytes(&self) -> usize {
        size_of::<Self>() + self.items.capacity() * size_of::<Value>()
    }
}

impl Runtime {
    /// An object with an index and a `length` for the items, which scripts cannot change.
    ///
    /// # Panics
    ///
    /// Panics if `source` or `names` is no function.
    pub fn new_list(&mut self, list: NewList) -> Value {
        let function = |value: Option<Value>| {
            value.map(|value| {
                assert!(self.is_callable(&value), "a list asks functions");
                value.as_object().expect("functions are objects")
            })
        };
        let (source, names) = (function(list.source), function(list.names));
        let data = ListData {
            items: list.items,
            source,
            names,
            clock: list.clock,
            seen: None,
        };
        let proto = list.proto.as_ref().and_then(Value::as_object);
        let kind = crate::object::ObjectKind::List(Box::new(data));
        Value::Object(self.alloc(crate::object::Object::new(proto, kind)))
    }

    /// Whether [`Runtime::new_list`] made `value`.
    #[must_use]
    pub fn is_list(&self, value: &Value) -> bool {
        value
            .as_object()
            .is_some_and(|g| matches!(self.heap.obj(g).kind, crate::object::ObjectKind::List(_)))
    }

    /// The items of `g` if it is a list and they are those there are now.
    #[inline]
    pub(crate) fn fresh_list(&self, g: Gc) -> Option<&[Value]> {
        match &self.heap.obj(g).kind {
            crate::object::ObjectKind::List(list) if list.is_fresh() => Some(&list.items),
            _ => None,
        }
    }

    /// The items of `g` that there are now, if it is a list. (If its source fails, none.)
    pub(crate) fn list_items(&mut self, g: Gc) -> Option<&[Value]> {
        let crate::object::ObjectKind::List(list) = &self.heap.obj(g).kind else {
            return None;
        };
        if let (false, Some(source)) = (list.is_fresh(), list.source) {
            let seen = list.clock.as_ref().map(|clock| clock());
            let items = self
                .call(&Value::Object(source), &Value::Object(g), &[])
                .ok()
                .and_then(|items| self.plain_items(&items));
            if let crate::object::ObjectKind::List(list) = &mut self.heap.obj_mut(g).kind {
                list.items = items.unwrap_or_default();
                list.seen = seen;
            }
        }
        match &self.heap.obj(g).kind {
            crate::object::ObjectKind::List(list) => Some(&list.items),
            _ => None,
        }
    }

    /// The elements of an array without holes.
    fn plain_items(&self, array: &Value) -> Option<Vec<Value>> {
        let elements = self.heap.obj(array.as_object()?).dense()?;
        Some(elements.iter().map(|value| value.get()).collect())
    }

    /// `[[GetOwnProperty]]` of a list for what is not stored with the object.
    pub(crate) fn list_own_property(&mut self, g: Gc, key: PropertyKey) -> Option<PropDesc> {
        match key {
            PropertyKey::Index(index) => {
                let items = self.list_items(g)?;
                let item = items.get(index as usize)?.clone();
                Some(PropDesc::data(item, ENUMERABLE | CONFIGURABLE))
            }
            PropertyKey::Atom(name) => {
                let item = self.list_named(g, name)?;
                Some(PropDesc::data(item, CONFIGURABLE))
            }
        }
    }

    /// What the list `g` has for a name that is none of its properties.
    fn list_named(&mut self, g: Gc, name: Atom) -> Option<Value> {
        let crate::object::ObjectKind::List(list) = &self.heap.obj(g).kind else {
            return None;
        };
        let names = list.names?;
        if self.atoms.is_symbol(name) {
            return None;
        }
        let object = self.heap.obj(g);
        let key = PropertyKey::Atom(name);
        if object.get_own(&self.shapes, key).is_some() {
            return None;
        }
        if let Some(proto) = object.proto
            && self.has_property(proto, key).unwrap_or(true)
        {
            return None;
        }
        let name = self.key_to_value(key);
        let item = self.call(&Value::Object(names), &Value::Object(g), &[name]);
        item.ok().filter(|item| !item.is_undefined())
    }

    /// The length of `g` if it is a list and `key` asks for it.
    pub(crate) fn list_length(&mut self, g: Gc, key: PropertyKey) -> Option<Value> {
        if key != PropertyKey::Atom(names::LENGTH) {
            return None;
        }
        let items = self.list_items(g)?;
        Some(Value::from(u32::try_from(items.len()).unwrap_or(u32::MAX)))
    }
}
