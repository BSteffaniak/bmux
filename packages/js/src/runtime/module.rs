//! ES module loading, linking and evaluation.

mod given;

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

pub use given::{GivenModule, GivenState, Request};

use super::ops::PropDesc;
use super::{Frame, JsError, Ret, Runtime};
use crate::atoms::symbols;
use crate::bytecode::{FunctionCode, Placement};
use crate::compiler::Compiler;
use crate::heap::{Env, EnvSlots, Heap};
use crate::module::{
    Attributes, Loader, ModuleFailure, ModuleHooks, ModuleInfo, NamespaceData, NsBinding, RunNow,
};
use crate::object::{NativeImpl, Object, ObjectKind, PromiseState};
use crate::parser::{ParseOptions, parse};
use crate::value::{Atom, Gc, JsResult, PropertyKey, Throw, Val, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    /// What it imports is still being looked for.
    Loading,
    Unlinked,
    Linked,
    Evaluating,
    EvaluatingAsync,
    Evaluated,
}

#[derive(Debug, Clone)]
enum ImportBinding {
    Unresolved,
    Slot(Gc, u32),
    Value(Value),
}

impl Status {
    /// Its evaluation began, which happens once.
    const fn has_begun(self) -> bool {
        matches!(
            self,
            Self::Evaluating | Self::EvaluatingAsync | Self::Evaluated
        )
    }
}

/// One module.
pub struct ModuleRecord {
    realm: u32,
    /// The host gave it ([`given`]).
    is_given: bool,
    /// What runs in place of the code of a synthetic module.
    steps: Option<Value>,
    name: Rc<str>,
    pub(crate) code: Rc<FunctionCode>,
    pub(crate) info: ModuleInfo,
    requested: Vec<usize>,
    env: Option<Gc>,
    namespace: Option<Gc>,
    meta: Option<Gc>,
    status: Status,
    imports: Vec<ImportBinding>,
    /// `[[EvaluationError]]`.
    error: Option<Value>,
    /// `[[DFSIndex]]` and `[[DFSAncestorIndex]]`.
    dfs_index: usize,
    dfs_ancestor: usize,
    /// `[[CycleRoot]]`.
    cycle_root: usize,
    /// `[[AsyncEvaluationOrder]]` while it is an integer (`None` for unset or done).
    async_order: Option<u64>,
    /// `[[TopLevelCapability]]`'s promise.
    top_level: Option<Gc>,
    /// `[[AsyncParentModules]]`.
    async_parents: Vec<usize>,
    /// `[[PendingAsyncDependencies]]`.
    pending_deps: usize,
}

impl ModuleRecord {
    const fn new(
        realm: u32,
        index: usize,
        name: Rc<str>,
        code: Rc<FunctionCode>,
        info: ModuleInfo,
    ) -> Self {
        Self {
            realm,
            is_given: false,
            steps: None,
            name,
            code,
            info,
            requested: Vec::new(),
            env: None,
            namespace: None,
            meta: None,
            status: Status::Loading,
            imports: Vec::new(),
            error: None,
            dfs_index: 0,
            dfs_ancestor: 0,
            cycle_root: index,
            async_order: None,
            top_level: None,
            async_parents: Vec::new(),
            pending_deps: 0,
        }
    }

    fn mark(&self, heap: &mut Heap) {
        for g in [self.env, self.namespace, self.meta, self.top_level]
            .into_iter()
            .flatten()
        {
            heap.mark(g);
        }
        for v in [&self.error, &self.steps].into_iter().flatten() {
            heap.mark_value(v);
        }
        for b in &self.imports {
            match b {
                ImportBinding::Slot(g, _) => heap.mark(*g),
                ImportBinding::Value(v) => heap.mark_value(v),
                ImportBinding::Unresolved => {}
            }
        }
    }
}

/// Answers `import()` in the place of whoever loads modules (see [`Runtime::set_import_hook`]).
///
/// It gets `(runtime, specifier, attributes, referrer)`, and gives nothing if it does not know the
/// referrer. What it gives otherwise becomes the import's value.
pub type ImportHook =
    Rc<dyn Fn(&mut Runtime, &str, &[(Rc<str>, Rc<str>)], &str) -> JsResult<Option<Value>>>;

/// Adds the host's properties to a module's `import.meta`: `(runtime, meta object, module name)`
/// (see [`Runtime::set_import_meta_hook`]).
pub type ImportMetaHook = Rc<dyn Fn(&mut Runtime, Gc, &str) -> JsResult<()>>;

/// Loaded module records.
#[derive(Default)]
pub struct Modules {
    pub(crate) records: Vec<ModuleRecord>,
    /// Each realm has its own module map (an iframe imports its own instances).
    by_name: BTreeMap<(u32, String), usize>,
    /// The jobs of `import()`s that wait for their modules, each with its async context.
    waiting: Vec<(Value, Option<Gc>)>,
    /// The next `[[AsyncEvaluationOrder]]`.
    async_counter: u64,
    /// `HostGetImportMetaProperties` (see [`Runtime::set_import_meta_hook`]).
    meta_hook: Option<ImportMetaHook>,
    /// See [`Runtime::set_module_hooks`].
    pub(super) hooks: Option<Rc<dyn ModuleHooks>>,
    /// See [`Runtime::set_import_hook`].
    pub(super) import_hook: Option<ImportHook>,
    /// The places of records whose context is gone.
    free: Vec<usize>,
    /// The modules that ran when a termination came.
    stopped: Vec<usize>,
}

impl Modules {
    /// Marks what the modules hold, but not those of the contexts `unreached`.
    pub(crate) fn mark(&self, unreached: &BTreeMap<u32, Gc>, heap: &mut Heap) {
        for (job, context) in &self.waiting {
            heap.mark_value(job);
            if let Some(context) = context {
                heap.mark(*context);
            }
        }
        for r in &self.records {
            if !unreached.contains_key(&r.realm) {
                r.mark(heap);
            }
        }
    }

    /// Marks what the modules of `realm` hold.
    pub(super) fn mark_realm(&self, realm: u32, heap: &mut Heap) {
        for record in self.records.iter().filter(|record| record.realm == realm) {
            record.mark(heap);
        }
    }

