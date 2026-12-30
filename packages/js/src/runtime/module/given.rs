//! Modules that the host gives the engine one by one, and connects with each other itself, as
//! Node's `vm.SourceTextModule` and `vm.SyntheticModule`. Nothing finds them by a name, and those
//! of a context are gone with it.

use std::rc::Rc;
use std::sync::Arc;

use super::{ImportBinding, ModuleRecord, Status};
use crate::bytecode::{FunctionCode, Placement};
use crate::compiler::Compiler;
use crate::module::{Attributes, ModuleInfo};
use crate::parser::{ParseOptions, parse};
use crate::runtime::{JsError, Realm, Runtime};
use crate::value::{JsResult, Throw, Val, Value};

/// A module that the host gave the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GivenModule(usize);

impl GivenModule {
    /// A number for it, from which [`Self::from_index`] makes it again.
    #[must_use]
    pub const fn index(self) -> usize {
        self.0
    }

    /// The module with that number. One that there is not is like one that imports and exports
    /// nothing.
    #[must_use]
    pub const fn from_index(index: usize) -> Self {
        Self(index)
    }
}

/// How far a [`GivenModule`] is.
#[derive(Debug, Clone)]
pub enum GivenState {
    /// Not all it imports, itself or through others, was linked.
    Unlinked,
    /// It can run.
    Linked,
    /// It runs.
    Evaluating,
    /// It ran, or waits at a top-level `await`.
    Evaluated,
    /// It, or what it imports, threw this.
    Failed(Value),
}

/// What a module of the host imports: a specifier, and the attributes after `with`.
pub type Request = (Rc<str>, Vec<(Rc<str>, Rc<str>)>);

impl Runtime {
    /// Compiles a module in the current realm. `placement` may name a referrer, by which the
    /// import hook ([`Runtime::set_import_hook`]) and the hook for `import.meta`
    /// ([`Runtime::set_import_meta_hook`]) know it instead of by `name`; its `import.meta` has no
    /// `url`.
    ///
    /// # Errors
    ///
    /// * Syntax errors.
    pub fn give_module(
        &mut self,
        source: &str,
        name: &str,
        placement: Option<Arc<Placement>>,
    ) -> Result<GivenModule, JsError> {
        self.enter_host_call();
        let (code, info) = self.compile_given(source, name, placement)?;
        self.note_code(&code);
        Ok(self.record_given(name, code, info, None))
    }

    /// A module in the current realm that exports `names`, whose values
    /// [`Runtime::set_module_export`] sets. `steps` is called without arguments when it is to run.
    ///
    /// # Errors
    ///
    /// * None that a script could cause.
    pub fn give_synthetic_module(
        &mut self,
        names: &[&str],
        name: &str,
        steps: &Value,
    ) -> Result<GivenModule, JsError> {
        self.enter_host_call();
        self.scratch.push(steps.clone());
        let (code, mut info) = self.compile_given("", name, None)?;
        for name in names {
            let name = self.atoms.intern_str(name);
            info.env_names.push(name);
            info.env_flags.push(0);
            info.local_exports.push((name, name));
        }
        let module = self.record_given(name, code, info, Some(steps.clone()));
        // Its exports can be set at once.
        self.instantiate_module(module)?;
        Ok(module)
    }

    fn compile_given(
        &mut self,
        source: &str,
        name: &str,
        placement: Option<Arc<Placement>>,
    ) -> Result<(Rc<FunctionCode>, ModuleInfo), JsError> {
        let arena = self.take_arena();
        let options = ParseOptions {
            module: true,
            lazy: true,
            ..ParseOptions::default()
        };
        let compiled = parse(source, &arena, options).and_then(|program| {
            let (text, name) = (Arc::from(source), Arc::from(name));
            Compiler::placed(&mut self.atoms, &arena, source, text, name, placement)
                .compile_module(&program)
                .map(|(code, info)| (FunctionCode::new(code), info))
        });
        self.put_arena(arena);
        compiled.map_err(Self::compile_failure)
    }

