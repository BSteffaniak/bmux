//! Intrinsic objects of the realm.

use std::collections::BTreeMap;

use crate::heap::Heap;
use crate::object::{Object, ObjectKind};
use crate::value::Gc;

use super::Runtime;

macro_rules! intrinsics {
    ($($field:ident),* $(,)?) => {
        /// Well-known intrinsic objects.
        #[derive(Debug, Clone)]
        #[allow(missing_docs)]
        pub struct Intrinsics {
            $(pub $field: Gc,)*
            /// `(constructor, prototype)` per typed array kind, in [`crate::object::TaKind::ALL`] order.
            pub typed_arrays: [(Gc, Gc); 12],
        }

        impl Default for Intrinsics {
            fn default() -> Self {
                Self { $($field: Gc::new(0),)* typed_arrays: [(Gc::new(0), Gc::new(0)); 12] }
            }
        }

        impl Intrinsics {
            pub(crate) fn mark(&self, heap: &mut Heap) {
                for g in self.all() {
                    heap.mark(g);
                }
            }

            /// Every intrinsic, in declaration order (typed arrays last).
            pub(crate) fn all(&self) -> impl Iterator<Item = Gc> + '_ {
                [$(self.$field,)*]
                    .into_iter()
                    .chain(self.typed_arrays.iter().flat_map(|&pair| <[Gc; 2]>::from(pair)))
            }

            /// The intrinsic at a position of [`Intrinsics::all`].
            pub(crate) fn nth(&self, i: usize) -> Option<Gc> {
                self.all().nth(i)
            }
        }
    };
}

intrinsics! {
    global,
    object_prototype,
    function_prototype,
    object,
    function,
    array,
    array_prototype,
    array_values,
    array_iterator_prototype,
    array_iterator_next,
    iterator_prototype,
    iterator,
    iterator_helper_prototype,
    wrap_for_valid_iterator_prototype,
    intl_collator_prototype,
    intl_fallback_holder,
    intl_date_time_format_prototype,
    intl_list_format_prototype,
    intl_number_format_prototype,
    intl_plural_rules_prototype,
    intl_relative_time_format_prototype,
    intl_segmenter_prototype,
    intl_segments_prototype,
    intl_segment_iterator_prototype,
    async_iterator_prototype,
    async_from_sync_iterator_prototype,
    string,
    string_prototype,
    string_iterator_prototype,
    number,
    number_prototype,
    boolean,
    boolean_prototype,
    symbol,
    symbol_prototype,
    bigint,
    bigint_prototype,
    error,
    error_prototype,
    error_stack_get,
    error_stack_set,
    type_error,
    type_error_prototype,
    range_error,
    range_error_prototype,
    reference_error,
    reference_error_prototype,
    syntax_error,
    syntax_error_prototype,
    eval_error,
    eval_error_prototype,
    uri_error,
    uri_error_prototype,
    aggregate_error,
    aggregate_error_prototype,
    suppressed_error_prototype,
    disposable_stack_prototype,
    async_disposable_stack_prototype,
    map,
    map_prototype,
    map_iterator_prototype,
    set,
    set_prototype,
    set_iterator_prototype,
    weakmap,
    weakmap_prototype,
    weakset,
    weakset_prototype,
    promise,
    promise_prototype,
    generator_function,
    generator_function_prototype,
    generator_prototype,
    async_function,
    async_function_prototype,
    async_generator_function,
    async_generator_function_prototype,
    async_generator_prototype,
    regexp,
    regexp_prototype,
    regexp_string_iterator_prototype,
    date,
    date_prototype,
    proxy,
    eval,
    throw_type_error,
    array_buffer,
    array_buffer_prototype,
    shared_array_buffer,
    shared_array_buffer_prototype,
    data_view,
    data_view_prototype,
    typed_array,
    typed_array_prototype,
    array_species_getter,
}

/// A realm handle: its own intrinsics, global object and global lexical bindings, sharing the
/// runtime's heap and job queue with every other realm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Realm(pub(crate) u32);

impl Realm {
    /// The realm a runtime starts with.
    pub const MAIN: Self = Self(0);

    /// The realm with index `index` (from [`Realm::index`]); entering an index no realm has
    /// does nothing.
    #[must_use]
    pub const fn from_index(index: u32) -> Self {
        Self(index)
    }

    /// The realm's index (0 for [`Realm::MAIN`]), in creation order.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.0
    }
}

/// The realm-scoped state of a realm that is not the current one (the current realm's lives in
/// the [`Runtime`] fields, which `Runtime::switch_realm` swaps).
#[derive(Default)]
pub struct RealmState {
    pub intrinsics: Box<Intrinsics>,
    pub global_lex: super::GlobalLexTable,
    pub global_lex_version: u32,
    pub regexp: Box<crate::builtins::regexp::RegExpRealm>,
    pub compile_hook: Option<super::eval::CompileHook>,
}

