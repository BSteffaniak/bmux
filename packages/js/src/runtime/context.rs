//! Contexts, as Node's `vm` makes them: realms whose global object shows an object of another
//! realm, the sandbox.
//!
//! The global object ([`ObjectKind::Context`]) keeps the realm's own globals in its own storage.
//! What the sandbox has comes first, wherever on its prototype chain. A script that sets a global
//! sets it at both, so it stays when the sandbox loses it; one that declares a variable makes it
//! in the realm only. (Elements are only the sandbox's.) So a lookup asks two objects, which the
//! inline caches of globals avoid: [`IcKind::Sandbox`] and [`IcKind::Context`].
//!
//! Unlike other realms, contexts are garbage at some time, and another takes the index of one
//! that was. These things name a realm by its index, and keep the context or are gone with it:
//!
//! * In the heap, where a major collection looks for them once all else is marked
//!   ([`RealmUse`]): functions of scripts and built-in ones, the frames of suspended generators
//!   and async functions, and slots whose function was not made yet. Queued jobs, reactions of
//!   promises, timers and other callbacks of the host all have a function or such a frame, and
//!   the frames that an error has captured name none.
//! * On the way: the frames that run and their callers, and the realms that host code entered
//!   with [`Runtime::with_realm`]. (A built-in function that runs is in the heap.)
//! * In tables of the runtime: a context with modules that were loaded is never freed. Its state
//!   (with the compile hook), its host data, its template objects, the entries for functions that
//!   were not made yet and the modules that the host gave it go with it.
//! * In the caches of code: a [`FunctionCode`] runs in one realm only, with the functions in it
//!   ([`FunctionCode::check_realm`] asserts that). A script that runs in several realms is a new
//!   instance in each run, as every way to run its text or its bytes makes one; what the runs
//!   share, the compiled [`Code`](crate::bytecode::Code), names no realm. The caches need that:
//!   one of a `let` of the global scope is just its place in the realm's table.
//! * The sandbox, with which the host finds the context ([`Runtime::context_of`]).

use std::collections::{BTreeMap, BTreeSet};

use crate::atoms::names;
use crate::bytecode::{FunctionCode, GlobalIc, IcKind};
use crate::heap::RealmUse;
use crate::object::{ObjectKind, Slot};
use crate::shape::{ACCESSOR, WEC};
use crate::value::{Atom, Gc, JsResult, PropertyKey, Val, Value};

use super::Runtime;
use super::interp::{has_own_length, ic_kind_ok};
use super::ops::{PropDesc, validate_only};
use super::realm::Realm;

/// The most proxies a look at a sandbox goes through.
const MAX_PROXIES: usize = 10_000;

impl Runtime {
    /// Creates a realm whose global object shows `sandbox`: scripts read its properties as
    /// globals, and the globals they set become its properties. `None` if it is no object. The
    /// current realm stays current. The context lives as long as anything uses it: the sandbox,
    /// or a function made in it.
    pub fn create_context(&mut self, sandbox: &Value) -> Option<Realm> {
        let rooted = self.scratch.len();
        self.scratch.push(Value::Object(sandbox.as_object()?));
        let realm = self.create_realm();
        self.show_in_realm(realm, sandbox);
        // From here on its realm holds it.
        self.scratch.truncate(rooted);
        Some(realm)
    }

    /// Makes `realm`, which no script ran in yet, the context of `sandbox`, if that is an object:
    /// see [`Runtime::create_context`]. What is defined in the realm before is only seen where the
    /// sandbox has nothing of that name, like the globals of the language.
    pub fn show_in_realm(&mut self, realm: Realm, sandbox: &Value) {
        let Some(sandbox) = sandbox.as_object() else {
            return;
        };
        let global = self.realm_global(realm);
        self.heap
            .obj_mut_storing(global, &Val::object(sandbox))
            .kind = ObjectKind::Context(sandbox);
        // As with a prototype, a new name on it starts an epoch, which the caches of the names
        // it does not have compare.
        self.heap.mark_proto(sandbox);
        self.contexts.insert(sandbox, realm.index());
    }

    /// The context that shows `sandbox`.
    #[must_use]
    pub fn context_of(&self, sandbox: &Value) -> Option<Realm> {
        let sandbox = sandbox.as_object()?;
        self.contexts.get(&sandbox).copied().map(Realm::from_index)
    }

