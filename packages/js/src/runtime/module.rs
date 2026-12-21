//! ES module loading, linking and evaluation.

use std::collections::BTreeMap;
use std::rc::Rc;

use super::ops::PropDesc;
use super::{Frame, JsError, Ret, Runtime};
use crate::atoms::symbols;
use crate::bytecode::FunctionCode;
use crate::compiler::Compiler;
use crate::heap::{Env, Heap};
use crate::module::{ModuleInfo, NamespaceData, NsBinding};
use crate::object::{NativeImpl, Object, ObjectKind, PromiseState};
use crate::parser::{ParseOptions, parse};
use crate::value::{Atom, Gc, JsResult, PropertyKey, Throw, Val, Value};

#[derive(Debug, Clone)]
enum Status {
    Unlinked,
    Linked,
    Evaluating,
    Evaluated,
    Errored(Value),
}

#[derive(Debug, Clone)]
enum ImportBinding {
    Unresolved,
    Slot(Gc, u32),
    Value(Value),
}

/// One module.
pub struct ModuleRecord {
    name: Rc<str>,
    pub(crate) code: Rc<FunctionCode>,
    pub(crate) info: ModuleInfo,
    requested: Vec<usize>,
    env: Option<Gc>,
    namespace: Option<Gc>,
    meta: Option<Gc>,
    status: Status,
    imports: Vec<ImportBinding>,
}

/// Loaded module records.
#[derive(Default)]
pub struct Modules {
    pub(crate) records: Vec<ModuleRecord>,
    by_name: BTreeMap<String, usize>,
}

