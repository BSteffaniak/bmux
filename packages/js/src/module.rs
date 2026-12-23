//! ES module records produced by the compiler and namespace object data.

use std::rc::Rc;

use crate::bytecode::FunctionCode;
use crate::value::{Atom, Gc, Value};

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
    /// Module specifiers in source order (deduplicated).
    pub requests: Vec<Rc<str>>,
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