    /// The contexts, with their sandboxes, that are garbage unless a collection finds something
    /// that needs them (see the list above).
    pub(super) fn contexts_not_running(&self) -> BTreeMap<u32, Gc> {
        let mut contexts: BTreeMap<_, _> = self.contexts.iter().map(|(g, r)| (*r, *g)).collect();
        if contexts.is_empty() {
            return contexts;
        }
        let running = [self.realm, self.run_caller_realm, self.native_caller.1];
        let frames = self.frames.iter().map(|frame| frame.realm);
        let entered = self.entered.iter().copied();
        for realm in frames
            .chain(running)
            .chain(entered)
            .chain(self.realms_of_modules())
        {
            contexts.remove(&realm);
        }
        contexts
    }

    /// Ends the marking of a collection: contexts of `unreached` that something needs are roots,
    /// and leave it.
    pub(super) fn finish_collection(&mut self, unreached: &mut BTreeMap<u32, Gc>) -> usize {
        let Self {
            heap,
            realms,
            template_cache,
            lazy_builtins,
            lazy_accessors,
            modules,
            ..
        } = self;
        heap.finish_collection(&mut |heap, found| {
            if unreached.is_empty() {
                return false;
            }
            let mut needed: BTreeSet<u32> = unreached
                .iter()
                .filter(|(_, sandbox)| heap.is_marked(**sandbox))
                .map(|(realm, _)| *realm)
                .collect();
            if needed.len() < unreached.len() {
                heap.for_each_realm_use(found, |realm| {
                    needed.extend(match realm {
                        RealmUse::Index(realm) => Some(realm),
                        RealmUse::Builtin(index) => lazy_builtins.get(index).map(|e| e.realm),
                        RealmUse::Accessor(index) => lazy_accessors.get(index).map(|e| e.realm),
                    });
                });
            }
            let before = unreached.len();
            for realm in needed {
                if unreached.remove(&realm).is_none() {
                    continue;
                }
                if let Some(Some(state)) = realms.get(realm as usize) {
                    state.mark(heap);
                }
                modules.mark_realm(realm, heap);
                for template in template_cache.values() {
                    if template.realm == realm {
                        heap.mark(template.object);
                    }
                }
            }
            unreached.len() < before
        })
    }

    /// Forgets a context that nothing needs any more.
    pub(super) fn free_context(&mut self, realm: u32) {
        self.contexts.retain(|_, r| *r != realm);
        self.realms[realm as usize] = None;
        if let Some(data) = self.realm_host_data.get_mut(realm as usize) {
            *data = None;
        }
        self.template_cache.retain(|_, t| t.realm != realm);
        self.lazy_builtins.free(|entry| entry.realm == realm);
        self.lazy_accessors.free(|entry| entry.realm == realm);
        self.modules.free_realm(realm);
        self.free_realms.push(realm);
    }

    /// The object that `g` shows if it is the global object of a context.
    #[inline]
    pub(super) fn sandbox_of(&self, g: Gc) -> Option<Gc> {
        match self.heap.obj(g).kind {
            ObjectKind::Context(sandbox) => Some(sandbox),
            _ => None,
        }
    }

    /// Where a script finds `key` that the sandbox has: the sandbox or an object on its prototype
    /// chain. A proxy has everything if it has a `get` trap, and otherwise what its target has.
    pub(super) fn find_in_sandbox(
        &mut self,
        sandbox: Gc,
        key: PropertyKey,
    ) -> JsResult<Option<Gc>> {
        let rooted = self.scratch.len();
        let found = self.walk_sandbox(sandbox, key);
        self.scratch.truncate(rooted);
        found
    }

    /// The walk of [`Runtime::find_in_sandbox`], which leaves what it stands on in `scratch`:
    /// getters of handlers may take it from the chain.
    fn walk_sandbox(&mut self, sandbox: Gc, key: PropertyKey) -> JsResult<Option<Gc>> {
        let mut at = sandbox;
        let mut proxies = 0;
        loop {
            if let Some((target, handler)) = self.proxy_parts(at)? {
                // A proxy may be on the chain of its own target, and handlers may change the
                // chain while it is walked. `[[Get]]` ends by the stack there.
                proxies += 1;
                if proxies > MAX_PROXIES {
                    return self.range_error(crate::stack::TOO_DEEP);
                }
                self.scratch.push(Value::Object(target));
                self.native_loop_check(1)?;
                if self.trap(handler, names::GET)?.is_some() {
                    return Ok(Some(at));
                }
                at = target;
                continue;
            }
            // With its own global object on its chain there is nothing more to find: who asks
            // here asks the global object next.
            if self.sandbox_of(at) == Some(sandbox) {
                return Ok(None);
            }
            // (Of another context's global object, only what it has itself.)
            let found = if self.sandbox_of(at).is_some() {
                self.ordinary_get_own_property(at, key).is_some()
            } else {
                self.has_own_property(at, key)?
            };
            if found {
                return Ok(Some(at));
            }
            match self.heap.obj(at).proto {
                Some(proto) => at = proto,
                None => return Ok(None),
            }
        }
    }