impl Modules {
    pub(crate) fn mark(&self, heap: &mut Heap) {
        for r in &self.records {
            for g in [r.env, r.namespace, r.meta].into_iter().flatten() {
                heap.mark(g);
            }
            if let Status::Errored(v) = &r.status {
                heap.mark_value(v);
            }
            for b in &r.imports {
                match b {
                    ImportBinding::Slot(g, _) => heap.mark(*g),
                    ImportBinding::Value(v) => heap.mark_value(v),
                    ImportBinding::Unresolved => {}
                }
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
    /// A module the host loader could not resolve or fetch: a `TypeError`, as HTML reports
    /// fetch failures.
    fn loader_error(&mut self, msg: &str) -> Throw {
        let p = self.intrinsics.type_error_prototype;
        Throw::Value(self.make_error(p, msg))
    }

    fn module_error(&mut self, msg: &str) -> Throw {
        let p = self.intrinsics.syntax_error_prototype;
        Throw::Value(self.make_error(p, msg))
    }

    /// Parses, compiles and records a module and (recursively) its dependencies.
    fn load_module(&mut self, name: &str, source: &str) -> Result<usize, JsError> {
        if let Some(&i) = self.modules.by_name.get(name) {
            return Ok(i);
        }
        let cache = self.module_code_cache.clone().filter(|c| c.accepts(source));
        let cached = cache.as_ref().and_then(|c| {
            let bytes = c.lookup(source)?;
            crate::code_cache::deserialize_module(&bytes, &mut self.atoms, source)
        });
        let (code, info) = if let Some(hit) = cached {
            hit
        } else {
            let program = parse(
                source,
                ParseOptions {
                    module: true,
                    lazy: true,
                    ..ParseOptions::default()
                },
            )
            .map_err(JsError::Syntax)?;
            let mut c = Compiler::new(&mut self.atoms, Rc::from(source), Rc::from(name));
            let (code, info) = c.compile_module(&program).map_err(JsError::Syntax)?;
            if let Some(cache) = &cache {
                cache.store(
                    source,
                    crate::code_cache::serialize_module(&code, &info, &self.atoms),
                );
            }
            (code, info)
        };
        let idx = self.modules.records.len();
        let nimports = info.imports.len();
        if let Some(cache) = cache {
            self.cached_code.push(super::CachedCode {
                cache,
                code: None,
                module: idx,
                compiles: self.lazy_compiles,
            });
        }
        let requests = info.requests.clone();
        self.modules.records.push(ModuleRecord {
            name: Rc::from(name),
            code,
            info,
            requested: Vec::new(),
            env: None,
            namespace: None,
            meta: None,
            status: Status::Unlinked,
            imports: vec![ImportBinding::Unresolved; nimports],
        });
        self.modules.by_name.insert(name.to_string(), idx);
        let mut requested = Vec::new();
        for spec in requests {
            let loaded = self.module_loader.as_mut().map_or_else(
                || Err(format!("no module loader for '{spec}'")),
                |l| l(&spec, name),
            );
            let (resolved, src) = match loaded {
                Ok(x) => x,
                Err(m) => {
                    let t = self.loader_error(&m);
                    return Err(self.js_error_from(t));
                }
            };
            requested.push(self.load_module(&resolved, &src)?);
        }
        self.modules.records[idx].requested = requested;
        Ok(idx)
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
            let sa = atoms
                .string(a.0)
                .map(|s| s.units().to_vec())
                .unwrap_or_default();
            let sb = atoms
                .string(b.0)
                .map(|s| s.units().to_vec())
                .unwrap_or_default();
            sa.cmp(&sb)
        });
        let env = self.modules.records[m].env;
        let tag = self.heap.alloc_str_text("Module");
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

    /// Links every module reachable from `root`.
    fn link(&mut self, root: usize) -> JsResult<()> {
        let mut order = Vec::new();
        let mut stack = vec![root];
        while let Some(m) = stack.pop() {
            if order.contains(&m) {
                continue;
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
            let names: Rc<[Atom]> = r.info.env_names.clone().into();
            let flags: Rc<[u8]> = r.info.env_flags.clone().into();
            let slots = flags
                .iter()
                .map(|f| {
                    if f & 2 != 0 {
                        Val::EMPTY
                    } else {
                        Val::UNDEFINED
                    }
                })
                .collect();
            let env = self.heap.alloc_env(Env {
                slots,
                parent: None,
                names: Some(names),
                with_object: None,
                extra_vars: None,
                consts: Some(flags),
                var_scope: true,
                module: Some(u32::try_from(m).unwrap_or(u32::MAX)),
            });
            self.modules.records[m].env = Some(env);
        }
        for &m in &order {
            if !matches!(self.modules.records[m].status, Status::Unlinked) {
                continue;
            }
            let indirect = self.modules.records[m].info.indirect_exports.clone();
            for (ex, _, _) in indirect {
                match self.resolve_export(m, ex, &mut Vec::new()) {
                    Resolution::NotFound | Resolution::Ambiguous => {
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
                            let s = self.atoms.debug_name(n);
                            let mname = self.modules.records[target].name.clone();
                            return Err(
                                self.module_error(&format!("module '{mname}' has no export '{s}'"))
                            );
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

    /// Evaluates a linked module and its dependencies (post-order).
    fn evaluate(&mut self, m: usize) -> JsResult<()> {
        match &self.modules.records[m].status {
            Status::Evaluated | Status::Evaluating => return Ok(()),
            Status::Errored(e) => return Err(Throw::Value(e.clone())),
            _ => {}
        }
        self.modules.records[m].status = Status::Evaluating;
        let deps = self.modules.records[m].requested.clone();
        for d in deps {
            if let Err(e) = self.evaluate(d) {
                if let Throw::Value(v) = &e {
                    self.modules.records[m].status = Status::Errored(v.clone());
                }
                return Err(e);
            }
        }
        let code = self.modules.records[m].code.clone();
        let env = self.modules.records[m].env;
        let r = self.run_module_body(code, env);
        match &r {
            Ok(()) => self.modules.records[m].status = Status::Evaluated,
            Err(Throw::Value(v)) => self.modules.records[m].status = Status::Errored(v.clone()),
            Err(_) => {}
        }
        r
    }

    fn run_module_body(&mut self, code: Rc<FunctionCode>, env: Option<Gc>) -> JsResult<()> {
        let is_async = code.is_async;
        let base = self.stack.len();
        self.stack
            .resize(base + code.num_regs as usize, Val::UNDEFINED);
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
            args: Box::default(),
            ret: Ret::Native,
            coroutine: None,
            async_promise: promise,
            construct: false,
            realm: self.realm,
        });
        self.run(None)?;
        if let Some(p) = promise {
            // Top-level await: drain jobs until the body settles.
            loop {
                let state = match &self.heap.obj(p).kind {
                    ObjectKind::Promise(d) => d.state.clone(),
                    _ => PromiseState::Fulfilled(Value::Undefined),
                };
                match state {
                    PromiseState::Fulfilled(_) => break,
                    PromiseState::Rejected(e) => return Err(Throw::Value(e)),
                    PromiseState::Pending { .. } => {
                        if !self.run_one_job()? {
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Evaluates source text as a module named `name`.
    ///
    /// # Errors
    ///
    /// * Syntax, link (unresolvable imports) or evaluation errors.
    pub fn eval_module(&mut self, source: &str, name: &str) -> Result<Value, JsError> {
        self.enter_host_call();
        let m = self.load_module(name, source)?;
        if let Err(t) = self.link(m) {
            return Err(self.js_error_from(t));
        }
        match self.evaluate(m) {
            Ok(()) => Ok(Value::Undefined),
            Err(t) => Err(self.js_error_from(t)),
        }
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
        let url = Value::string_in(&self.modules.records[m].name, &mut self.heap);
        let k = self.atoms.key_str("url");
        self.define_value(g, k, url, crate::shape::WEC);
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

    pub(crate) fn dynamic_import(&mut self, specifier: &Value, code: &FunctionCode) -> Value {
        let p = self.new_promise_object();
        let spec = match self.to_string(specifier) {
            Ok(s) => s,
            Err(Throw::Value(e)) => {
                self.reject_promise(p, e);
                return Value::Object(p);
            }
            Err(_) => return Value::Object(p),
        };
        let referrer = match self.current_module() {
            Some(m) => self.modules.records[m].name.clone(),
            None => code.script_name.clone(),
        };
        let string_value = Value::string_in(&referrer, &mut self.heap);
        let job = self.native_fn_with(
            "",
            0,
            NativeImpl::Builtin(dynamic_import_job),
            false,
            vec![Value::Object(p), Value::String(spec), string_value],
        );
        self.enqueue_job(super::Job::Callback(Value::Object(job), Vec::new()));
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
    let loaded = rt.module_loader.as_mut().map_or_else(
        || Err(format!("no module loader for '{spec}'")),
        |l| l(&spec, &referrer),
    );
    let result = match loaded {
        Err(m) => Err(rt.loader_error(&m)),
        Ok((name, src)) => match rt.load_module(&name, &src) {
            Err(JsError::Syntax(e)) => {
                let sp = rt.intrinsics.syntax_error_prototype;
                Err(Throw::Value(rt.make_error(sp, &e.message)))
            }
            Err(JsError::Thrown { value, .. }) => Err(Throw::Value(value)),
            Err(JsError::Terminated(t)) => return Err(Throw::Terminate(t)),
            Ok(m) => rt
                .link(m)
                .and_then(|()| rt.evaluate(m))
                .map(|()| Value::Object(rt.namespace_of(m))),
        },
    };
    match result {
        Ok(ns) => rt.resolve_promise_value(p, ns),
        Err(Throw::Value(e)) => rt.reject_promise(p, e),
        Err(t) => return Err(t),
    }
    Ok(Value::Undefined)
}