impl RealmState {
    /// Marks the realm's intrinsics, the functions its fast paths compare and its global lexical
    /// bindings.
    pub(crate) fn mark(&self, heap: &mut Heap) {
        self.intrinsics.mark(heap);
        self.regexp.mark(heap);
        for b in self.global_lex.values() {
            heap.mark_value(&b.value);
        }
    }
}

/// Marks the state of the realms that are not current, except `unreached`.
pub fn mark_states(
    realms: &[Option<Box<RealmState>>],
    unreached: &BTreeMap<u32, Gc>,
    heap: &mut Heap,
) {
    for (index, r) in (0..).zip(realms) {
        if let Some(r) = r
            && !unreached.contains_key(&index)
        {
            r.mark(heap);
        }
    }
}

impl Runtime {
    /// The current realm.
    #[must_use]
    pub const fn current_realm(&self) -> Realm {
        Realm(self.realm)
    }

    /// Makes `realm` current, swapping the realm-scoped state: a few words, since every call
    /// from one realm into another does it twice.
    #[cold]
    pub(crate) fn switch_realm(&mut self, realm: u32) {
        if realm == self.realm {
            return;
        }
        let Some(mut next) = self.realms.get_mut(realm as usize).and_then(Option::take) else {
            return;
        };
        std::mem::swap(&mut self.intrinsics, &mut next.intrinsics);
        std::mem::swap(&mut self.global_lex, &mut next.global_lex);
        std::mem::swap(&mut self.global_lex_version, &mut next.global_lex_version);
        std::mem::swap(&mut self.compile_hook, &mut next.compile_hook);
        // Compiled patterns are shared by every realm.
        std::mem::swap(&mut self.regexp_fast.realm, &mut next.regexp);
        self.global = self.intrinsics.global;
        let old = self.realm as usize;
        self.realms[old] = Some(next);
        self.realm = realm;
    }

    /// Makes the realm of the top frame current (after the frame stack changed).
    #[inline]
    pub(crate) fn sync_realm(&mut self) {
        if let Some(f) = self.frames.last()
            && f.realm != self.realm
        {
            self.switch_realm(f.realm);
        }
    }

    /// Makes `realm` current and returns the realm that was (the host restores it with
    /// another call). For a host that calls back into the engine from a realm-specific scope,
    /// and keeps both realms alive if they are contexts;
    /// [`Runtime::with_realm`] is the scoped form.
    pub fn enter_realm(&mut self, realm: Realm) -> Realm {
        let previous = Realm(self.realm);
        self.switch_realm(realm.0);
        previous
    }

    /// The realm whose code called the running host function: another realm when the call
    /// crossed realms (HTML's incumbent realm, for `postMessage`'s source), else the current
    /// realm.
    #[must_use]
    pub const fn caller_realm(&self) -> Realm {
        if self.native_caller.0 == self.native_depth {
            Realm(self.native_caller.1)
        } else {
            Realm(self.realm)
        }
    }

    /// Runs `f` with `realm` current, then makes the previous realm current again.
    pub fn with_realm<R>(&mut self, realm: Realm, f: impl FnOnce(&mut Self) -> R) -> R {
        let saved = self.realm;
        if realm.0 == saved {
            return f(self);
        }
        // Neither is garbage meanwhile.
        let entered = self.entered.len();
        self.entered.extend([saved, realm.0]);
        self.switch_realm(realm.0);
        let r = f(self);
        self.switch_realm(saved);
        self.entered.truncate(entered);
        r
    }

    /// Creates a realm with fresh intrinsics and a fresh global object (an iframe's browsing
    /// context, or `$262.createRealm`). The current realm stays current.
    pub fn create_realm(&mut self) -> Realm {
        let version = self.next_global_lex_version();
        let state = Some(Box::new(RealmState {
            global_lex_version: version,
            ..RealmState::default()
        }));
        let id = if let Some(id) = self.free_realms.pop() {
            self.realms[id as usize] = state;
            id
        } else {
            self.realms.push(state);
            u32::try_from(self.realms.len() - 1).unwrap_or(u32::MAX)
        };
        let realm = Realm(id);
        self.with_realm(realm, |rt| {
            let saved = rt.in_native;
            rt.in_native = true;
            init(rt);
            rt.in_native = saved;
        });
        realm
    }

    /// The global object of a realm.
    #[must_use]
    pub fn realm_global(&self, realm: Realm) -> Gc {
        self.realm_intrinsics(realm.0).global
    }

    /// The intrinsics of a realm.
    pub(crate) fn realm_intrinsics(&self, realm: u32) -> &Intrinsics {
        if realm == self.realm {
            return &self.intrinsics;
        }
        self.realms
            .get(realm as usize)
            .and_then(Option::as_deref)
            .map_or(&self.intrinsics, |r| &r.intrinsics)
    }