    /// `[[Get]]` of what [`Runtime::find_in_sandbox`] found. Who asks for the sandbox itself gets
    /// `global`, which shows it.
    pub(super) fn get_from_sandbox(
        &mut self,
        (global, sandbox): (Gc, Gc),
        holder: Gc,
        key: PropertyKey,
    ) -> JsResult<Value> {
        let receiver = Value::Object(sandbox);
        let v = if self.sandbox_of(holder).is_some() {
            let own = self.ordinary_get_own_property(holder, key);
            match own.map(|p| (p.value, p.get)) {
                Some((None, Some(getter))) if !getter.is_undefined() => {
                    self.call(&getter, &receiver, &[])?
                }
                Some((value, _)) => value.unwrap_or_default(),
                None => Value::Undefined,
            }
        } else {
            self.get_with_receiver(holder, key, &receiver)?
        };
        Ok(match v {
            Value::Object(g) if g == sandbox => Value::Object(global),
            v => v,
        })
    }

    /// Whether the global object has `name`, for a script that uses it as a variable.
    pub(super) fn has_global(&mut self, name: Atom) -> JsResult<bool> {
        let global = self.global;
        if let Some(sandbox) = self.sandbox_of(global)
            && self.find_in_sandbox(sandbox, name.into())?.is_some()
        {
            return Ok(true);
        }
        self.has_property(global, name.into())
    }

    /// Makes `name` a global with `attrs`, and the value `undefined`, for a declaration.
    pub(super) fn declare_global(&mut self, name: Atom, attrs: u8) -> JsResult<()> {
        let global = self.global;
        if self.sandbox_of(global).is_none() {
            let desc = PropDesc::data(Value::Undefined, attrs);
            return self.define_property_or_throw(global, name.into(), desc);
        }
        // Only a value makes it a property of the sandbox.
        self.define_value(global, name.into(), Value::Undefined, attrs);
        Ok(())
    }

    /// The value of the global `name` that the sandbox has, or the realm as a plain value; `None`
    /// leaves the rest to `[[Get]]`.
    pub(super) fn context_binding(
        &mut self,
        sandbox: Gc,
        name: Atom,
        ic: u32,
        code: &FunctionCode,
    ) -> JsResult<Option<Value>> {
        let global = self.global;
        let found = self.find_in_sandbox(sandbox, name.into())?;
        let (at, kind) = match found {
            Some(holder) if holder != sandbox => {
                return self
                    .get_from_sandbox((global, sandbox), holder, name.into())
                    .map(Some);
            }
            Some(_) => (sandbox, IcKind::Sandbox),
            None => (global, IcKind::Context),
        };
        let o = self.heap.obj(at);
        let plain = o.get_named(&self.shapes, name).and_then(|(slot, p)| {
            let Slot::Data(v) = p.slot else { return None };
            Some((slot, o.shape().map_or(0, |s| s + 1), v))
        });
        if ic != u32::MAX
            && let Some((slot, shape, _)) = plain
            && self.sandbox_may_be_cached(sandbox, name, kind)
        {
            let shape = match kind {
                IcKind::Sandbox => shape,
                _ => self.shapes.epoch(),
            };
            let epoch = self.global_lex_version;
            code.feedback.set_global(
                ic,
                GlobalIc {
                    kind,
                    shape,
                    slot,
                    epoch,
                },
            );
        }
        if kind == IcKind::Sandbox {
            return self
                .get_from_sandbox((global, sandbox), sandbox, name.into())
                .map(Some);
        }
        Ok(plain.map(|(_, _, v)| v.into_value()))
    }

    /// Whether the storage of the sandbox answers for `name` (and for a name that it does not
    /// have, that of its prototypes).
    fn sandbox_may_be_cached(&self, sandbox: Gc, name: Atom, kind: IcKind) -> bool {
        let mut next = Some(sandbox);
        while let Some(at) = next {
            let o = self.heap.obj(at);
            if !ic_kind_ok(&o.kind) || has_own_length(&o.kind, name) {
                return false;
            }
            next = o.proto.filter(|_| kind == IcKind::Context);
        }
        true
    }