    /// Forgets the modules of a context that is gone, all of which the host gave.
    pub(super) fn free_realm(&mut self, realm: u32) {
        for (index, record) in self.records.iter_mut().enumerate() {
            if record.realm == realm && record.is_given {
                let code = Rc::clone(&record.code);
                let nothing = ModuleInfo::default();
                *record = ModuleRecord::new(0, index, Rc::from(""), code, nothing);
                self.free.push(index);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Resolution {
    Binding(usize, Atom),
    Namespace(usize),
    NotFound,
    Ambiguous,
}

impl Runtime {
    /// The realms that have modules.
    pub(super) fn realms_of_modules(&self) -> impl Iterator<Item = u32> + '_ {
        self.modules.by_name.keys().map(|(realm, _)| *realm)
    }

    /// Whether `import()`s wait for modules (see [`crate::ModuleHost::is_ready`]).
    #[must_use]
    pub const fn has_waiting_imports(&self) -> bool {
        !self.modules.waiting.is_empty()
    }

    /// Queues the `import()`s that wait for their modules as jobs: those whose modules are
    /// still not ready wait again.
    pub fn retry_imports(&mut self) {
        for (job, context) in std::mem::take(&mut self.modules.waiting) {
            // (A function runs in its own realm.)
            self.enqueue_job(super::Job::Callback(job, Vec::new(), context));
        }
    }

    /// Whether an import of `specifier` has to wait for a module that is not there.
    fn import_waits(&mut self, specifier: &str, referrer: &str) -> bool {
        if self.modules.hooks.is_some() {
            return false;
        }
        let realm = super::Realm(self.realm);
        let Some(Loader::Steps(host)) = &mut self.module_loader else {
            return false;
        };
        // (What cannot be resolved fails at once.)
        let Ok(name) = host.resolve(realm, specifier, referrer) else {
            return false;
        };
        !self
            .modules
            .by_name
            .contains_key(&(self.realm, name.clone()))
            && !host.is_ready(realm, &name)
    }

    /// A module the host could not resolve or fetch.
    fn loader_error(&mut self, failure: &ModuleFailure) -> JsError {
        let error = self.new_error(failure.class, &failure.message);
        if let (Some(code), Value::Object(object)) = (failure.code, &error) {
            let key = self.key("code");
            let code = self.string_value(code);
            if let Err(throw) = self.create_data_property(*object, key, code) {
                return self.js_error_from(throw);
            }
        }
        self.js_error_from(Throw::Value(error))
    }

    /// The module that `referrer` imports as `specifier`, loaded with what it imports.
    /// `names` are those it imports, if it cannot ask for others.
    fn load_import(
        &mut self,
        specifier: &str,
        attributes: Option<&Attributes>,
        referrer: &str,
        names: Option<&[String]>,
    ) -> Result<usize, JsError> {
        if let Some(hooks) = self.modules.hooks.clone() {
            return self.load_hooked(&*hooks, specifier, attributes, referrer);
        }
        let realm = super::Realm(self.realm);
        let type_error = |message| ModuleFailure {
            class: "TypeError",
            message,
            code: None,
        };
        let loaded =
            match &mut self.module_loader {
                None => Err(type_error(format!("no module loader for '{specifier}'"))),
                Some(Loader::Whole(load)) => load(realm, specifier, referrer).map_err(type_error),
                Some(Loader::Steps(host)) => match host
                    .resolve(realm, specifier, referrer)
                    .and_then(|name| match attributes {
                        Some(all) => host.check(&name, all, referrer).map(|()| name),
                        None => Ok(name),
                    }) {
                    Ok(name) => {
                        let name = match names {
                            Some(names) => host.narrow(name, names),
                            None => name,
                        };
                        if let Some(&module) = self.modules.by_name.get(&(self.realm, name.clone()))
                        {
                            return Ok(module);
                        }
                        let source = host.fetch(realm, &name, referrer);
                        source.map(|source| (name, source))
                    }
                    Err(failure) => Err(failure),
                },
            };
        match loaded {
            Ok((name, source)) => self.load_module(&name, "", &source),
            Err(failure) => Err(self.loader_error(&failure)),
        }
    }

    /// [`Self::load_import`] while there are hooks.
    fn load_hooked(
        &mut self,
        hooks: &dyn ModuleHooks,
        specifier: &str,
        attributes: Option<&Attributes>,
        referrer: &str,
    ) -> Result<usize, JsError> {
        let attributes = attributes.map_or(&[][..], |all| all);
        let found = hooks.resolve(self, specifier, attributes, referrer);
        let (name, kind) = found.map_err(|throw| self.js_error_from(throw))?;
        let key = (self.realm, module_key(&name, &kind));
        if let Some(&module) = self.modules.by_name.get(&key) {
            return Ok(module);
        }
        let source = hooks.fetch(self, &name, referrer);
        let source = source.map_err(|throw| self.js_error_from(throw))?;
        self.load_module(&name, &kind, &source)
    }

    fn module_error(&mut self, msg: &str) -> Throw {
        let p = self.intrinsics.syntax_error_prototype;
        Throw::Value(self.make_error(p, msg))
    }

    /// Compiles a module's source, which its code keeps as `shared`.
    fn compile_module(
        &mut self,
        source: &str,
        shared: &std::sync::Arc<str>,
        name: &str,
    ) -> Result<(Rc<crate::bytecode::FunctionCode>, ModuleInfo), JsError> {
        let arena = self.take_arena();
        let compiled = parse(
            source,
            &arena,
            ParseOptions {
                module: true,
                lazy: true,
                ..ParseOptions::default()
            },
        )
        .and_then(|program| {
            let mut c = Compiler::new(
                &mut self.atoms,
                &arena,
                source,
                std::sync::Arc::clone(shared),
                std::sync::Arc::from(name),
            )
            .counted_new(self.coverage.as_deref_mut());
            c.compile_module(&program)
                .map(|(code, info)| (crate::bytecode::FunctionCode::new(code), info))
        });
        self.put_arena(arena);
        compiled.map_err(Self::compile_failure)
    }

    /// Parses, compiles and records a module and (recursively) its dependencies.
    /// `kind` is what hooks tell it from others of its name by.
    fn load_module(&mut self, name: &str, kind: &str, source: &str) -> Result<usize, JsError> {
        let key = (self.realm, module_key(name, kind));
        if let Some(&i) = self.modules.by_name.get(&key) {
            return Ok(i);
        }
        let cache = self.module_code_cache.clone();
        let cache = cache.filter(|c| c.accepts(source) && !self.counts(name));
        let cached = cache.as_ref().and_then(|c| {
            let (bytes, shared) = c.lookup_shared(source)?;
            let hit =
                crate::code_cache::deserialize_module_shared(&bytes, &mut self.atoms, &shared)?;
            // (No tree: a module's record holds the runtime's names.)
            c.keep_code(
                &shared,
                &bytes,
                crate::code_cache::KeptCode::of_bytes(&bytes),
            );
            Some(hit)
        });
        let shared = std::sync::Arc::<str>::from(source);
        let (code, info) = if let Some(hit) = cached {
            hit
        } else {
            let (code, info) = self.compile_module(source, &shared, name)?;
            if let Some(cache) = &cache
                && let Some(bytes) =
                    crate::code_cache::serialize_module_shared(&code, &info, &self.atoms)
            {
                cache.store_blob(&shared, bytes);
            }
            (code, info)
        };
        self.note_code(&code);
        let idx = self.modules.records.len();
        let nimports = info.imports.len();
        if let Some(cache) = cache {
            self.cached_code.push(super::CachedCode {
                cache,
                code: None,
                module: idx,
            });
        }
        let requests = info.requests.clone();
        self.modules.records.push(ModuleRecord {
            imports: vec![ImportBinding::Unresolved; nimports],
            ..ModuleRecord::new(self.realm, idx, Rc::from(name), code, info)
        });
        self.modules.by_name.insert(key, idx);
        match self.load_requests(idx, name, requests) {
            Ok(requested) => {
                let record = &mut self.modules.records[idx];
                record.requested = requested;
                record.status = Status::Unlinked;
            }
            Err(error) => {
                // Neither this module nor what loaded since (which may import it) can link, so
                // the next import of them must load them again. But what a hook ran meanwhile
                // stays: it imports none of these, as `link` refuses what is still loading.
                let Modules {
                    records, by_name, ..
                } = &mut self.modules;
                by_name.retain(|_, module| *module < idx || records[*module].status.has_begun());
                return Err(error);
            }
        }
        Ok(idx)
    }

    /// An atom as text, for the host.
    fn export_name(&self, name: Atom) -> String {
        self.atoms.string(name).map_or_default(ToString::to_string)
    }

    /// Loads the modules `name` imports; returns their indices.
    fn load_requests(
        &mut self,
        module: usize,
        name: &str,
        requests: Vec<Rc<str>>,
    ) -> Result<Vec<usize>, JsError> {
        let mut requested = Vec::with_capacity(requests.len());
        for (at, spec) in requests.into_iter().enumerate() {
            let info = &self.modules.records[module].info;
            let attributes = info.attributes_of(at).cloned();
            let names = info.names_from(at);
            let names: Option<Vec<_>> = names.map(|names| {
                let names = names.into_iter();
                names.map(|name| self.export_name(name)).collect()
            });
            requested.push(self.load_import(&spec, attributes.as_ref(), name, names.as_deref())?);
        }
        Ok(requested)
    }

    fn resolve_export(&self, m: usize, name: Atom, set: &mut Vec<(usize, Atom)>) -> Resolution {
        if set.contains(&(m, name)) {
            return Resolution::NotFound;
        }
        set.push((m, name));
        let r = &self.modules.records[m];
        for (ex, local) in &r.info.local_exports {
            if *ex == name {
                return Resolution::Binding(m, *local);
            }
        }
        for (ex, req, imp) in &r.info.indirect_exports {
            if *ex == name {
                let target = r.requested[*req];
                return (*imp).map_or(Resolution::Namespace(target), |i| {
                    self.resolve_export(target, i, set)
                });
            }
        }
        if name == crate::atoms::names::DEFAULT {
            return Resolution::NotFound;
        }
        let mut star: Option<Resolution> = None;
        for req in &r.info.star_exports {
            let target = r.requested[*req];
            match self.resolve_export(target, name, set) {
                Resolution::Ambiguous => return Resolution::Ambiguous,
                Resolution::NotFound => {}
                found => match &star {
                    None => star = Some(found),
                    Some(s) if *s != found => return Resolution::Ambiguous,
                    Some(_) => {}
                },
            }
        }
        star.unwrap_or(Resolution::NotFound)
    }

    fn exported_names(&self, m: usize, visited: &mut Vec<usize>) -> Vec<Atom> {
        if visited.contains(&m) {
            return Vec::new();
        }
        visited.push(m);
        let r = &self.modules.records[m];
        let mut out: Vec<Atom> = r.info.local_exports.iter().map(|e| e.0).collect();
        out.extend(r.info.indirect_exports.iter().map(|e| e.0));
        for req in &r.info.star_exports {
            for n in self.exported_names(r.requested[*req], visited) {
                if n != crate::atoms::names::DEFAULT && !out.contains(&n) {
                    out.push(n);
                }
            }
        }
        out
    }

    fn binding_slot(&self, m: usize, local: Atom) -> Option<(Gc, u32)> {
        let r = &self.modules.records[m];
        let env = r.env?;
        let slot = r.info.env_names.iter().position(|n| *n == local)?;
        Some((env, u32::try_from(slot).unwrap_or(u32::MAX)))
    }

    fn namespace_of(&mut self, m: usize) -> Gc {
        if let Some(ns) = self.modules.records[m].namespace {
            return ns;
        }
        let names = self.exported_names(m, &mut Vec::new());
        let mut bindings = Vec::new();
        let g = self
            .heap
            .alloc(Object::new(None, ObjectKind::Namespace(Box::default())));
        self.modules.records[m].namespace = Some(g);
        for n in names {
            match self.resolve_export(m, n, &mut Vec::new()) {
                Resolution::Binding(tm, local) => {
                    if let Some((env, slot)) = self.binding_slot(tm, local) {
                        bindings.push((n, NsBinding::Slot(env, slot)));
                    }
                }
                Resolution::Namespace(tm) => {
                    let ns = self.namespace_of(tm);
                    bindings.push((n, NsBinding::Value(Value::Object(ns))));
                }
                _ => {}
            }
        }
        let atoms = &self.atoms;
        bindings.sort_by(|a, b| {
            let sa = atoms.string(a.0).map_or_default(|s| s.units().to_vec());
            let sb = atoms.string(b.0).map_or_default(|s| s.units().to_vec());
            sa.cmp(&sb)
        });
        let env = self.modules.records[m].env;
        let tag = self.heap.alloc_str_text("Module");
        self.heap.reserve_slots(g, 1);
        let shapes = &mut self.shapes;
        let o = self.heap.obj_mut(g);
        o.kind = ObjectKind::Namespace(Box::new(NamespaceData { env, bindings }));
        o.put_named(
            shapes,
            symbols::TO_STRING_TAG,
            crate::object::Slot::Data(Val::string(tag)),
            0,
        );
        o.set_extensible(false);
        g
    }

    /// The error for a name that a request of `m` does not find, as in Node.
    #[cold]
    fn no_such_export(&mut self, m: usize, request: usize, name: Atom) -> Throw {
        let name = self.atoms.debug_name(name);
        let from = &self.modules.records[m].info.requests[request];
        self.module_error(&format!(
            "The requested module '{from}' does not provide an export named '{name}'"
        ))
    }

    /// Links every module reachable from `root`.
    fn link(&mut self, root: usize) -> JsResult<()> {
        let mut order = Vec::new();
        let mut stack = vec![root];
        while let Some(m) = stack.pop() {
            if order.contains(&m) {
                continue;
            }
            if self.modules.records[m].status == Status::Loading {
                let name = Rc::clone(&self.modules.records[m].name);
                return self.type_error(&format!("module '{name}' is still being loaded"));
            }
            order.push(m);
            stack.extend(self.modules.records[m].requested.iter().copied());
        }
        // Environments first, so imports in cycles can point at them.
        for &m in &order {
            if self.modules.records[m].env.is_some() {
                continue;
            }
            let r = &self.modules.records[m];
            let names: std::sync::Arc<[Atom]> = r.info.env_names.clone().into();
            let flags: std::sync::Arc<[u8]> = r.info.env_flags.clone().into();
            let layout = std::sync::Arc::new(crate::bytecode::EnvLayout { names, flags });
            let env = self.heap.alloc_env(
                Env {
                    slots: EnvSlots::EMPTY,
                    parent: None,
                    layout: Some(std::sync::Arc::clone(&layout)),
                    with_object: None,
                    extra_vars: None,
                    var_scope: true,
                    module: Some(u32::try_from(m).unwrap_or(u32::MAX)),
                },
                layout.flags.len(),
                |i| {
                    if layout.flags[i] & 2 != 0 {
                        Val::EMPTY
                    } else {
                        Val::UNDEFINED
                    }
                },
            );
            self.modules.records[m].env = Some(env);
        }
        for &m in &order {
            if !matches!(self.modules.records[m].status, Status::Unlinked) {
                continue;
            }
            let indirect = self.modules.records[m].info.indirect_exports.clone();
            for (ex, req, name) in indirect {
                match self.resolve_export(m, ex, &mut Vec::new()) {
                    Resolution::NotFound => {
                        return Err(self.no_such_export(m, req, name.unwrap_or(ex)));
                    }
                    Resolution::Ambiguous => {
                        let n = self.atoms.debug_name(ex);
                        return Err(self.module_error(&format!("cannot resolve export '{n}'")));
                    }
                    _ => {}
                }
            }
            let imports = self.modules.records[m].info.imports.clone();
            for (i, (req, name)) in imports.into_iter().enumerate() {
                let target = self.modules.records[m].requested[req];
                let b = match name {
                    None => ImportBinding::Value(Value::Object(self.namespace_of(target))),
                    Some(n) => match self.resolve_export(target, n, &mut Vec::new()) {
                        Resolution::Binding(tm, local) => match self.binding_slot(tm, local) {
                            Some((e, s)) => ImportBinding::Slot(e, s),
                            None => ImportBinding::Unresolved,
                        },
                        Resolution::Namespace(tm) => {
                            ImportBinding::Value(Value::Object(self.namespace_of(tm)))
                        }
                        Resolution::Ambiguous => {
                            let s = self.atoms.debug_name(n);
                            return Err(self.module_error(&format!("ambiguous import '{s}'")));
                        }
                        Resolution::NotFound => {
                            return Err(self.no_such_export(m, req, n));
                        }
                    },
                };
                self.modules.records[m].imports[i] = b;
            }
            let env = self.modules.records[m].env;
            let fns = self.modules.records[m].info.functions.clone();
            for (slot, code) in fns {
                let f = self.make_closure(code, env, None);
                if let Some(e) = env {
                    self.heap.env_mut(e).slots[slot as usize] = Val::from(Value::Object(f));
                }
            }
            self.modules.records[m].status = Status::Linked;
        }
        Ok(())
    }

    /// `Evaluate()` of a linked module: runs it and its dependencies and returns the
    /// promise of its `[[TopLevelCapability]]` (settled already unless top-level await is
    /// pending).
    fn evaluate(&mut self, m: usize) -> JsResult<Gc> {
        let mut m = m;
        if matches!(
            self.modules.records[m].status,
            Status::EvaluatingAsync | Status::Evaluated
        ) {
            m = self.modules.records[m].cycle_root;
        }
        if let Some(p) = self.modules.records[m].top_level {
            return Ok(p);
        }
        let p = self.new_promise_object();
        self.modules.records[m].top_level = Some(p);
        let mut stack = Vec::new();
        match self.inner_evaluate(m, &mut stack, 0) {
            Ok(_) => {
                if self.modules.records[m].async_order.is_none() {
                    self.resolve_promise_value(p, Value::Undefined);
                }
            }
            Err(Throw::Value(e)) => {
                for s in stack {
                    let r = &mut self.modules.records[s];
                    r.status = Status::Evaluated;
                    r.error = Some(e.clone());
                    r.cycle_root = s;
                }
                self.reject_promise(p, e);
            }
            Err(t) => {
                self.modules.stopped = stack;
                return Err(t);
            }
        }
        Ok(p)
    }

    /// `InnerModuleEvaluation`.
    fn inner_evaluate(
        &mut self,
        m: usize,
        stack: &mut Vec<usize>,
        index: usize,
    ) -> JsResult<usize> {
        match self.modules.records[m].status {
            Status::EvaluatingAsync | Status::Evaluated => {
                return self.modules.records[m]
                    .error
                    .clone()
                    .map_or(Ok(index), |e| Err(Throw::Value(e)));
            }
            Status::Evaluating => return Ok(index),
            Status::Loading | Status::Unlinked | Status::Linked => {}
        }
        {
            let r = &mut self.modules.records[m];
            r.status = Status::Evaluating;
            r.dfs_index = index;
            r.dfs_ancestor = index;
            r.pending_deps = 0;
        }
        let mut index = index + 1;
        stack.push(m);
        let deps = self.modules.records[m].requested.clone();
        for d in deps {
            index = self.inner_evaluate(d, stack, index)?;
            let req = if self.modules.records[d].status == Status::Evaluating {
                let anc = self.modules.records[d].dfs_ancestor;
                let r = &mut self.modules.records[m];
                r.dfs_ancestor = r.dfs_ancestor.min(anc);
                d
            } else {
                let root = self.modules.records[d].cycle_root;
                if let Some(e) = self.modules.records[root].error.clone() {
                    return Err(Throw::Value(e));
                }
                root
            };
            // Also for a dependency still evaluating in this cycle.
            if self.modules.records[req].async_order.is_some() {
                self.modules.records[m].pending_deps += 1;
                self.modules.records[req].async_parents.push(m);
            }
        }
        let has_tla = self.modules.records[m].code.is_async;
        if self.modules.records[m].pending_deps > 0 || has_tla {
            let order = self.modules.async_counter;
            self.modules.async_counter += 1;
            self.modules.records[m].async_order = Some(order);
            if self.modules.records[m].pending_deps == 0 {
                self.execute_async_module(m)?;
            }
        } else {
            self.execute_module(m)?;
        }
        let r = &self.modules.records[m];
        if r.dfs_ancestor == r.dfs_index {
            while let Some(s) = stack.pop() {
                let r = &mut self.modules.records[s];
                r.status = if r.async_order.is_none() {
                    Status::Evaluated
                } else {
                    Status::EvaluatingAsync
                };
                r.cycle_root = m;
                if s == m {
                    break;
                }
            }
        }
        Ok(index)
    }

    /// Runs a module body without top-level await.
    fn execute_module(&mut self, m: usize) -> JsResult<()> {
        if let Some(steps) = self.modules.records[m].steps.clone() {
            return self.run_steps(&steps);
        }
        let code = self.modules.records[m].code.clone();
        let env = self.modules.records[m].env;
        self.run_module_body(code, env).map(|_| ())
    }

    /// `ExecuteAsyncModule`: runs a module body with top-level await, settling the module
    /// when its promise does.
    fn execute_async_module(&mut self, m: usize) -> JsResult<()> {
        let code = self.modules.records[m].code.clone();
        let env = self.modules.records[m].env;
        let Some(p) = self.run_module_body(code, env)? else {
            return Ok(());
        };
        let data = vec![Value::from(u32::try_from(m).unwrap_or(u32::MAX))];
        let ok = self.native_fn_with(
            "",
            1,
            NativeImpl::Builtin(async_module_fulfilled),
            false,
            data.clone(),
        );
        let err = self.native_fn_with(
            "",
            1,
            NativeImpl::Builtin(async_module_rejected),
            false,
            data,
        );
        self.perform_then_internal(
            p,
            crate::object::ReactionHandler::Callable(Some(Value::Object(ok))),
            crate::object::ReactionHandler::Callable(Some(Value::Object(err))),
        );
        Ok(())
    }

    /// `AsyncModuleExecutionFulfilled`.
    fn async_module_fulfilled(&mut self, m: usize) -> JsResult<()> {
        if self.modules.records[m].status == Status::Evaluated {
            return Ok(());
        }
        self.modules.records[m].async_order = None;
        self.modules.records[m].status = Status::Evaluated;
        if let Some(p) = self.modules.records[m].top_level {
            self.resolve_promise_value(p, Value::Undefined);
        }
        let mut list = Vec::new();
        self.gather_available_ancestors(m, &mut list);
        list.sort_by_key(|&x| self.modules.records[x].async_order);
        for x in list {
            if self.modules.records[x].status == Status::Evaluated {
                continue;
            }
            if self.modules.records[x].code.is_async {
                self.execute_async_module(x)?;
                continue;
            }
            match self.execute_module(x) {
                Ok(()) => {
                    self.modules.records[x].async_order = None;
                    self.modules.records[x].status = Status::Evaluated;
                    if let Some(p) = self.modules.records[x].top_level {
                        self.resolve_promise_value(p, Value::Undefined);
                    }
                }
                Err(Throw::Value(e)) => self.async_module_rejected(x, &e),
                Err(t) => return Err(t),
            }
        }
        Ok(())
    }

    /// `GatherAvailableAncestors`.
    fn gather_available_ancestors(&mut self, m: usize, list: &mut Vec<usize>) {
        for p in self.modules.records[m].async_parents.clone() {
            let root = self.modules.records[p].cycle_root;
            if list.contains(&p) || self.modules.records[root].error.is_some() {
                continue;
            }
            let r = &mut self.modules.records[p];
            r.pending_deps = r.pending_deps.saturating_sub(1);
            if r.pending_deps == 0 {
                list.push(p);
                if !self.modules.records[p].code.is_async {
                    self.gather_available_ancestors(p, list);
                }
            }
        }
    }

    /// `AsyncModuleExecutionRejected`.
    fn async_module_rejected(&mut self, m: usize, e: &Value) {
        if self.modules.records[m].status == Status::Evaluated {
            return;
        }
        {
            let r = &mut self.modules.records[m];
            r.error = Some(e.clone());
            r.status = Status::Evaluated;
            r.async_order = None;
        }
        // The module's own capability settles before its parents' (as on fulfillment).
        if let Some(p) = self.modules.records[m].top_level {
            self.reject_promise(p, e.clone());
        }
        for p in self.modules.records[m].async_parents.clone() {
            self.async_module_rejected(p, e);
        }
    }

    /// Runs a module body; returns the promise of an async (top-level await) body.
    fn run_module_body(&mut self, code: Rc<FunctionCode>, env: Option<Gc>) -> JsResult<Option<Gc>> {
        let is_async = code.is_async;
        let base = self.stack.len();
        self.stack
            .resize(base + code.num_regs() as usize, Val::UNDEFINED);
        let promise = if is_async {
            Some(self.new_promise_object())
        } else {
            None
        };
        self.frames.push(Frame {
            code,
            pc: 0,
            base,
            env,
            env_depth: 0,
            this: Val::UNDEFINED,
            callee: None,
            new_target: Val::UNDEFINED,
            argc: 0,
            ret: Ret::Native,
            coroutine: None,
            async_promise: promise,
            construct: false,
            realm: self.realm,
        });
        self.run(None)?;
        Ok(promise)
    }

    /// Loads, links and starts evaluating source text as a module named `name`, and returns
    /// the promise of its evaluation: it settles once the module and what it imports ran, which
    /// with top-level await may take jobs and timers the host runs meanwhile. The promise
    /// counts as handled: a rejection is the caller's to report.
    ///
    /// # Errors
    ///
    /// * Syntax and link (unresolvable imports) errors, and terminations.
    pub fn start_module(&mut self, source: &str, name: &str) -> Result<Value, JsError> {
        self.start_module_promise(source, name).map(Value::Object)
    }

    fn start_module_promise(&mut self, source: &str, name: &str) -> Result<Gc, JsError> {
        self.enter_host_call();
        let m = self.load_module(name, "", source)?;
        if let Err(t) = self.link(m) {
            return Err(self.js_error_from(t));
        }
        let p = match self.evaluate(m) {
            Ok(p) => p,
            Err(t) => return Err(self.js_error_from(t)),
        };
        // The host reports the error itself: the promise counts as handled.
        self.perform_then_internal(
            p,
            crate::object::ReactionHandler::Callable(None),
            crate::object::ReactionHandler::Callable(None),
        );
        Ok(p)
    }

    /// Runs the module `name`, unless it ran before, and what it imports, to their end before this
    /// returns, as `require` does with ES modules. A module that is not there yet is fetched from
    /// the [`ModuleHost`](crate::module::ModuleHost). Native functions may call this while other
    /// modules run.
    ///
    /// # Errors
    ///
    /// * The module, or one it imports, cannot be loaded or throws (every time, if it ran before).
    pub fn run_module_now(&mut self, name: &str, referrer: &str) -> Result<RunNow, JsError> {
        self.enter_host_call();
        let known = self.modules.by_name.get(&(self.realm, name.to_string()));
        let m = if let Some(m) = known.copied() {
            m
        } else {
            let realm = super::Realm(self.realm);
            let source = match &mut self.module_loader {
                Some(Loader::Steps(host)) => host.fetch(realm, name, referrer),
                _ => Err(ModuleFailure {
                    class: "TypeError",
                    message: format!("no module host for '{name}'"),
                    code: None,
                }),
            };
            match source {
                Ok(source) => self.load_module(name, "", &source)?,
                Err(failure) => return Err(self.loader_error(&failure)),
            }
        };
        if let Some(refused) = self.cannot_run_now(m) {
            return Ok(refused);
        }
        let ran = self.link(m).and_then(|()| self.evaluate(m));
        let p = match ran {
            Ok(p) => p,
            Err(t) => return Err(self.js_error_from(t)),
        };
        if let ObjectKind::Promise(d) = &self.heap.obj(p).kind
            && let PromiseState::Rejected(error) = d.state.clone()
        {
            // The caller reports it: the promise counts as handled.
            self.perform_then_internal(
                p,
                crate::object::ReactionHandler::Callable(None),
                crate::object::ReactionHandler::Callable(None),
            );
            return Err(self.js_error_from(Throw::Value(error)));
        }
        let namespace = Value::Object(self.namespace_of(m));
        self.scratch.push(namespace.clone());
        Ok(RunNow::Done(namespace))
    }

    /// Why the module `root` cannot run to its end at once, if so.
    fn cannot_run_now(&self, root: usize) -> Option<RunNow> {
        let records = &self.modules.records;
        let name = |m: usize| records[m].name.to_string();
        let mut waits = None;
        let mut seen = std::collections::BTreeSet::from([root]);
        let mut order = std::collections::VecDeque::from([(root, None)]);
        while let Some((m, importer)) = order.pop_front() {
            let r = &records[m];
            if matches!(r.status, Status::Evaluating | Status::Loading) {
                return Some(RunNow::Running {
                    module: name(m),
                    importer: importer.map(name),
                });
            }
            if waits.is_none() && r.info.has_tla {
                waits = Some(RunNow::Waits(name(m)));
            }
            for &next in &r.requested {
                if seen.insert(next) {
                    order.push_back((next, Some(m)));
                }
            }
        }
        waits
    }

    /// Calls `hook` when a module's `import.meta` is made (on its first use) to add the host's
    /// properties to it, next to `url`, which is always the module's name. What the hook throws,
    /// the `import.meta` expression throws.
    pub fn set_import_meta_hook(&mut self, hook: Option<ImportMetaHook>) {
        self.modules.meta_hook = hook;
    }

    /// Evaluates source text as a module named `name`, running jobs while its top-level await
    /// is pending.
    ///
    /// # Errors
    ///
    /// * Syntax, link (unresolvable imports) or evaluation errors.
    pub fn eval_module(&mut self, source: &str, name: &str) -> Result<Value, JsError> {
        let p = self.start_module_promise(source, name)?;
        loop {
            let state = match &self.heap.obj(p).kind {
                ObjectKind::Promise(d) => d.state.clone(),
                _ => PromiseState::Fulfilled(Value::Undefined),
            };
            match state {
                PromiseState::Fulfilled(_) => return Ok(Value::Undefined),
                PromiseState::Rejected(e) => return Err(self.js_error_from(Throw::Value(e))),
                PromiseState::Pending { .. } => match self.run_one_job() {
                    Ok(true) => {}
                    Ok(false) => return Ok(Value::Undefined),
                    Err(t) => return Err(self.js_error_from(t)),
                },
            }
        }
    }

    /// Calls `hook` for each `import()` before anything else looks for the module.
    pub fn set_import_hook(&mut self, hook: Option<ImportHook>) {
        self.modules.import_hook = hook;
    }

    /// What the host knows a module by.
    fn referrer_of(&self, m: usize) -> Rc<str> {
        let record = &self.modules.records[m];
        let placement = record.code.script.placement.as_ref();
        let referrer = placement.and_then(|placement| placement.referrer.as_deref());
        referrer.map_or_else(|| Rc::clone(&record.name), Rc::from)
    }

    /// What the host knows the module or script by whose `code` runs.
    fn current_referrer(&self, code: &FunctionCode) -> Rc<str> {
        self.current_module().map_or_else(
            || {
                let placement = code.script.placement.as_ref();
                let referrer = placement.and_then(|placement| placement.referrer.as_deref());
                Rc::from(referrer.unwrap_or_else(|| code.script_name()))
            },
            |m| self.referrer_of(m),
        )
    }

    /// For code that the script on top makes from a text: its `import()` is one of that script.
    pub(super) fn derived_placement(&self) -> Option<Arc<Placement>> {
        let code = &self.frames.last()?.code;
        if let Some(placement) = &code.script.placement
            && placement.referrer.is_some()
            && placement.lines == 0
            && placement.columns == 0
            && self.current_module().is_none()
        {
            return Some(Arc::clone(placement));
        }
        Some(Arc::new(Placement {
            referrer: Some(Arc::from(&*self.current_referrer(code))),
            ..Placement::default()
        }))
    }

    fn current_module(&self) -> Option<usize> {
        let mut env = self.frames.last().and_then(|f| f.env);
        while let Some(e) = env {
            let en = self.heap.env(e);
            if let Some(m) = en.module {
                return Some(m as usize);
            }
            env = en.parent;
        }
        None
    }

    pub(crate) fn import_meta(&mut self, _code: &FunctionCode) -> JsResult<Value> {
        let Some(m) = self.current_module() else {
            return self.syntax_error("import.meta outside a module");
        };
        if let Some(g) = self.modules.records[m].meta {
            return Ok(Value::Object(g));
        }
        let g = self.heap.alloc(Object::new(None, ObjectKind::Ordinary));
        self.modules.records[m].meta = Some(g);
        // The host-defined `import.meta.url`: the module's resolved name.
        if !self.modules.records[m].is_given {
            let url = Value::string_in(&self.modules.records[m].name, &mut self.heap);
            let k = self.atoms.key_str("url");
            self.define_value(g, k, url, crate::shape::WEC);
        }
        if let Some(hook) = self.modules.meta_hook.clone() {
            let name = self.referrer_of(m);
            if let Err(t) = hook(self, g, &name) {
                self.modules.records[m].meta = None;
                return Err(t);
            }
        }
        Ok(Value::Object(g))
    }

    pub(crate) fn get_import(&mut self, _code: &FunctionCode, idx: u32) -> JsResult<Value> {
        let Some(m) = self.current_module() else {
            return self.reference_error("import binding outside a module");
        };
        match self.modules.records[m].imports.get(idx as usize).cloned() {
            Some(ImportBinding::Slot(e, s)) => {
                let v = self.heap.env(e).slots[s as usize].get();
                if matches!(v, Value::Empty) {
                    return self
                        .reference_error("Cannot access imported binding before initialization");
                }
                Ok(v)
            }
            Some(ImportBinding::Value(v)) => Ok(v),
            _ => self.reference_error("unresolved import"),
        }
    }

    /// The attributes in the second argument of `import()`: keys and values in turn.
    fn attributes_in(&mut self, options: &Value) -> JsResult<Vec<Value>> {
        if matches!(options, Value::Undefined) {
            return Ok(Vec::new());
        }
        let Value::Object(options) = options else {
            return self.type_error("The second argument to import() must be an object");
        };
        let key = self.key("with");
        let all = match self.get(*options, key)? {
            Value::Undefined => return Ok(Vec::new()),
            Value::Object(all) => all,
            _ => return self.type_error("The 'with' option must be an object"),
        };
        let mut found = Vec::new();
        for key in self.own_property_keys(all)? {
            if matches!(key, PropertyKey::Atom(atom) if self.atoms.is_symbol(atom)) {
                continue;
            }
            let own = self.get_own_property(all, key)?;
            if own.is_none_or(|own| own.enumerable != Some(true)) {
                continue;
            }
            let value = self.get(all, key)?;
            if !matches!(value, Value::String(_)) {
                return self.type_error("Import attribute value must be a string");
            }
            found.push(self.key_to_value(key));
            found.push(value);
        }
        Ok(found)
    }

    pub(crate) fn dynamic_import(
        &mut self,
        specifier: &Value,
        options: Option<&Value>,
        code: &FunctionCode,
    ) -> Value {
        let p = self.new_promise_object();
        let read = self.to_string(specifier).and_then(|specifier| {
            let attributes = options.map(|options| self.attributes_in(options));
            Ok((specifier, attributes.transpose()?.unwrap_or_default()))
        });
        let (spec, attributes) = match read {
            Ok(read) => read,
            Err(Throw::Value(e)) => {
                self.reject_promise(p, e);
                return Value::Object(p);
            }
            Err(_) => return Value::Object(p),
        };
        let referrer = self.current_referrer(code);
        let string_value = Value::string_in(&referrer, &mut self.heap);
        let mut data = vec![Value::Object(p), Value::String(spec), string_value];
        data.extend(attributes);
        let job = self.native_fn_with("", 0, NativeImpl::Builtin(dynamic_import_job), false, data);
        self.enqueue_callback(Value::Object(job), Vec::new());
        Value::Object(p)
    }

    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    pub(crate) fn namespace_get_own(&self, g: Gc, key: PropertyKey) -> Option<PropDesc> {
        let o = self.heap.obj(g);
        let ObjectKind::Namespace(ns) = &o.kind else {
            return None;
        };
        if let PropertyKey::Atom(a) = key
            && self.atoms.is_symbol(a)
        {
            return o
                .get_own(&self.shapes, key)
                .map(|p| PropDesc::data(p.slot.value(), p.attrs));
        }
        let atom = match key {
            PropertyKey::Atom(a) => a,
            PropertyKey::Index(i) => {
                let units: Vec<u16> = i.to_string().encode_utf16().collect();
                ns.bindings
                    .iter()
                    .find(|(n, _)| {
                        self.atoms
                            .string(*n)
                            .is_some_and(|x| x.units() == units.as_slice())
                    })?
                    .0
            }
        };
        let (_, b) = ns.bindings.iter().find(|(n, _)| *n == atom)?;
        let v = match b {
            NsBinding::Slot(e, s) => self.heap.env(*e).slots[*s as usize].get(),
            NsBinding::Value(v) => v.clone(),
        };
        Some(PropDesc::data(
            v,
            crate::shape::WRITABLE | crate::shape::ENUMERABLE,
        ))
    }

    pub(crate) fn namespace_define(&mut self, g: Gc, key: PropertyKey, desc: &PropDesc) -> bool {
        if let PropertyKey::Atom(a) = key
            && self.atoms.is_symbol(a)
        {
            return self.ordinary_define(g, key, desc.clone());
        }
        let Some(cur) = self.namespace_get_own(g, key) else {
            return false;
        };
        if desc.configurable == Some(true)
            || desc.enumerable == Some(false)
            || desc.is_accessor()
            || desc.writable == Some(false)
        {
            return false;
        }
        match &desc.value {
            Some(v) => v.same_value(cur.value.as_ref().unwrap_or(&Value::Undefined), &self.heap),
            None => true,
        }
    }
}

/// What a module is found by.
fn module_key(name: &str, kind: &str) -> String {
    if kind.is_empty() {
        return name.to_string();
    }
    format!("{name}\0{kind}")
}

fn dynamic_import_job(
    rt: &mut Runtime,
    _: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let p = super::native_data(rt, 0);
    let spec = super::native_data(rt, 1);
    let referrer = super::native_data(rt, 2);
    let Value::Object(p) = p else {
        return Ok(Value::Undefined);
    };
    let spec = rt.display_value(&spec);
    let referrer = rt.display_value(&referrer);
    let mut attributes = Vec::new();
    while let key @ Value::String(_) = super::native_data(rt, 3 + 2 * attributes.len()) {
        let value = super::native_data(rt, 4 + 2 * attributes.len());
        let (key, value) = (rt.display_value(&key), rt.display_value(&value));
        attributes.push((Rc::from(key), Rc::from(value)));
    }
    let attributes = (!attributes.is_empty()).then(|| Attributes::from(attributes));
    if let Some(given) = rt.hooked_import(&spec, attributes.as_ref(), &referrer) {
        match given {
            Ok(value) => rt.resolve_promise_value(p, value),
            Err(Throw::Value(error)) => rt.reject_promise(p, error),
            Err(throw) => return Err(throw),
        }
        return Ok(Value::Undefined);
    }
    if attributes.is_none()
        && rt.import_waits(&spec, &referrer)
        && let Some(job) = rt.current_native
    {
        rt.modules
            .waiting
            .push((Value::Object(job), rt.async_context));
        return Ok(Value::Undefined);
    }
    let result = match rt.load_import(&spec, attributes.as_ref(), &referrer, None) {
        Err(JsError::Syntax(e)) => rt.compile_error(&e),
        Err(JsError::Thrown { value, .. }) => Err(Throw::Value(value)),
        Err(JsError::Terminated(t)) => return Err(Throw::Terminate(t)),
        Ok(m) => {
            match rt.link(m).and_then(|()| rt.evaluate(m)) {
                Ok(tlc) => {
                    // ContinueDynamicImport: settle with the namespace once evaluated.
                    let data = vec![
                        Value::Object(p),
                        Value::from(u32::try_from(m).unwrap_or(u32::MAX)),
                    ];
                    let ok = rt.native_fn_with(
                        "",
                        0,
                        NativeImpl::Builtin(dynamic_import_fulfilled),
                        false,
                        data.clone(),
                    );
                    let err = rt.native_fn_with(
                        "",
                        1,
                        NativeImpl::Builtin(dynamic_import_rejected),
                        false,
                        data,
                    );
                    rt.perform_then_internal(
                        tlc,
                        crate::object::ReactionHandler::Callable(Some(Value::Object(ok))),
                        crate::object::ReactionHandler::Callable(Some(Value::Object(err))),
                    );
                    return Ok(Value::Undefined);
                }
                Err(t) => Err(t),
            }
        }
    };
    match result {
        Ok(ns) => rt.resolve_promise_value(p, ns),
        Err(Throw::Value(e)) => rt.reject_promise(p, e),
        Err(t) => return Err(t),
    }
    Ok(Value::Undefined)
}

/// The module index in a module job's data slot `i`.
fn module_index(rt: &Runtime, i: usize) -> usize {
    match super::native_data(rt, i) {
        Value::Number(n) if n >= 0.0 => {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // An index.
            let m = n as usize;
            m
        }
        _ => usize::MAX,
    }
}

fn async_module_fulfilled(
    rt: &mut Runtime,
    _: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let m = module_index(rt, 0);
    if m < rt.modules.records.len() {
        rt.async_module_fulfilled(m)?;
    }
    Ok(Value::Undefined)
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn async_module_rejected(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let m = module_index(rt, 0);
    if m < rt.modules.records.len() {
        rt.async_module_rejected(m, &args.first().cloned().unwrap_or_default());
    }
    Ok(Value::Undefined)
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn dynamic_import_fulfilled(
    rt: &mut Runtime,
    _: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let p = super::native_data(rt, 0);
    let m = module_index(rt, 1);
    if let Value::Object(p) = p
        && m < rt.modules.records.len()
    {
        let ns = rt.namespace_of(m);
        rt.resolve_promise_value(p, Value::Object(ns));
    }
    Ok(Value::Undefined)
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn dynamic_import_rejected(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    if let Value::Object(p) = super::native_data(rt, 0) {
        rt.reject_promise(p, args.first().cloned().unwrap_or_default());
    }
    Ok(Value::Undefined)
}