    /// The intrinsic of `realm` that corresponds to the current realm's intrinsic `g` (or `g`
    /// when it is none).
    pub(crate) fn counterpart_intrinsic(&mut self, g: Gc, realm: u32) -> Gc {
        if realm == self.realm {
            return g;
        }
        let Some(i) = self.intrinsics.all().position(|x| x == g) else {
            return g;
        };
        let unset = Gc::new(0);
        if self.realm_intrinsics(realm).nth(i) == Some(unset) {
            // The intrinsics of globals created on first access exist once they are.
            self.with_realm(Realm(realm), |rt| {
                for class in crate::builtins::disposable::LazyClass::ALL {
                    class.ensure(rt);
                }
                if rt.intrinsics.nth(i) != Some(unset) {
                    return;
                }
                let global = rt.intrinsics.global;
                let key = rt.atoms.key_str("Intl");
                rt.force_lazy_prototype(global, key);
            });
        }
        self.realm_intrinsics(realm)
            .nth(i)
            .filter(|&x| x != unset)
            .unwrap_or(g)
    }

    /// The realm whose global object is `g`.
    #[inline]
    pub(crate) fn realm_of_global(&self, g: Gc) -> Option<u32> {
        if g == self.intrinsics.global {
            return Some(self.realm);
        }
        if self.realms.len() == 1 {
            return None;
        }
        self.realms.iter().enumerate().find_map(|(i, r)| {
            r.as_deref()
                .filter(|r| r.intrinsics.global == g)
                .and_then(|_| u32::try_from(i).ok())
        })
    }

    /// A function object's `[[Realm]]` without unwrapping bound functions or proxies.
    pub(crate) fn own_function_realm(&self, f: Gc) -> Option<u32> {
        match &self.heap.obj(f).kind {
            ObjectKind::Function(c) => Some(c.realm),
            ObjectKind::Native(n) => Some(n.realm),
            _ => None,
        }
    }

    /// `GetFunctionRealm`: the realm of a function, unwrapping bound functions and proxies
    /// (the current realm for other objects).
    ///
    /// # Errors
    ///
    /// * A revoked proxy has no realm (`TypeError`).
    pub(crate) fn function_realm(&mut self, f: Gc) -> crate::JsResult<u32> {
        let mut f = f;
        loop {
            match &self.heap.obj(f).kind {
                ObjectKind::Function(c) => return Ok(c.realm),
                ObjectKind::Native(n) => return Ok(n.realm),
                ObjectKind::Bound(b) => f = b.target,
                ObjectKind::Proxy(p) => match p.target {
                    Some(t) if p.handler.is_some() => f = t,
                    _ => return self.type_error("proxy has been revoked"),
                },
                _ => return Ok(self.realm),
            }
        }
    }

    /// A fresh global lexical version, unique across realms (global inline caches compare it).
    pub(crate) const fn next_global_lex_version(&mut self) -> u32 {
        self.global_lex_counter = self.global_lex_counter.wrapping_add(1);
        self.global_lex_counter
    }
}

/// Room for the engine's own globals.
const GLOBALS: usize = 72;

/// Creates all intrinsics and the global object.
pub fn init(rt: &mut Runtime) {
    // Below are what native functions hold that make a realm on the way.
    let held = rt.scratch.len();
    // The two roots everything else hangs off.
    let op = rt.heap.alloc(Object::new(None, ObjectKind::Ordinary));
    rt.intrinsics.object_prototype = op;
    let fp = rt.heap.alloc_payload(
        Some(op),
        crate::object::NativeFunction {
            imp: crate::object::NativeImpl::Builtin(|_, _, _, _| Ok(crate::Value::Undefined)),
            data: Vec::new(),
            constructor: false,
            realm: rt.realm,
        },
        ObjectKind::Native,
        3,
    );
    rt.intrinsics.function_prototype = fp;
    // A dictionary at once: a host adds more names than an object with shapes can have, and no
    // other object has the same ones to share the shapes with.
    let global = rt.heap.alloc(Object::new_dict(Some(op), GLOBALS));
    rt.intrinsics.global = global;
    rt.global = global;
    crate::builtins::install(rt);
    rt.scratch.truncate(held);
}

#[cfg(test)]
mod tests {
    use crate::{Runtime, RuntimeOptions};

    #[test]
    fn global_objects_are_dictionaries_with_room_from_the_start() {
        let mut rt = Runtime::new(RuntimeOptions::default());
        let other = rt.create_realm();
        for global in [rt.intrinsics.global, rt.realm_global(other)] {
            let crate::object::Props::Dict(dict) = &rt.heap.obj(global).props else {
                panic!("shapes for the names of a global object");
            };
            assert!(dict.capacity() <= super::GLOBALS, "{}", dict.capacity());
        }
    }
}
