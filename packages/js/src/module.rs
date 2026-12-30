//! ES module records produced by the compiler and namespace object data.

use std::rc::Rc;

use crate::bytecode::FunctionCode;
use crate::value::{Atom, Gc, JsResult, Value};
use crate::{Realm, Runtime};

/// Finds modules in two steps, so that a module that is there already is not read again for each
/// import of it (see [`Runtime::set_module_host`](crate::Runtime::set_module_host)).
pub trait ModuleHost {
    /// The name of the module that `referrer` imports as `specifier`.
    ///
    /// # Errors
    ///
    /// * There is none: what the import throws.
    fn resolve(
        &mut self,
        realm: Realm,
        specifier: &str,
        referrer: &str,
    ) -> Result<String, ModuleFailure>;

    /// The module to load for one that imports only `names` from the module `name`: that one,
    /// or another that has them, which spares the host to make the others.
    fn narrow(&mut self, name: String, names: &[String]) -> String {
        let _ = names;
        name
    }

    /// Checks the attributes of an import of the module `name` by `referrer`
    /// (`with { key: "value" }`). Not asked for imports without.
    ///
    /// # Errors
    ///
    /// * The module may not be imported with them: what the import throws.
    fn check(
        &mut self,
        name: &str,
        attributes: &[(Rc<str>, Rc<str>)],
        referrer: &str,
    ) -> Result<(), ModuleFailure> {
        let _ = (name, attributes, referrer);
        Ok(())
    }

    /// The source of the module `name`, which `referrer` is the first to import. Another import
    /// asks again if the module or what it imports cannot be loaded.
    ///
    /// # Errors
    ///
    /// * It cannot be had: what the import throws.
    fn fetch(&mut self, realm: Realm, name: &str, referrer: &str) -> Result<String, ModuleFailure>;

    /// Whether the module `name` and what it imports can be had without waiting. An `import()`
    /// of one that cannot waits beside the page until the host asks for another try
    /// ([`Runtime::retry_imports`](crate::Runtime::retry_imports)); the default never lets one
    /// wait.
    fn is_ready(&mut self, realm: Realm, name: &str) -> bool {
        let _ = (realm, name);
        true
    }
}

/// What is asked instead of the [`ModuleHost`] while there is one, by functions that may run
/// scripts (see [`Runtime::set_module_hooks`](crate::Runtime::set_module_hooks)).
pub trait ModuleHooks {
    /// The name of the module that `referrer` imports as `specifier`, and what else it is known
    /// by: modules with the same name and another second text are different ones.
    ///
    /// # Errors
    ///
    /// * What the import throws.
    fn resolve(
        &self,
        rt: &mut Runtime,
        specifier: &str,
        attributes: &[(Rc<str>, Rc<str>)],
        referrer: &str,
    ) -> JsResult<(String, String)>;

    /// The source of the module that was resolved last.
    ///
    /// # Errors
    ///
    /// * What the import throws.
    fn fetch(&self, rt: &mut Runtime, name: &str, referrer: &str) -> JsResult<String>;
}

/// The error an import throws when its module cannot be found or read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleFailure {
    /// The class: `Error`, `TypeError` or `SyntaxError`.
    pub class: &'static str,
    /// Its message.
    pub message: String,
    /// Its `code` property, if it gets one.
    pub code: Option<&'static str>,
}

/// What became of a module that had to run at once (see
/// [`Runtime::run_module_now`](crate::Runtime::run_module_now)).
#[derive(Debug, Clone)]
pub enum RunNow {
    /// It ran, now or before: its namespace.
    Done(Value),
    /// It cannot, and nothing of it ran: this module, which it imports or is, has a top-level
    /// `await`.
    Waits(String),
    /// It cannot, and nothing of it ran: this module, which it imports or is, runs already.
    Running {
        /// The module that runs.
        module: String,
        /// The module that imports it; `None` if it is the one asked for.
        importer: Option<String>,
    },
}

/// What stands after `with` in an import: keys and values.
pub(crate) type Attributes = Rc<[(Rc<str>, Rc<str>)]>;

/// How a runtime finds modules.
pub(crate) enum Loader {
    /// Finds and reads in one step. Failures are `TypeError`s, as HTML reports those of fetches.
    Whole(crate::runtime::RealmModuleLoader),
    Steps(Box<dyn ModuleHost>),
}

/// A namespace binding: a live environment slot or a fixed value.
#[derive(Debug, Clone)]
pub enum NsBinding {
    /// An environment slot of the module (or of a module it re-exports from).
    Slot(Gc, u32),
    /// A value (for namespace re-exports).
    Value(Value),
}

/// Module namespace object data.
#[derive(Debug, Clone, Default)]
pub struct NamespaceData {
    /// The module environment.
    pub env: Option<Gc>,
    /// Exported names in sorted order with their bindings.
    pub bindings: Vec<(Atom, NsBinding)>,
}

/// Static module records extracted at compile time.
#[derive(Debug, Clone, Default)]
pub struct ModuleInfo {
    /// Environment slot names.
    pub env_names: Vec<Atom>,
    /// Environment slot flags (bit 0 const, bit 1 lexical).
    pub env_flags: Vec<u8>,
    /// Module specifiers in source order (deduplicated, but one with other attributes counts as
    /// another).
    pub requests: Vec<Rc<str>>,
    /// The attributes of those requests (by index) that have any.
    pub attributes: Vec<(usize, Attributes)>,
    /// Import bindings: (request index, imported name or `None` for a namespace import).
    pub imports: Vec<(usize, Option<Atom>)>,
    /// Local exports: (exported name, local binding name).
    pub local_exports: Vec<(Atom, Atom)>,
    /// Indirect exports: (exported name, request index, imported name or `None` for `* as`).
    pub indirect_exports: Vec<(Atom, usize, Option<Atom>)>,
    /// `export * from` request indices.
    pub star_exports: Vec<usize>,
    /// Hoisted function declarations: (environment slot, code).
    /// Each is the module's own instance of the code (see [`FunctionCode`]): modules keep
    /// their code to themselves.
    pub functions: Vec<(u16, Rc<FunctionCode>)>,
    /// The body uses top-level `await`.
    pub has_tla: bool,
}

impl ModuleInfo {
    /// The attributes of the request `index`.
    pub(crate) fn attributes_of(&self, index: usize) -> Option<&Attributes> {
        let mut all = self.attributes.iter();
        all.find_map(|(request, all)| (*request == index).then_some(all))
    }

    /// What the module imports by name from its request `index`; `None` if that can be all.
    pub(crate) fn names_from(&self, index: usize) -> Option<Vec<Atom>> {
        if self.star_exports.contains(&index) {
            return None;
        }
        let imports = self.imports.iter().map(|(request, name)| (request, name));
        let exports = self
            .indirect_exports
            .iter()
            .map(|(_, request, name)| (request, name));
        let all = imports.chain(exports);
        all.filter(|(request, _)| **request == index)
            .map(|(_, name)| *name)
            .collect()
    }
}