    fn record_given(
        &mut self,
        name: &str,
        code: Rc<FunctionCode>,
        info: ModuleInfo,
        steps: Option<Value>,
    ) -> GivenModule {
        let index = match self.modules.free.pop() {
            Some(index) => index,
            None => self.modules.records.len(),
        };
        // One that imports nothing waits for nothing.
        let status = if info.requests.is_empty() {
            Status::Unlinked
        } else {
            Status::Loading
        };
        let record = ModuleRecord {
            is_given: true,
            status,
            steps,
            imports: vec![ImportBinding::Unresolved; info.imports.len()],
            ..ModuleRecord::new(self.realm, index, Rc::from(name), code, info)
        };
        if index == self.modules.records.len() {
            self.modules.records.push(record);
        } else {
            self.modules.records[index] = record;
        }
        GivenModule(index)
    }

    fn given(&self, module: GivenModule) -> Option<&ModuleRecord> {
        let record = self.modules.records.get(module.0);
        record.filter(|record| record.is_given)
    }

    /// What the module imports, each once, in the order of its text.
    #[must_use]
    pub fn module_requests(&self, module: GivenModule) -> Vec<Request> {
        let info = self.given(module).map(|record| &record.info);
        let requests = info.iter().flat_map(|info| {
            let requests = info.requests.iter().enumerate();
            requests.map(|(at, request)| {
                let attributes: Option<&Attributes> = info.attributes_of(at);
                let attributes = attributes.map(|all| all.to_vec()).unwrap_or_default();
                (Rc::clone(request), attributes)
            })
        });
        requests.collect()
    }

    /// The name that the host gave it.
    #[must_use]
    pub fn module_name(&self, module: GivenModule) -> &str {
        self.given(module).map_or("", |record| &record.name)
    }

    /// Whether the module itself has a top-level `await`.
    #[must_use]
    pub fn module_awaits(&self, module: GivenModule) -> bool {
        self.given(module).is_some_and(|record| record.info.has_tla)
    }

    /// Whether the module, or one that it imports itself or through others, has a top-level
    /// `await`.
    #[must_use]
    pub fn module_graph_awaits(&self, module: GivenModule) -> bool {
        self.given(module).is_some()
            && self
                .reachable(module.0)
                .into_iter()
                .any(|m| self.modules.records[m].info.has_tla)
    }

    /// Says what the module imports: a module for each of [`Runtime::module_requests`]. All have
    /// to be of its realm.
    ///
    /// # Panics
    ///
    /// * There are more or fewer, or some are of other realms.
    pub fn connect_module(&mut self, module: GivenModule, imported: &[GivenModule]) {
        let Some(record) = self.given(module) else {
            return;
        };
        assert_eq!(record.info.requests.len(), imported.len());
        let is_near = |one: &GivenModule| self.given(*one).map(|one| one.realm);
        assert!(
            imported
                .iter()
                .all(|one| is_near(one) == Some(record.realm))
        );
        let record = &mut self.modules.records[module.0];
        if matches!(record.status, Status::Loading | Status::Unlinked) {
            record.requested = imported.iter().map(|one| one.0).collect();
            record.status = Status::Unlinked;
        }
    }

    /// The first module of those that the module reaches of which nobody said what it imports
    /// ([`Runtime::connect_module`]).
    #[must_use]
    pub fn unconnected_module(&self, module: GivenModule) -> Option<GivenModule> {
        self.given(module)?;
        let mut reached = self.reachable(module.0).into_iter();
        reached
            .find(|m| self.modules.records[*m].status == Status::Loading)
            .map(GivenModule)
    }

    fn reachable(&self, root: usize) -> Vec<usize> {
        let mut seen = std::collections::BTreeSet::from([root]);
        let mut all = vec![root];
        let mut at = 0;
        while let Some(&m) = all.get(at) {
            at += 1;
            for &next in &self.modules.records[m].requested {
                if seen.insert(next) {
                    all.push(next);
                }
            }
        }
        all
    }