    /// The value of a global that an inline cache of a context holds (see
    /// [`Runtime::context_binding`]), recorded in the present version of its lexical names.
    pub(super) fn context_ic_get(&self, e: GlobalIc, name: Atom) -> Option<Val> {
        let global = self.heap.obj(self.global);
        if e.kind == IcKind::Context {
            // The sandbox has no such name since.
            return global
                .dict_data_at(e.slot, name)
                .filter(|_| e.shape == self.shapes.epoch());
        }
        let ObjectKind::Context(sandbox) = global.kind else {
            return None;
        };
        let o = self.heap.obj(sandbox);
        let v = match o.shape() {
            Some(shape) if shape + 1 == e.shape => o.data_at(e.slot),
            Some(_) => None,
            None => o.dict_data_at(e.slot, name),
        };
        v.filter(|v| v.as_object() != Some(sandbox))
    }

    /// `[[Set]]` on the global object of a context.
    pub(super) fn context_set(
        &mut self,
        (global, sandbox): (Gc, Gc),
        key: PropertyKey,
        v: Value,
    ) -> JsResult<bool> {
        if matches!(key, PropertyKey::Index(_)) {
            return self.set(sandbox, key, v, &Value::Object(sandbox));
        }
        let own = self.ordinary_get_own_property(global, key);
        if own.as_ref().is_some_and(|p| p.writable == Some(false)) {
            return Ok(false);
        }
        let holder = self.find_in_sandbox(sandbox, key)?;
        if holder.is_none() {
            if let Some(p) = own.as_ref().filter(|p| p.is_accessor()) {
                let Some(setter) = p.set.clone().filter(|f| !f.is_undefined()) else {
                    return Ok(false);
                };
                self.call(&setter, &Value::Object(global), &[v])?;
                return Ok(true);
            }
            if own.is_none() && self.key_is_symbol(key) {
                self.define_value(global, key, v, WEC);
                return Ok(true);
            }
        }
        let has_setter = holder.is_some_and(|holder| {
            let p = self.heap.obj(holder).get_own(&self.shapes, key);
            p.is_some_and(|p| p.attrs & ACCESSOR != 0)
        });
        let done = self.set(sandbox, key, v.clone(), &Value::Object(sandbox))?;
        if has_setter || !done && holder.is_some() {
            return Ok(done);
        }
        // What ran meanwhile may have changed it.
        let own = self.heap.obj(global).get_own(&self.shapes, key);
        let attrs = own.map_or(WEC, |p| p.attrs & !ACCESSOR);
        self.define_value(global, key, v, attrs);
        Ok(true)
    }

    /// `[[DefineOwnProperty]]` on the global object of a context.
    pub(super) fn context_define(
        &mut self,
        (global, sandbox): (Gc, Gc),
        key: PropertyKey,
        desc: PropDesc,
    ) -> JsResult<bool> {
        if matches!(key, PropertyKey::Index(_)) {
            return self.define_own_property(sandbox, key, desc);
        }
        let own = self.ordinary_get_own_property(global, key);
        // `undefined` and the like. (What scripts declare cannot be deleted either, but the sandbox
        // may take another property of that name.)
        let is_final = |p: &PropDesc| p.writable == Some(false) && p.configurable == Some(false);
        let refused = own.as_ref().is_some_and(is_final)
            && !validate_only(true, &desc, own.as_ref(), &self.heap);
        if refused || !self.define_own_property(sandbox, key, desc)? {
            return Ok(false);
        }
        if let Some(whole) = self.get_own_property(sandbox, key)? {
            self.ordinary_define(global, key, whole);
        }
        Ok(true)
    }

    /// `[[OwnPropertyKeys]]` of the global object of a context: the realm's, then the sandbox's.
    pub(super) fn context_keys(
        &mut self,
        (global, sandbox): (Gc, Gc),
    ) -> JsResult<Vec<PropertyKey>> {
        let mut keys = self.ordinary_own_keys(global);
        let known: std::collections::BTreeSet<_> = keys.iter().copied().collect();
        let more = self.own_property_keys(sandbox)?;
        keys.extend(more.into_iter().filter(|key| !known.contains(key)));
        keys.sort_by_key(|&key| match key {
            PropertyKey::Index(i) => (0, i),
            PropertyKey::Atom(a) => (1 + u8::from(self.atoms.is_symbol(a)), 0),
        });
        Ok(keys)
    }
}