    /// Finds what the module, and all that it imports, import from each other.
    ///
    /// # Errors
    ///
    /// * One does not export what another imports from it, or is not connected yet.
    pub fn instantiate_module(&mut self, module: GivenModule) -> Result<(), JsError> {
        self.enter_host_call();
        let Some(realm) = self.given(module).map(|record| record.realm) else {
            return Ok(());
        };
        let linked = self.with_realm(Realm::from_index(realm), |rt| rt.link(module.0));
        linked.map_err(|throw| self.js_error_from(throw))
    }

    /// Runs the module, which is linked, and what it imports, unless they ran before. The
    /// promise of its end: each time the same.
    ///
    /// # Errors
    ///
    /// * Terminations. [`Runtime::fail_stopped_modules`] then says why those that ran have ended.
    pub fn evaluate_module(&mut self, module: GivenModule) -> Result<Value, JsError> {
        self.enter_host_call();
        let Some(realm) = self.given(module).map(|record| record.realm) else {
            return Ok(Value::Undefined);
        };
        let ran = self.with_realm(Realm::from_index(realm), |rt| rt.evaluate(module.0));
        ran.map(Value::Object)
            .map_err(|throw| self.js_error_from(throw))
    }

    /// Makes `error` what the modules threw that the last termination stopped.
    pub fn fail_stopped_modules(&mut self, error: &Value) {
        for m in std::mem::take(&mut self.modules.stopped) {
            if let Some(record) = self.modules.records.get_mut(m) {
                record.status = Status::Evaluated;
                record.error = Some(error.clone());
                record.cycle_root = m;
                // Its promise never ends. Who asks again gets another, which the error ends.
                record.top_level = None;
            }
        }
    }

    /// How far the module is.
    #[must_use]
    pub fn module_state(&self, module: GivenModule) -> GivenState {
        let Some(record) = self.given(module) else {
            return GivenState::Unlinked;
        };
        match record.status {
            Status::Loading | Status::Unlinked => GivenState::Unlinked,
            Status::Linked => GivenState::Linked,
            Status::Evaluating => GivenState::Evaluating,
            Status::EvaluatingAsync | Status::Evaluated => {
                let error = self.modules.records[record.cycle_root].error.as_ref();
                let error = record.error.as_ref().or(error);
                error.map_or(GivenState::Evaluated, |error| {
                    GivenState::Failed(error.clone())
                })
            }
        }
    }

    /// The namespace object of a module that is linked.
    ///
    /// # Panics
    ///
    /// * It is not.
    #[must_use]
    pub fn module_namespace(&mut self, module: GivenModule) -> Value {
        let Some(record) = self.given(module) else {
            return Value::Undefined;
        };
        assert!(record.env.is_some(), "the module is not linked");
        let namespace = Value::Object(self.namespace_of(module.0));
        self.scratch.push(namespace.clone());
        namespace
    }

    /// Sets the value of an export of a synthetic module. Whether it has one of that name.
    pub fn set_module_export(&mut self, module: GivenModule, name: &str, value: &Value) -> bool {
        let Some(record) = self.given(module).filter(|record| record.steps.is_some()) else {
            return false;
        };
        let env = record.env;
        let name = self.atoms.intern_str(name);
        let names = &self.modules.records[module.0].info.env_names;
        let (Some(env), Some(slot)) = (env, names.iter().position(|one| *one == name)) else {
            return false;
        };
        let value = Val::from(value.clone());
        let env = self.heap.env_mut_storing(env, &value);
        env.slots[slot] = value;
        true
    }

    /// Runs the steps of a synthetic module.
    pub(super) fn run_steps(&mut self, steps: &Value) -> JsResult<()> {
        self.call(steps, &Value::Undefined, &[]).map(|_| ())
    }

    /// What the import hook makes of `import(specifier)` in `referrer`, if it answers for that.
    pub(super) fn hooked_import(
        &mut self,
        specifier: &str,
        attributes: Option<&Attributes>,
        referrer: &str,
    ) -> Option<Result<Value, Throw>> {
        let hook = self.modules.import_hook.clone()?;
        let attributes = attributes.map_or(&[][..], |all| all);
        hook(self, specifier, attributes, referrer).transpose()
    }
}
