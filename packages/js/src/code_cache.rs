//! Compiled code as bytes: scripts compiled once can be evaluated again (in any runtime)
//! without parsing or compiling.
//!
//! The encoding is private to this crate version and carries no source text: the source is
//! supplied again on load (it backs `Function.prototype.toString` and error positions).
//! Atoms (property and binding names) are written as strings in a table at the end and
//! interned again on load, so the bytes do not depend on the runtime that compiled them.
//! Inline caches start empty.
//!
//! Each compiled function is written as a header (what a closure over it needs before it
//! runs: name, length, kind, flags, span, register and feedback sizes) and a length-prefixed
//! body (code, names, constants, handlers, positions). Loading decodes the script's own body
//! and leaves each nested function a placeholder holding its body's place in the bytes
//! ([`CachedBody`]): the body is decoded, and verified, on the function's first call, so a
//! page pays only for the functions it runs.
//!
//! Bytes loaded from a code cache ([`deserialize_shared`]) are the same buffer in every runtime
//! of the process that loads them, and a body's checks depend on its bytes alone. So the
//! process keeps, per buffer and body offset, what a body was checked to be ([`Checked`]: the
//! verifier's verdict, the environments its code reaches around itself, its instruction and
//! position bytes). The first load of a body decodes and verifies it; later loads, in any
//! runtime, decode only what is theirs (names as their atoms, constants, nested functions'
//! placeholders), compare its name table and constant kinds with what was checked, and run
//! the same instruction bytes. Bytes that fail a check are never recorded.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use crate::ast::FunctionKind;
use crate::atoms::Atoms;
use crate::bigint::BigInt;
use crate::bytecode::TemplateStrings;
use crate::bytecode::{ARC, allocated};
use crate::bytecode::{
    ClassDesc, Code, Const, FunctionCode, GlobalDecls, Handler, LazyCode, OuterNames, OuterRef,
    Reader, ScopeDesc, ThisMode,
};
use crate::compiler::BindKind;
use crate::module::ModuleInfo;
use crate::string::ConstStr;
use crate::value::Atom;

/// The format version written first; bytes with another version are rejected.
const VERSION: u32 = 18;

struct Writer<'a> {
    out: Vec<u8>,
    atoms: &'a Atoms,
    table: BTreeMap<Atom, u32>,
    /// The table's atoms in index order (their text is written at the end).
    strings: Vec<Atom>,
    /// A placeholder's cached body did not decode: the code is not written at all.
    failed: bool,
    /// The bytes whose atom table seeded this writer's (same indices), with that table: an
    /// undecoded placeholder from them is copied as it is, without decoding it.
    verbatim: Option<Seed>,
    /// Bodies written that this process checked before (copied as they were, or written from
    /// code decoded and checked), by the offset of their function's encoding.
    checked: Vec<(usize, Arc<Checked>)>,
}

/// Code-cache bytes and their atom table (see [`Writer::seed`]): the load they came from.
type Seed = Arc<Origin>;

/// What every placeholder from one load of code-cache bytes shares.
struct Origin {
    /// The bytes.
    blob: Arc<[u8]>,
    /// The bytes' atom table, interned in the runtime that loaded them (the same ids in every
    /// runtime that shares the load's code, see [`deserialize_shared`]).
    atoms: Arc<[Atom]>,
    /// The script with its source, and without (for functions written without one).
    script: Arc<crate::bytecode::Script>,
    bare: Arc<crate::bytecode::Script>,
    /// The bytes' bodies checked so far in this process, when the bytes are shared between
    /// runtimes (a code cache's).
    bodies: Option<BlobTable>,
    /// The bytes the load's tree takes ([`Code::allocated_bytes`]), growing as bodies are
    /// decoded: what keeping it costs ([`KeptCode::bytes`]).
    decoded: std::sync::atomic::AtomicUsize,
}

/// What the process holds for one buffer of shared code-cache bytes besides the bytes, for the
/// code cache that keeps them to hold and count with them
/// ([`crate::ModuleCodeCache::keep_code`]).
///
/// That is what its bodies were checked to be, which lives as long as the bytes do, and a
/// script's tree of decoded code, which lives as long as this or a runtime running it: while
/// kept, a later load whose names intern to the same atom ids runs it instead of decoding its
/// own (see [`deserialize_shared`]), even when every runtime that ran it is gone.
pub struct KeptCode {
    /// The script's top level and the load it came from.
    tree: Option<(Arc<Code>, Arc<Origin>)>,
    bodies: BlobTable,
}

impl std::fmt::Debug for KeptCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeptCode")
            .field("bytes", &self.bytes())
            .field("tree", &self.tree.is_some())
            .finish_non_exhaustive()
    }
}

impl KeptCode {
    /// What the process holds for `bytes`, without a tree of code.
    #[must_use]
    pub fn of_bytes(bytes: &Arc<[u8]>) -> Self {
        Self {
            tree: None,
            bodies: bodies_of(bytes),
        }
    }

    /// What the process holds for `bytes`, with the tree `code` (a script loaded from them) is.
    #[must_use]
    pub fn of_script(bytes: &Arc<[u8]>, code: &FunctionCode) -> Self {
        let mut kept = Self::of_bytes(bytes);
        let top = code.shared();
        let trees = lock(&kept.bodies.trees);
        let origin = trees
            .iter()
            .find(|(c, _)| std::ptr::eq(c.as_ptr(), Arc::as_ptr(&top)))
            .and_then(|(_, o)| o.upgrade());
        drop(trees);
        kept.tree = origin.map(|origin| (top, origin));
        kept
    }

    /// The bytes it takes now, allocator rounding included. The tree grows as runtimes decode
    /// more of its bodies, so a cache counts it again ([`crate::ModuleCodeCache::code_grew`]).
    #[must_use]
    pub fn bytes(&self) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        self.bodies.allocated.load(Relaxed)
            + self
                .tree
                .as_ref()
                .map_or(0, |(_, origin)| origin.decoded.load(Relaxed))
    }

    /// The script's top level, when a tree is kept.
    #[must_use]
    pub fn code(&self) -> Option<&Arc<Code>> {
        self.tree.as_ref().map(|(top, _)| top)
    }

    /// The same without the tree (what stays as long as the bytes do).
    #[must_use]
    pub fn without_code(&self) -> Self {
        Self {
            tree: None,
            bodies: self.bodies.clone(),
        }
    }
}

/// Where a function's body is in the code-cache bytes it was loaded from, decoded on the
/// function's first call (see the module docs).
pub struct CachedBody {
    /// The load (bytes, atoms, script) every placeholder from it shares.
    origin: Arc<Origin>,
    /// The function's encoding: `blob[start..end]`.
    start: usize,
    end: usize,
}

impl std::fmt::Debug for CachedBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedBody")
            .field("start", &self.start)
            .field("end", &self.end)
            .finish_non_exhaustive()
    }
}

impl CachedBody {
    /// The function, decoded and verified (its own nested functions stay placeholders), with
    /// what its encoding was checked to need; `None` when the bytes are damaged.
    #[must_use]
    pub fn decode(&self) -> Option<(Arc<Code>, Arc<Checked>)> {
        let mut r = Reader::new(self.origin.blob.get(..self.end)?);
        r.take(self.start)?;
        let mut l = Loader {
            r,
            origin: Arc::clone(&self.origin),
            checked: None,
            scratch: Vec::new(),
        };
        let f = l.function(true)?;
        (l.r.done() && f.lazy.is_none()).then_some(())?;
        Some((f, l.checked?))
    }
}

/// What a function body's encoding was checked to be, from its bytes alone.
///
/// That is the bytecode verifier's verdict and the environments the code reaches around
/// itself. Bytes a code cache shares between runtimes are checked once per process; every runtime that loads
/// them runs the same instruction and position bytes (J5).
#[derive(Debug)]
pub struct Checked {
    /// The instructions.
    code: Arc<[u8]>,
    /// The source positions.
    positions: crate::bytecode::Positions,
    /// The length of the name table the instructions were checked against.
    names: usize,
    /// The kinds of the constants (their tags in the bytes) they were checked against.
    kinds: Box<[u8]>,
    /// What the code needs of the environments around its closures.
    needs: crate::bytecode::verify::EnvNeeds,
    /// The frame the instructions were checked against: register and parameter register
    /// counts and inline cache site counts (properties, globals).
    frame: [u32; 4],
    /// The exception handlers they were checked against.
    handlers: Box<[Handler]>,
}

impl Checked {
    /// By depth from a closure's environment, the slot count each enclosing environment must
    /// at least have (see [`crate::bytecode::verify::EnvNeeds`]).
    #[must_use]
    pub fn needs(&self) -> &[u32] {
        &self.needs
    }

    /// The bytes it takes in the process's table of checked bodies.
    fn allocated_bytes(&self) -> usize {
        // Its place in the table: a key and a pointer, in nodes about two thirds full.
        const SLOT: usize = 24;
        SLOT + allocated(ARC + std::mem::size_of::<Self>())
            + allocated(ARC + self.code.len())
            + allocated(ARC + self.positions.bytes().len())
            + allocated(self.kinds.len())
            + allocated(std::mem::size_of_val(&*self.needs))
            + allocated(std::mem::size_of_val(&*self.handlers))
    }
}

/// The bodies of one code-cache byte buffer checked so far in this process, by the offset of
/// their function's encoding.
struct BlobBodies {
    /// The buffer (weak: the cache that holds it decides how long it lives; while this entry
    /// exists, its address cannot be reused by other bytes).
    bytes: std::sync::Weak<[u8]>,
    bodies: Mutex<BTreeMap<usize, Arc<Checked>>>,
    /// The bytes `bodies` takes.
    allocated: std::sync::atomic::AtomicUsize,
    /// The script's trees of functions loads of the buffer made, with those loads, the latest
    /// last (weak: the runtimes running one, and whoever keeps it for later ones, decide how
    /// long it lives). Loads whose names have other atom ids make trees of their own.
    trees: Mutex<Vec<(std::sync::Weak<Code>, std::sync::Weak<Origin>)>>,
}

/// A hold on the process's table of a buffer. The table goes with the buffer as soon as the
/// last hold on it does (not only on the next load of some bytes): its weak reference keeps
/// the buffer's allocation. A holder of the buffer declares this after it.
#[derive(Clone)]
struct BlobTable(Arc<BlobBodies>);

impl std::ops::Deref for BlobTable {
    type Target = BlobBodies;

    fn deref(&self) -> &BlobBodies {
        &self.0
    }
}

impl Drop for BlobTable {
    fn drop(&mut self) {
        if self.0.bytes.strong_count() > 0 {
            return;
        }
        let key = self.0.bytes.as_ptr().cast::<u8>().addr();
        let mut blobs = lock(&BLOBS);
        let gone = blobs.get(&key).is_some_and(|b| Arc::ptr_eq(b, &self.0));
        let table = gone.then(|| blobs.remove(&key));
        drop(blobs);
        drop(table);
    }
}

/// The most trees of one buffer later loads look through.
const MAX_TREES: usize = 4;

impl BlobBodies {
    fn get(&self, start: usize) -> Option<Arc<Checked>> {
        lock(&self.bodies).get(&start).cloned()
    }

    fn insert(&self, start: usize, checked: Arc<Checked>) {
        self.extend(std::iter::once((start, checked)));
    }

    fn extend(&self, checked: impl IntoIterator<Item = (usize, Arc<Checked>)>) {
        let mut allocated = 0;
        let mut bodies = lock(&self.bodies);
        for (start, checked) in checked {
            let bytes = checked.allocated_bytes();
            if bodies.insert(start, checked).is_none() {
                allocated += bytes;
            }
        }
        drop(bodies);
        self.allocated
            .fetch_add(allocated, std::sync::atomic::Ordering::Relaxed);
    }

    /// The tree an earlier load made, if it lives, when a load whose atom table interned to
    /// `atoms` with source `source` can run it.
    ///
    /// That is when the atoms are the same ids: every name in the tree is one of the table's
    /// atoms, and the same id for the same text means the same name in both runtimes (atom ids
    /// below a runtime's frozen base mean the same everywhere; ids after it are the runtime's
    /// own, and match when it interned the same texts in the same order, as copies of a realm
    /// image do). The source must be the same text, since spans index it.
    fn tree(&self, atoms: &[Atom], source: &Arc<str>) -> Option<Arc<Code>> {
        // (Not looked through under the lock: a tree whose last other reference went meanwhile
        // is freed here.)
        let trees = lock(&self.trees).clone();
        trees.iter().rev().find_map(|(code, origin)| {
            let (code, origin) = (code.upgrade()?, origin.upgrade()?);
            let same_source = origin.script.source.as_ref().is_some_and(|s| {
                Arc::ptr_eq(s, source) || (s.len() == source.len() && **s == **source)
            });
            (same_source && *origin.atoms == *atoms).then_some(code)
        })
    }

    /// Offers `code`, loaded as `origin`, to later loads (with the latest others that live: a
    /// kept tree whose atom ids no longer come up must not keep later loads from sharing).
    fn add_tree(&self, code: &Arc<Code>, origin: &Arc<Origin>) {
        let mut trees = lock(&self.trees);
        trees.retain(|(c, _)| c.strong_count() > 0);
        if trees.len() == MAX_TREES {
            trees.remove(0);
        }
        trees.push((Arc::downgrade(code), Arc::downgrade(origin)));
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Every shared code-cache byte buffer loaded in this process, by address.
static BLOBS: Mutex<BTreeMap<usize, Arc<BlobBodies>>> = Mutex::new(BTreeMap::new());

/// Loads of shared bytes that ran a tree an earlier load made.
static TREES_SHARED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many loads of shared code-cache bytes in this process ran the tree of functions an
/// earlier load made instead of decoding their own (diagnostics and tests).
#[must_use]
pub fn shared_tree_loads() -> u64 {
    TREES_SHARED.load(std::sync::atomic::Ordering::Relaxed)
}

/// The process's table of `blob`'s checked bodies. Tables of buffers that are gone are dropped
/// first; a remaining table at the same address is this buffer's, since its weak reference
/// keeps any earlier buffer's allocation (and so its address) from being reused.
fn bodies_of(blob: &Arc<[u8]>) -> BlobTable {
    let key = Arc::as_ptr(blob).cast::<u8>() as usize;
    let mut blobs = lock(&BLOBS);
    blobs.retain(|_, b| b.bytes.strong_count() > 0);
    let table = Arc::clone(blobs.entry(key).or_insert_with(|| {
        Arc::new(BlobBodies {
            bytes: Arc::downgrade(blob),
            bodies: Mutex::new(BTreeMap::new()),
            allocated: std::sync::atomic::AtomicUsize::new(0),
            trees: Mutex::new(Vec::new()),
        })
    }));
    drop(blobs);
    BlobTable(table)
}

impl Writer<'_> {
    fn u8(&mut self, v: u8) {
        self.out.push(v);
    }

    fn bool(&mut self, v: bool) {
        self.out.push(u8::from(v));
    }

    fn u16(&mut self, v: u16) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }

    fn len(&mut self, n: usize) {
        self.u32(u32::try_from(n).unwrap_or(u32::MAX));
    }

    fn units(&mut self, units: &[u16]) {
        self.len(units.len());
        for u in units {
            self.u16(*u);
        }
    }

    fn text(&mut self, s: &str) {
        self.len(s.len());
        self.out.extend_from_slice(s.as_bytes());
    }

    fn atom_index(&mut self, a: Atom) -> u32 {
        let next = u32::try_from(self.table.len()).unwrap_or(u32::MAX);
        *self.table.entry(a).or_insert_with(|| {
            self.strings.push(a);
            next
        })
    }

    fn atom(&mut self, a: Atom) {
        let i = self.atom_index(a);
        self.u32(i);
    }

    /// Writes `f`, with the runtime's instance of it when it has one: a placeholder's body is
    /// the one that runtime compiled or decoded, else one any runtime decoded, and nested
    /// functions are written through the instance's own instances of them.
    fn function(&mut self, f: &Code, inst: Option<&FunctionCode>) {
        let at = self.out.len();
        if let Some(c) = taken_body(f, inst) {
            self.function(c, Some(c));
            // Code decoded from shared bytes keeps what it was checked to be: its encoding
            // here is the same frame, instructions, names, constants and handlers.
            if let Some(body) = f.lazy.as_ref().and_then(|l| l.cached.as_ref())
                && let Some(checked) = body.origin.bodies.as_ref().and_then(|b| b.get(body.start))
            {
                self.checked.push((at, checked));
            }
            return;
        }
        if let Some(body) = f.lazy.as_ref().and_then(|l| l.cached.as_ref()) {
            // Never called here. From the bytes that seeded the atom table, its encoding is
            // copied as it is (its atom indices mean the same here); from other bytes it is
            // decoded with their atoms (once per process, see `LazyCode::decode`) and written
            // again.
            if let Some(origin) = &self.verbatim
                && Arc::ptr_eq(origin, &body.origin)
                && let Some(bytes) = origin.blob.get(body.start..body.end)
            {
                self.out.extend_from_slice(bytes);
                if let Some(checked) = origin.bodies.as_ref().and_then(|b| b.get(body.start)) {
                    self.checked.push((at, checked));
                }
                return;
            }
            match f.lazy.as_ref().and_then(|l| l.decode()) {
                Some((c, checked)) => {
                    let (c, checked) = (Arc::clone(c), Arc::clone(checked));
                    self.function(&c, None);
                    self.checked.push((at, checked));
                }
                None => self.failed = true,
            }
            return;
        }
        // The header.
        self.units(f.name.units());
        self.u32(f.length);
        self.u8(match f.kind {
            FunctionKind::Normal => 0,
            FunctionKind::Arrow => 1,
            FunctionKind::Method => 2,
            FunctionKind::Getter => 3,
            FunctionKind::Setter => 4,
            FunctionKind::ClassConstructor => 5,
            FunctionKind::DerivedConstructor => 6,
            FunctionKind::ClassInitializer => 7,
        });
        self.bool(f.is_async);
        self.bool(f.is_generator);
        self.bool(f.strict);
        self.u8(match f.this_mode {
            ThisMode::Lexical => 0,
            ThisMode::Strict => 1,
            ThisMode::Sloppy => 2,
        });
        self.u16(f.num_regs());
        self.u16(f.param_regs());
        self.u32(f.ic_props);
        self.u32(f.ic_globals);
        self.bool(f.source().is_some());
        self.u32(f.span.0);
        self.u32(f.span.1);
        self.bool(f.needs_args());
        self.bool(f.is_class_constructor);
        self.bool(f.is_derived);
        self.bool(f.is_module);
        self.bool(f.lazy.is_some());
        if let Some(l) = &f.lazy {
            // A placeholder compiled from source on its first call: no body.
            self.lazy(l);
            return;
        }
        // The body, length-prefixed so a loader can leave it for later.
        let at = self.out.len();
        self.u32(0);
        self.len(f.code().len());
        self.out.extend_from_slice(f.code());
        self.len(f.names().len());
        for a in f.names() {
            self.atom(*a);
        }
        self.len(f.consts.len());
        for (i, c) in f.consts.iter().enumerate() {
            self.konst(c, inst.and_then(|inst| inst.nested_made(i)).map(|n| &**n));
        }
        self.len(f.handlers().len());
        for h in f.handlers() {
            self.u32(h.start);
            self.u32(h.end);
            self.u32(h.target);
            self.u16(h.env_depth);
        }
        let positions = f
            .positions()
            .map_or(&[][..], crate::bytecode::Positions::bytes);
        self.len(positions.len());
        self.out.extend_from_slice(positions);
        self.len(f.param_names().len());
        for a in f.param_names() {
            self.atom(*a);
        }
        let len = u32::try_from(self.out.len() - at - 4).unwrap_or(u32::MAX);
        self.out[at..at + 4].copy_from_slice(&len.to_le_bytes());
    }

    fn lazy(&mut self, l: &LazyCode) {
        self.u32(l.offset);
        self.u16(l.ctx.bits());
        self.bool(l.outer_static_block);
        // 0 none, 1 a source range, 2 decoded text.
        match &l.binding_name {
            None => self.u8(0),
            Some(crate::bytecode::BindingName::Source { start, len }) => {
                self.u8(1);
                self.u32(*start);
                self.u32(*len);
            }
            Some(crate::bytecode::BindingName::Owned(n)) => {
                self.u8(2);
                self.text(n);
            }
        }
        self.bool(l.self_binding);
        self.outer_ref(l.outer.fallback);
        self.bool(l.outer.derived);
        self.len(l.outer.extra.len());
        for e in &l.outer.extra {
            self.text(e);
        }
        self.len(l.outer.names.len());
        for (n, r) in &l.outer.names {
            self.u32(n.start);
            self.u32(n.len);
            self.outer_ref(*r);
        }
    }

    fn outer_ref(&mut self, r: OuterRef) {
        match r {
            OuterRef::Global => self.u8(0),
            OuterRef::Dynamic => self.u8(1),
            OuterRef::Import(i) => {
                self.u8(2);
                self.u32(i);
            }
            OuterRef::Env { depth, slot, kind } => {
                self.u8(3);
                self.u16(depth);
                self.u16(slot);
                let (k, i) = match kind {
                    BindKind::Var => (0, 0),
                    BindKind::Let => (1, 0),
                    BindKind::Const => (2, 0),
                    BindKind::Class => (3, 0),
                    BindKind::FnName => (4, 0),
                    BindKind::Hidden => (5, 0),
                    BindKind::Import(i) => (6, i),
                };
                self.u8(k);
                self.u32(i);
            }
        }
    }

    /// Writes `c`; `inst` is the runtime's instance of the function it holds, if any.
    fn konst(&mut self, c: &Const, inst: Option<&FunctionCode>) {
        match c {
            Const::Number(n) => {
                self.u8(0);
                self.out.extend_from_slice(&n.to_bits().to_le_bytes());
            }
            Const::String(s) => {
                self.u8(1);
                self.units(s.units());
            }
            Const::BigInt(b) => {
                self.u8(2);
                self.text(&b.to_string_radix(16));
            }
            Const::Function(f) => {
                self.u8(3);
                self.function(f, inst);
            }
            Const::Template(t) => {
                self.u8(4);
                self.len(t.cooked.len());
                for c in &t.cooked {
                    self.bool(c.is_some());
                    if let Some(c) = c {
                        self.units(c);
                    }
                }
                self.len(t.raw.len());
                for r in &t.raw {
                    self.units(r);
                }
            }
            Const::RegExp(p, fl) => {
                self.u8(5);
                self.units(p.units());
                self.units(fl.units());
            }
            Const::Names(layout) => {
                let (names, flags) = (&layout.names, &layout.flags);
                self.u8(6);
                self.len(names.len());
                for a in names.iter() {
                    self.atom(*a);
                }
                self.len(flags.len());
                self.out.extend_from_slice(flags);
            }
            Const::Globals(g) => {
                self.u8(7);
                self.len(g.vars.len());
                for a in &g.vars {
                    self.atom(*a);
                }
                self.len(g.functions.len());
                for a in &g.functions {
                    self.atom(*a);
                }
                self.len(g.lexical.len());
                for (a, c) in &g.lexical {
                    self.atom(*a);
                    self.bool(*c);
                }
                self.bool(g.eval);
            }
            Const::Scope(d) => {
                self.u8(8);
                for b in [
                    d.strict,
                    d.new_target,
                    d.super_property,
                    d.super_call,
                    d.class_field,
                    d.this_in_env,
                    d.in_function,
                    d.in_params,
                    d.in_arrow_params,
                ] {
                    self.bool(b);
                }
                self.len(d.private_names.len());
                for n in &d.private_names {
                    self.text(n);
                }
            }
            Const::Class(c) => {
                self.u8(9);
                self.function(&c.constructor, inst);
                self.units(c.name.units());
                self.bool(c.derived);
            }
            Const::Import(i, a) => {
                self.u8(10);
                self.u32(*i);
                self.bool(a.is_some());
                if let Some(a) = a {
                    self.atom(*a);
                }
            }
        }
    }
}

impl Writer<'_> {
    fn module_info(&mut self, info: &ModuleInfo) {
        self.len(info.env_names.len());
        for a in &info.env_names {
            self.atom(*a);
        }
        self.len(info.env_flags.len());
        self.out.extend_from_slice(&info.env_flags);
        self.len(info.requests.len());
        for r in &info.requests {
            self.text(r);
        }
        self.len(info.attributes.len());
        for (request, all) in &info.attributes {
            self.len(*request);
            self.len(all.len());
            for (key, value) in &**all {
                self.text(key);
                self.text(value);
            }
        }
        self.len(info.imports.len());
        for (req, name) in &info.imports {
            self.len(*req);
            self.opt_atom(*name);
        }
        self.len(info.local_exports.len());
        for (ex, local) in &info.local_exports {
            self.atom(*ex);
            self.atom(*local);
        }
        self.len(info.indirect_exports.len());
        for (ex, req, name) in &info.indirect_exports {
            self.atom(*ex);
            self.len(*req);
            self.opt_atom(*name);
        }
        self.len(info.star_exports.len());
        for r in &info.star_exports {
            self.len(*r);
        }
        self.len(info.functions.len());
        for (slot, f) in &info.functions {
            self.u16(*slot);
            self.function(f, Some(f));
        }
        self.bool(info.has_tla);
    }

    fn opt_atom(&mut self, a: Option<Atom>) {
        self.bool(a.is_some());
        if let Some(a) = a {
            self.atom(a);
        }
    }
}

fn finish(
    code: &FunctionCode,
    atoms: &Atoms,
    info: Option<&ModuleInfo>,
) -> (Vec<u8>, Vec<(usize, Arc<Checked>)>) {
    let mut w = Writer {
        out: Vec::new(),
        atoms,
        table: BTreeMap::new(),
        strings: Vec::new(),
        failed: false,
        verbatim: None,
        checked: Vec::new(),
    };
    // Code loaded from a code cache is written again by copying the bodies nothing called
    // from those bytes, so the table starts as theirs. Their length is about the result's.
    if let Some(body) = first_cached(code, Some(code)) {
        w.seed(body);
        w.out
            .reserve_exact(body.origin.blob.len() + body.origin.blob.len() / 8);
    }
    w.u32(VERSION);
    w.bool(info.is_some());
    w.text(code.script_name());
    let top = w.out.len();
    w.function(code, Some(code));
    // A top level loaded from checked shared bytes is written from what was checked.
    if code.lazy.is_none()
        && let Some(checked) = code.script.checked.get()
    {
        w.checked.push((top, Arc::clone(checked)));
    }
    if let Some(info) = info {
        w.module_info(info);
    }
    let strings = std::mem::take(&mut w.strings);
    let at = w.out.len();
    w.len(strings.len());
    let atoms = w.atoms;
    for a in &strings {
        w.units(atoms.units(*a).unwrap_or(&[]));
    }
    w.u32(u32::try_from(at).unwrap_or(u32::MAX));
    if w.failed {
        return (Vec::new(), Vec::new());
    }
    (w.out, w.checked)
}

/// For a placeholder `f`: the runtime's instance of it when that took its body (it then
/// reads as the body).
fn taken_body<'a>(f: &Code, inst: Option<&'a FunctionCode>) -> Option<&'a FunctionCode> {
    inst.filter(|i| f.lazy.is_some() && i.taken_body().is_some())
}

/// The code-cache bytes `f`'s tree was loaded from (any of its functions left in them names
/// the load), if it was.
pub(crate) fn bytes_of(f: &FunctionCode) -> Option<Arc<[u8]>> {
    bytes_in(f, Some(f))
}

/// [`bytes_of`] for `f`, with the runtime's instance of it if any.
fn bytes_in(f: &Code, inst: Option<&FunctionCode>) -> Option<Arc<[u8]>> {
    if let Some(l) = &f.lazy {
        if let Some(body) = &l.cached {
            return Some(Arc::clone(&body.origin.blob));
        }
        return taken_body(f, inst).and_then(|c| bytes_in(c, Some(c)));
    }
    f.consts.iter().enumerate().find_map(|(i, c)| {
        let nested = inst.and_then(|inst| inst.nested_made(i)).map(|n| &**n);
        match c {
            Const::Function(g) => bytes_in(g, nested),
            Const::Class(c) => bytes_in(&c.constructor, nested),
            _ => None,
        }
    })
}

/// The first undecoded placeholder in `f`'s tree of functions (with the runtime's instance of
/// `f`, if any: what it compiled or decoded is not a placeholder there).
fn first_cached<'a>(f: &'a Code, inst: Option<&'a FunctionCode>) -> Option<&'a CachedBody> {
    if let Some(l) = &f.lazy {
        if let Some(c) = taken_body(f, inst) {
            return first_cached(c, Some(c));
        }
        if let Some((c, _)) = l.decoded.get() {
            return first_cached(c, None);
        }
        return l.cached.as_ref();
    }
    f.consts.iter().enumerate().find_map(|(i, c)| {
        let nested = inst.and_then(|inst| inst.nested_made(i)).map(|n| &**n);
        match c {
            Const::Function(g) => first_cached(g, nested),
            Const::Class(c) => first_cached(&c.constructor, nested),
            _ => None,
        }
    })
}

impl Writer<'_> {
    /// Starts the atom table as `body`'s bytes' (index for index), unless an atom repeats in
    /// it (then the table starts empty and nothing is copied).
    fn seed(&mut self, body: &CachedBody) {
        for (i, &a) in body.origin.atoms.iter().enumerate() {
            let i = u32::try_from(i).unwrap_or(u32::MAX);
            if self.table.insert(a, i).is_some() {
                self.table.clear();
                self.strings.clear();
                return;
            }
            self.strings.push(a);
        }
        self.verbatim = Some(Arc::clone(&body.origin));
    }
}

/// Serializes a compiled script (empty when a placeholder it holds could not be decoded from
/// damaged bytes: nothing to keep).
#[must_use]
pub fn serialize(code: &FunctionCode, atoms: &Atoms) -> Vec<u8> {
    finish(code, atoms, None).0
}

/// Serializes a compiled module with its static module record.
#[must_use]
pub fn serialize_module(code: &FunctionCode, info: &ModuleInfo, atoms: &Atoms) -> Vec<u8> {
    finish(code, atoms, Some(info)).0
}

/// [`serialize`] as shared bytes for a code cache that keeps this very buffer
/// ([`crate::ModuleCodeCache::store_blob`]); `None` when nothing could be written.
///
/// Bodies the process checked before (copied from shared bytes, or written from code decoded
/// from them) are recorded as checked for this buffer too, so loading it in any runtime does
/// not check them again.
#[must_use]
pub fn serialize_shared(code: &FunctionCode, atoms: &Atoms) -> Option<Arc<[u8]>> {
    shared(finish(code, atoms, None))
}

/// [`serialize_module`] as shared bytes (see [`serialize_shared`]).
#[must_use]
pub fn serialize_module_shared(
    code: &FunctionCode,
    info: &ModuleInfo,
    atoms: &Atoms,
) -> Option<Arc<[u8]>> {
    shared(finish(code, atoms, Some(info)))
}

fn shared((bytes, checked): (Vec<u8>, Vec<(usize, Arc<Checked>)>)) -> Option<Arc<[u8]>> {
    if bytes.is_empty() {
        return None;
    }
    let blob: Arc<[u8]> = bytes.into();
    if !checked.is_empty() {
        bodies_of(&blob).extend(checked);
    }
    Some(blob)
}

/// The decoded body of a function.
struct Body {
    code: Arc<[u8]>,
    names: Box<[Atom]>,
    consts: Vec<Const>,
    handlers: Vec<Handler>,
    positions: crate::bytecode::Positions,
    param_names: Vec<Atom>,
    /// The constants' kinds (their tags), when the body was not checked before.
    kinds: Vec<u8>,
}

struct Loader<'a> {
    r: Reader<'a>,
    /// The load (kept by the placeholders this makes).
    origin: Arc<Origin>,
    /// What the function decoded eagerly was checked to be.
    checked: Option<Arc<Checked>>,
    /// Code units of the string being read, reused (no allocation per string).
    scratch: Vec<u16>,
}

impl Loader<'_> {
    /// A string written as code units, as a `ConstStr` (the shared empty one when empty).
    fn const_str(&mut self) -> Option<ConstStr> {
        let n = self.len()?;
        let bytes = self.r.take(n.checked_mul(2)?)?;
        if n == 0 {
            return Some(ConstStr::empty());
        }
        self.scratch.clear();
        self.scratch.extend(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c)),
        );
        Some(ConstStr::from_slice(&self.scratch))
    }

    fn len(&mut self) -> Option<usize> {
        self.r.u32().map(|n| n as usize)
    }

    fn bool(&mut self) -> Option<bool> {
        self.r.u8().map(|b| b != 0)
    }

    fn units(&mut self) -> Option<Vec<u16>> {
        let n = self.len()?;
        let bytes = self.r.take(n.checked_mul(2)?)?;
        Some(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect(),
        )
    }

    fn text(&mut self) -> Option<String> {
        let n = self.len()?;
        String::from_utf8(self.r.take(n)?.to_vec()).ok()
    }

    fn atom(&mut self) -> Option<Atom> {
        self.origin.atoms.get(self.r.u32()? as usize).copied()
    }

    fn atoms(&mut self) -> Option<Vec<Atom>> {
        let n = self.len()?;
        (0..n).map(|_| self.atom()).collect()
    }

    /// A function: decoded when `eager`, else (when it has a body) a placeholder holding the
    /// body's place, decoded on its first call.
    #[allow(clippy::too_many_lines)] // One record, read field by field.
    fn function(&mut self, eager: bool) -> Option<Arc<Code>> {
        let start = self.r.at();
        let name = self.const_str()?;
        let length = self.r.u32()?;
        let kind = self.kind()?;
        let is_async = self.bool()?;
        let is_generator = self.bool()?;
        let strict = self.bool()?;
        let this_mode = self.this_mode()?;
        let num_regs = self.r.u16()?;
        let param_regs = self.r.u16()?;
        let (ic_props, ic_globals) = (self.r.u32()?, self.r.u32()?);
        let has_source = self.bool()?;
        let span = (self.r.u32()?, self.r.u32()?);
        // Spans index the source (`Function.prototype.toString`, lazy compilation).
        let src = self.origin.script.source.as_deref().unwrap_or("");
        if span.0 > span.1
            || !src.is_char_boundary(span.0 as usize)
            || !src.is_char_boundary(span.1 as usize)
        {
            return None;
        }
        let needs_args = self.bool()?;
        let is_class_constructor = self.bool()?;
        let is_derived = self.bool()?;
        let is_module = self.bool()?;
        let placeholder = self.bool()?;
        let mut decoded = None;
        // A body these bytes' earlier loads in the process checked already.
        let mut known = None;
        let lazy = if placeholder {
            Some(Box::new(self.lazy()?))
        } else {
            let len = self.len()?;
            let end = self.r.at().checked_add(len)?;
            if eager {
                let frame = [
                    u32::from(num_regs),
                    u32::from(param_regs),
                    ic_props,
                    ic_globals,
                ];
                // What was checked holds for this load only with the same frame.
                known = self
                    .origin
                    .bodies
                    .as_ref()
                    .and_then(|b| b.get(start))
                    .filter(|k| k.frame == frame);
                decoded = Some(self.body(known.as_deref())?);
                if self.r.at() != end {
                    return None;
                }
                None
            } else {
                self.r.take(len)?;
                Some(Box::new(LazyCode::cached(CachedBody {
                    origin: Arc::clone(&self.origin),
                    start,
                    end,
                })))
            }
        };
        let (body, consts, kinds) = match decoded {
            // Only compiled code has a body: a placeholder (from source or cached) has none.
            None => (None, Box::default(), Vec::new()),
            Some(b) => (
                Some(Box::new(crate::bytecode::Body {
                    code: b.code,
                    names: b.names,
                    extra: crate::bytecode::Extra::new(b.handlers.into(), b.param_names.into()),
                    positions: b.positions,
                })),
                b.consts.into_boxed_slice(),
                b.kinds,
            ),
        };
        let f = Code {
            name,
            body,
            consts,
            length,
            num_regs,
            param_regs,
            needs_args,
            kind,
            is_async,
            is_generator,
            strict,
            this_mode,
            ic_props,
            ic_globals,
            script: if has_source {
                self.origin.script.clone()
            } else {
                self.origin.bare.clone()
            },
            span,
            is_class_constructor,
            is_derived,
            is_module,
            lazy,
        };
        if let Some(checked) = known {
            // The same bytes, checked when they were first loaded: what the checks read (the
            // header's sizes, the name table's length and the constants' kinds) decodes the
            // same from them, and `body` compared the tables again.
            debug_assert!(crate::bytecode::verify::verify(&f).is_ok());
            self.checked = Some(checked);
        } else if f.body.is_some() {
            // Bytes from outside are checked before anything runs them.
            let full = || crate::bytecode::verify::scope_needs(&f).ok();
            let needs = match crate::bytecode::verify::verify_with_needs(&f).ok()? {
                Some(needs) => {
                    // The one-pass needs cover the full analysis's, which accepts the code.
                    debug_assert!(
                        full().is_some_and(|n| crate::bytecode::verify::covers(&needs, &n))
                    );
                    needs
                }
                None => full()?,
            };
            let checked = Arc::new(Checked {
                code: Arc::clone(&f.body.as_ref()?.code),
                positions: f.positions()?.clone(),
                names: f.names().len(),
                kinds: kinds.into_boxed_slice(),
                needs,
                frame: [
                    u32::from(f.num_regs),
                    u32::from(f.param_regs),
                    f.ic_props,
                    f.ic_globals,
                ],
                handlers: f.handlers().into(),
            });
            if let Some(b) = &self.origin.bodies {
                b.insert(start, Arc::clone(&checked));
            }
            self.checked = Some(checked);
        } else {
            crate::bytecode::verify::verify(&f).ok()?;
        }
        crate::bytecode::stats::note_function(0, f.code().len(), 0, f.meta_bytes());
        if self.origin.bodies.is_some() {
            self.origin
                .decoded
                .fetch_add(f.allocated_bytes(), std::sync::atomic::Ordering::Relaxed);
        }
        Some(Arc::new(f))
    }

    fn kind(&mut self) -> Option<FunctionKind> {
        Some(match self.r.u8()? {
            0 => FunctionKind::Normal,
            1 => FunctionKind::Arrow,
            2 => FunctionKind::Method,
            3 => FunctionKind::Getter,
            4 => FunctionKind::Setter,
            5 => FunctionKind::ClassConstructor,
            6 => FunctionKind::DerivedConstructor,
            7 => FunctionKind::ClassInitializer,
            _ => return None,
        })
    }

    fn this_mode(&mut self) -> Option<ThisMode> {
        Some(match self.r.u8()? {
            0 => ThisMode::Lexical,
            1 => ThisMode::Strict,
            2 => ThisMode::Sloppy,
            _ => return None,
        })
    }

    /// A function's body (see [`Body`]). With what an earlier load checked it to be, its
    /// instructions and positions are that load's (shared, not copied) and its name table
    /// and constants must match what was checked.
    fn body(&mut self, known: Option<&Checked>) -> Option<Body> {
        let n = self.len()?;
        let bytes = self.r.take(n)?;
        let code = match known {
            Some(k) => (k.code.len() == n).then(|| Arc::clone(&k.code))?,
            None => Arc::from(bytes),
        };
        let names = self.atoms()?.into_boxed_slice();
        let n = self.len()?;
        let mut consts = Vec::with_capacity(n.min(1 << 20));
        let mut kinds = Vec::new();
        if let Some(k) = known {
            if names.len() != k.names || n != k.kinds.len() {
                return None;
            }
        } else {
            kinds.reserve_exact(n.min(1 << 20));
        }
        for i in 0..n {
            let tag = self.r.peek()?;
            match known {
                Some(k) if k.kinds.get(i) != Some(&tag) => return None,
                Some(_) => {}
                None => kinds.push(tag),
            }
            consts.push(self.konst()?);
        }
        let n = self.len()?;
        let mut handlers = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            handlers.push(Handler {
                start: self.r.u32()?,
                end: self.r.u32()?,
                target: self.r.u32()?,
                env_depth: self.r.u16()?,
            });
        }
        if let Some(k) = known
            && (k.handlers.len() != handlers.len()
                || k.handlers.iter().zip(&handlers).any(|(a, b)| {
                    (a.start, a.end, a.target, a.env_depth)
                        != (b.start, b.end, b.target, b.env_depth)
                }))
        {
            return None;
        }
        let n = self.len()?;
        let bytes = self.r.take(n)?;
        let positions = match known {
            Some(k) => (k.positions.bytes().len() == n).then(|| k.positions.clone())?,
            None => crate::bytecode::Positions::from_bytes(bytes)?,
        };
        let param_names = self.atoms()?;
        Some(Body {
            code,
            names,
            consts,
            handlers,
            positions,
            param_names,
            kinds,
        })
    }

    fn lazy(&mut self) -> Option<LazyCode> {
        let offset = self.r.u32()?;
        let ctx = crate::parser::Ctx::from_bits(self.r.u16()?);
        let outer_static_block = self.bool()?;
        let binding_name = match self.r.u8()? {
            0 => None,
            1 => {
                let (start, len) = (self.r.u32()?, self.r.u32()?);
                // The range must name text of this script's source (damaged bytes are rejected).
                let source = self.origin.script.source.as_deref()?;
                source.get(start as usize..(start as usize).checked_add(len as usize)?)?;
                Some(crate::bytecode::BindingName::Source { start, len })
            }
            2 => Some(crate::bytecode::BindingName::Owned(Arc::from(
                self.text()?.as_str(),
            ))),
            _ => return None,
        };
        let self_binding = self.bool()?;
        let fallback = self.outer_ref()?;
        let derived = self.bool()?;
        let n = self.len()?;
        let mut extra = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            extra.push(Arc::<str>::from(self.text()?.as_str()));
        }
        let n = self.len()?;
        let mut names = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let start = self.r.u32()?;
            let len = self.r.u32()?;
            names.push((
                crate::bytecode::SourceName { start, len },
                self.outer_ref()?,
            ));
        }
        Some(LazyCode {
            offset,
            ctx,
            outer_static_block,
            binding_name,
            self_binding,
            outer: OuterNames {
                names: names.into_boxed_slice(),
                extra: extra.into_boxed_slice(),
                fallback,
                derived,
            },
            skip: crate::bytecode::SkipData::default(),
            decoded: std::sync::OnceLock::new(),
            cached: None,
        })
    }

    fn outer_ref(&mut self) -> Option<OuterRef> {
        Some(match self.r.u8()? {
            0 => OuterRef::Global,
            1 => OuterRef::Dynamic,
            2 => OuterRef::Import(self.r.u32()?),
            3 => {
                let depth = self.r.u16()?;
                let slot = self.r.u16()?;
                let k = self.r.u8()?;
                let i = self.r.u32()?;
                let kind = match k {
                    0 => BindKind::Var,
                    1 => BindKind::Let,
                    2 => BindKind::Const,
                    3 => BindKind::Class,
                    4 => BindKind::FnName,
                    5 => BindKind::Hidden,
                    6 => BindKind::Import(i),
                    _ => return None,
                };
                OuterRef::Env { depth, slot, kind }
            }
            _ => return None,
        })
    }

    fn konst(&mut self) -> Option<Const> {
        Some(match self.r.u8()? {
            0 => Const::Number(f64::from_bits(self.r.u64()?)),
            1 => Const::String(self.const_str()?),
            2 => Const::BigInt(Arc::new(BigInt::parse_digits(&self.text()?, 16)?)),
            3 => Const::Function(self.function(false)?),
            4 => {
                let n = self.len()?;
                let mut cooked = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    cooked.push(if self.bool()? {
                        Some(Arc::from(self.units()?))
                    } else {
                        None
                    });
                }
                let n = self.len()?;
                let mut raw = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    raw.push(Arc::from(self.units()?));
                }
                Const::Template(Arc::new(TemplateStrings { cooked, raw }))
            }
            5 => Const::RegExp(self.const_str()?, self.const_str()?),
            6 => {
                let names = self.atoms()?;
                let n = self.len()?;
                let flags = self.r.take(n)?.to_vec();
                Const::Names(Arc::new(crate::bytecode::EnvLayout {
                    names: Arc::from(names),
                    flags: Arc::from(flags),
                }))
            }
            7 => {
                let vars = self.atoms()?;
                let functions = self.atoms()?;
                let n = self.len()?;
                let mut lexical = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    lexical.push((self.atom()?, self.bool()?));
                }
                let eval = self.bool()?;
                Const::Globals(Arc::new(GlobalDecls {
                    vars,
                    functions,
                    lexical,
                    eval,
                }))
            }
            8 => {
                let mut b = [false; 9];
                for x in &mut b {
                    *x = self.bool()?;
                }
                let n = self.len()?;
                let mut private_names = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    private_names.push(Arc::from(self.text()?));
                }
                Const::Scope(Arc::new(ScopeDesc {
                    strict: b[0],
                    new_target: b[1],
                    super_property: b[2],
                    super_call: b[3],
                    class_field: b[4],
                    this_in_env: b[5],
                    in_function: b[6],
                    in_params: b[7],
                    in_arrow_params: b[8],
                    private_names,
                }))
            }
            9 => {
                let constructor = self.function(false)?;
                let name = self.const_str()?;
                let derived = self.bool()?;
                Const::Class(Arc::new(ClassDesc {
                    constructor,
                    name,
                    derived,
                }))
            }
            10 => {
                let i = self.r.u32()?;
                let a = if self.bool()? {
                    Some(self.atom()?)
                } else {
                    None
                };
                Const::Import(i, a)
            }
            _ => return None,
        })
    }
}

impl Loader<'_> {
    #[allow(clippy::option_option)] // Outer: malformed input; inner: the optional name.
    fn opt_atom(&mut self) -> Option<Option<Atom>> {
        Some(if self.bool()? {
            Some(self.atom()?)
        } else {
            None
        })
    }

    fn module_info(&mut self) -> Option<ModuleInfo> {
        let env_names = self.atoms()?;
        let n = self.len()?;
        let env_flags = self.r.take(n)?.to_vec();
        let n = self.len()?;
        let mut requests = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            requests.push(Rc::from(self.text()?));
        }
        let n = self.len()?;
        let mut attributes = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let request = self.len()?;
            let n = self.len()?;
            let mut all = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                let key = Rc::from(self.text()?);
                all.push((key, Rc::from(self.text()?)));
            }
            attributes.push((request, all.into()));
        }
        let n = self.len()?;
        let mut imports = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            imports.push((self.len()?, self.opt_atom()?));
        }
        let n = self.len()?;
        let mut local_exports = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            local_exports.push((self.atom()?, self.atom()?));
        }
        let n = self.len()?;
        let mut indirect_exports = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            indirect_exports.push((self.atom()?, self.len()?, self.opt_atom()?));
        }
        let n = self.len()?;
        let mut star_exports = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            star_exports.push(self.len()?);
        }
        let n = self.len()?;
        let mut functions = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            functions.push((self.r.u16()?, FunctionCode::new(self.function(false)?)));
        }
        let has_tla = self.bool()?;
        Some(ModuleInfo {
            env_names,
            env_flags,
            requests,
            attributes,
            imports,
            local_exports,
            indirect_exports,
            star_exports,
            functions,
            has_tla,
        })
    }
}

fn load(
    blob: &Arc<[u8]>,
    atoms: &mut Atoms,
    source: &Arc<str>,
    share: bool,
) -> Option<(Rc<FunctionCode>, Option<ModuleInfo>)> {
    let (code, info) = load_code(blob, atoms, source, share)?;
    Some((FunctionCode::new(code), info))
}

/// [`load`] as shared code: the tree an earlier load of the same shared bytes made, when the
/// runtime's atoms for them are that load's (see [`deserialize_shared`]), else decoded now.
fn load_code(
    blob: &Arc<[u8]>,
    atoms: &mut Atoms,
    source: &Arc<str>,
    share: bool,
) -> Option<(Arc<Code>, Option<ModuleInfo>)> {
    let bytes: &[u8] = blob;
    let table_at = bytes.len().checked_sub(4)?;
    let at = u32::from_le_bytes(bytes[table_at..].try_into().ok()?) as usize;
    let mut tr = Reader::new(bytes.get(at..table_at)?);
    let n = tr.u32()? as usize;
    let mut table = Vec::with_capacity(n.min(1 << 20));
    // Each name is decoded into the same buffer (interning copies only new text).
    let mut units: Vec<u16> = Vec::new();
    for _ in 0..n {
        let len = tr.u32()? as usize;
        let raw = tr.take(len.checked_mul(2)?)?;
        units.clear();
        units.extend(
            raw.as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c)),
        );
        table.push(atoms.intern(&units));
    }
    let bodies = share.then(|| bodies_of(blob));
    if let Some(top) = bodies.as_ref().and_then(|b| b.tree(&table, source)) {
        TREES_SHARED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return Some((top, None));
    }
    let n_atoms = table.len();
    let mut r = Reader::new(bytes.get(..at)?);
    if r.u32()? != VERSION {
        return None;
    }
    let module = r.u8()? != 0;
    let n = r.u32()? as usize;
    let name: Arc<str> = Arc::from(std::str::from_utf8(r.take(n)?).ok()?);
    let mut l = Loader {
        r,
        origin: Arc::new(Origin {
            blob: Arc::clone(blob),
            atoms: table.into(),
            script: Arc::new(crate::bytecode::Script {
                source: Some(Arc::clone(source)),
                name: name.clone(),
                from_cache: true,
                instances: None,
                checked: std::sync::OnceLock::new(),
                placement: None,
                counted: None,
            }),
            bare: Arc::new(crate::bytecode::Script {
                source: None,
                name,
                from_cache: true,
                instances: None,
                checked: std::sync::OnceLock::new(),
                placement: None,
                counted: None,
            }),
            bodies,
            decoded: std::sync::atomic::AtomicUsize::new(
                allocated(std::mem::size_of::<Origin>())
                    + allocated(n_atoms * std::mem::size_of::<Atom>())
                    + 2 * allocated(std::mem::size_of::<crate::bytecode::Script>()),
            ),
        }),
        checked: None,
        scratch: units,
    };
    let code = l.function(true)?;
    // A script or module body runs as it is: it cannot be a placeholder compiled on a call.
    if code.lazy.is_some() {
        return None;
    }
    let checked = l.checked.take()?;
    if Arc::ptr_eq(&code.script, &l.origin.script) {
        let _ = code.script.checked.set(Arc::clone(&checked));
    }
    let info = if module { Some(l.module_info()?) } else { None };
    // The environments the code reaches outside itself: none around a script, the module
    // environment (sized by the record) around a module.
    let needs = checked.needs();
    let room = info
        .as_ref()
        .map_or(&[][..], |i| std::slice::from_ref(&i.env_flags));
    if needs.len() > room.len()
        || needs
            .iter()
            .zip(room)
            .any(|(&n, flags)| n as usize > flags.len())
    {
        return None;
    }
    l.r.done().then_some(())?;
    // A script's tree serves later loads of the same bytes (modules keep their own: their
    // records hold the runtime's names).
    if info.is_none()
        && let Some(b) = &l.origin.bodies
    {
        b.add_tree(&code, &l.origin);
    }
    Some((code, info))
}

/// Loads a script serialized by [`serialize`], interning its names in `atoms`.
///
/// `source` must be the source text the code was compiled from. Returns `None` for malformed
/// bytes, module bytes, or bytes from another format version.
#[must_use]
pub fn deserialize(bytes: &[u8], atoms: &mut Atoms, source: &str) -> Option<Rc<FunctionCode>> {
    match load(&Arc::from(bytes), atoms, &Arc::from(source), false)? {
        (code, None) => Some(code),
        (_, Some(_)) => None,
    }
}

/// [`deserialize`] from shared bytes and source, which the code keeps (no copies).
///
/// Bytes loaded this way are taken to be a code cache's, loaded by other runtimes too: each body's
/// instructions are checked once per process, and every runtime runs the same copy of them.
#[must_use]
pub fn deserialize_shared(
    bytes: &Arc<[u8]>,
    atoms: &mut Atoms,
    source: &Arc<str>,
) -> Option<Rc<FunctionCode>> {
    match load(bytes, atoms, source, true)? {
        (code, None) => Some(code),
        (_, Some(_)) => None,
    }
}

/// Compiles a script (or module) without a runtime, on any thread, to the bytes a runtime that
/// loads `source` takes from its code cache ([`crate::ModuleCodeCache::store_blob`]).
///
/// Every function is compiled, not only what runs at once, so the runtime neither parses nor
/// compiles while the page waits; it decodes the functions that it calls. `None` for a source
/// with a syntax error, or too deep for the thread's stack
/// ([`crate::stack::set_thread_stack`]): the runtime that runs it then says so.
#[must_use]
pub fn compile_shared(source: &Arc<str>, name: &str, is_module: bool) -> Option<Arc<[u8]>> {
    let mut atoms = Atoms::new();
    let arena = crate::arena::Arena::new();
    let options = crate::parser::ParseOptions {
        module: is_module,
        ..crate::parser::ParseOptions::default()
    };
    let program = crate::parser::parse(source, &arena, options).ok()?;
    let mut compiler = crate::compiler::Compiler::new(
        &mut atoms,
        &arena,
        source,
        Arc::clone(source),
        Arc::from(name),
    );
    let (code, info) = if is_module {
        let (code, info) = compiler.compile_module(&program).ok()?;
        (code, Some(info))
    } else {
        (compiler.compile_program(&program).ok()?, None)
    };
    drop(compiler);
    shared(finish(&FunctionCode::new(code), &atoms, info.as_ref()))
}

/// Loads a module serialized by [`serialize_module`] (see [`deserialize`]).
#[must_use]
pub fn deserialize_module(
    bytes: &[u8],
    atoms: &mut Atoms,
    source: &str,
) -> Option<(Rc<FunctionCode>, ModuleInfo)> {
    match load(&Arc::from(bytes), atoms, &Arc::from(source), false)? {
        (code, Some(info)) => Some((code, info)),
        (_, None) => None,
    }
}

/// [`deserialize_module`] from shared bytes (see [`deserialize_shared`]).
#[must_use]
pub fn deserialize_module_shared(
    bytes: &Arc<[u8]>,
    atoms: &mut Atoms,
    source: &Arc<str>,
) -> Option<(Rc<FunctionCode>, ModuleInfo)> {
    match load(bytes, atoms, source, true)? {
        (code, Some(info)) => Some((code, info)),
        (_, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::Compiler;
    use crate::parser::{ParseOptions, parse};

    #[test]
    fn round_trips_through_a_fresh_atom_table() {
        let src = "var t = `a${1}b`; class A { #x = 1; get y() { return this.#x; } } \
                   function f(a, ...r) { try { return a + r.length + 10n; } catch { return /x/g; } } \
                   label: for (let i = 0; i < 3; i++) { if (i) break label; } f(1, 2, 3)";
        let arena = crate::arena::Arena::new();
        let program = parse(src, &arena, ParseOptions::default()).unwrap();
        let mut atoms = Atoms::new();
        let mut c = Compiler::new(&mut atoms, &arena, src, Arc::from(src), Arc::from("t.js"));
        let code = FunctionCode::new(c.compile_program(&program).unwrap());
        drop(c);
        let bytes = serialize(&code, &atoms);
        let mut fresh = Atoms::new();
        fresh.intern_str("shift the atom numbering");
        let back = deserialize(&bytes, &mut fresh, src).unwrap();
        assert_eq!(serialize(&back, &fresh), bytes);
        assert_eq!(back.code(), code.code());
        assert!(deserialize(&bytes[..bytes.len() - 1], &mut fresh, src).is_none());
    }

    #[test]
    fn writes_bodies_nothing_called_as_they_were_loaded() {
        let src = "function f(a) { return a + 1; } function g() { return f(2); } g";
        let arena = crate::arena::Arena::new();
        let program = parse(src, &arena, ParseOptions::default()).unwrap();
        let mut atoms = Atoms::new();
        let mut c = Compiler::new(&mut atoms, &arena, src, Arc::from(src), Arc::from("t.js"));
        let code = FunctionCode::new(c.compile_program(&program).unwrap());
        drop(c);
        let bytes = serialize(&code, &atoms);
        let mut fresh = Atoms::new();
        let back = deserialize(&bytes, &mut fresh, src).unwrap();
        let body = first_cached(&back).expect("an undecoded body");
        // Damage the length of the body's instructions: decoding it fails, so only a copy of
        // its bytes can write it again.
        let mut damaged = bytes.clone();
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        let body_at = (body.start..body.end - 4)
            .find(|&at| u32_at(at) == body.end - at - 4)
            .expect("the body's length");
        damaged[body_at + 4..body_at + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        let back = deserialize(&damaged, &mut fresh, src).unwrap();
        assert!(first_cached(&back).unwrap().decode().is_none());
        assert_eq!(serialize(&back, &fresh), damaged);
    }

    #[test]
    fn modules_round_trip_with_their_records() {
        let src = "import d, { a as b } from './x.js'; export * from './y.js' with { type: 'json', 'a b': 'c' }; \
                   export { b as c }; export function f() { return d + b; } export const k = 1;";
        let arena = crate::arena::Arena::new();
        let program = parse(
            src,
            &arena,
            ParseOptions {
                module: true,
                ..ParseOptions::default()
            },
        )
        .unwrap();
        let mut atoms = Atoms::new();
        let mut c = Compiler::new(&mut atoms, &arena, src, Arc::from(src), Arc::from("m.js"));
        let (code, info) = c.compile_module(&program).unwrap();
        let code = FunctionCode::new(code);
        drop(c);
        let bytes = serialize_module(&code, &info, &atoms);
        let mut fresh = Atoms::new();
        let (back, back_info) = deserialize_module(&bytes, &mut fresh, src).unwrap();
        assert_eq!(serialize_module(&back, &back_info, &fresh), bytes);
        assert_eq!(back_info.requests, info.requests);
        assert_eq!(back_info.attributes, info.attributes);
        assert_eq!(info.attributes_of(1).unwrap().len(), 2);
        assert!(deserialize(&bytes, &mut fresh, src).is_none());
    }

    /// Compiled `src` as code-cache bytes.
    fn compiled(src: &str) -> Arc<[u8]> {
        let arena = crate::arena::Arena::new();
        let program = parse(src, &arena, ParseOptions::default()).unwrap();
        let mut atoms = Atoms::new();
        let mut c = Compiler::new(&mut atoms, &arena, src, Arc::from(src), Arc::from("t.js"));
        let code = FunctionCode::new(c.compile_program(&program).unwrap());
        drop(c);
        serialize(&code, &atoms).into()
    }

    #[test]
    fn loads_with_the_same_atoms_share_one_tree() {
        let src = "function f(a) { return function g() { return a + 1; }; } f";
        let bytes = compiled(src);
        let source: Arc<str> = Arc::from(src);
        let (mut one, mut two, mut other) = (Atoms::new(), Atoms::new(), Atoms::new());
        let a = deserialize_shared(&bytes, &mut one, &source).unwrap();
        // The same ids for the bytes' names: the same tree, and bodies decoded once.
        let b = deserialize_shared(&bytes, &mut two, &source).unwrap();
        assert!(Arc::ptr_eq(&a.shared(), &b.shared()));
        assert!(!Rc::ptr_eq(&a, &b));
        let (fa, _) = first_cached(&a).unwrap().decode().unwrap();
        let lazy = |f: &FunctionCode| {
            f.consts
                .iter()
                .find_map(|c| match c {
                    Const::Function(g) => Some(Arc::clone(g)),
                    _ => None,
                })
                .expect("a function")
        };
        let (pa, pb) = (lazy(&a), lazy(&b));
        assert!(Arc::ptr_eq(&pa, &pb));
        let decoded = Arc::clone(pa.lazy.as_ref().unwrap().decode().unwrap().0);
        let again = Arc::clone(pb.lazy.as_ref().unwrap().decode().unwrap().0);
        assert!(Arc::ptr_eq(&decoded, &again));
        assert_eq!(fa.code().as_ptr(), decoded.code().as_ptr());
        // Other ids for them: a tree of its own.
        other.intern_str("shift the atom numbering");
        let c = deserialize_shared(&bytes, &mut other, &source).unwrap();
        assert!(!Arc::ptr_eq(&a.shared(), &c.shared()));
        // A tree no runtime holds is not kept.
        let weak = Arc::downgrade(&a.shared());
        drop((a, b, pa, pb, decoded, again, fa));
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn runtimes_loading_shared_bytes_run_one_checked_copy_of_each_body() {
        let src = "function f(a) { try { return a + 1; } catch (e) { return e; } } f";
        let bytes = compiled(src);
        let source: Arc<str> = Arc::from(src);
        let (mut one, mut two) = (Atoms::new(), Atoms::new());
        two.intern_str("shift the atom numbering");
        let a = deserialize_shared(&bytes, &mut one, &source).unwrap();
        let b = deserialize_shared(&bytes, &mut two, &source).unwrap();
        // The script bodies: one copy of the instructions and positions.
        assert_eq!(a.code().as_ptr(), b.code().as_ptr());
        let (fa, ca) = first_cached(&a).unwrap().decode().unwrap();
        let (fb, cb) = first_cached(&b).unwrap().decode().unwrap();
        assert!(Arc::ptr_eq(&ca, &cb));
        assert_eq!(fa.code().as_ptr(), fb.code().as_ptr());
        assert_eq!(
            fa.positions().unwrap().bytes().as_ptr(),
            fb.positions().unwrap().bytes().as_ptr()
        );
        // Each runtime has its own names (atoms), the same number of them.
        assert_eq!(fa.names().len(), fb.names().len());
        assert_eq!(fa.handlers().len(), fb.handlers().len());
        // Bytes that are not shared are checked on every load, into their own copy.
        let c = deserialize(&bytes, &mut one, src).unwrap();
        assert_ne!(c.code().as_ptr(), a.code().as_ptr());
    }

    #[test]
    fn damaged_shared_bytes_are_never_taken_as_checked() {
        let src = "function f(a) { return a + 1; } f";
        let bytes = compiled(src);
        let source: Arc<str> = Arc::from(src);
        let mut atoms = Atoms::new();
        let back = deserialize_shared(&bytes, &mut atoms, &source).unwrap();
        let body = first_cached(&back).unwrap();
        // Every single-byte change inside the nested function's encoding, as bytes of their
        // own (shared, loaded twice): a body that fails its checks never decodes, on the first
        // load or the second.
        for at in body.start..body.end {
            for x in [0u8, 1, 0x7F, 0xFF] {
                let mut damaged = bytes.to_vec();
                if damaged[at] == x {
                    continue;
                }
                damaged[at] = x;
                let damaged: Arc<[u8]> = damaged.into();
                let mut verdicts = Vec::new();
                for _ in 0..2 {
                    let mut atoms = Atoms::new();
                    let Some(code) = deserialize_shared(&damaged, &mut atoms, &source) else {
                        verdicts.push(None);
                        continue;
                    };
                    let decoded = first_cached(&code).and_then(CachedBody::decode);
                    if let Some((f, _)) = &decoded {
                        assert!(crate::bytecode::verify::verify(f).is_ok());
                    }
                    verdicts.push(Some(decoded.is_some()));
                }
                assert_eq!(verdicts[0], verdicts[1], "byte {at} set to {x}");
            }
        }
    }

    #[test]
    fn bytes_written_again_keep_what_their_bodies_were_checked_to_be() {
        let src = "function f(a) { return a + 1; } function g() { return 2; } f";
        let first = compiled(src);
        let source: Arc<str> = Arc::from(src);
        let mut atoms = Atoms::new();
        let a = deserialize_shared(&first, &mut atoms, &source).unwrap();
        let (_, checked) = first_cached(&a).unwrap().decode().unwrap();
        // Written again (the bodies nothing ran are copied as they were): the new buffer's
        // copy of the checked body is known checked, in any runtime that loads it.
        let second = serialize_shared(&a, &atoms).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        let mut fresh = Atoms::new();
        let b = deserialize_shared(&second, &mut fresh, &source).unwrap();
        let (fb, again) = first_cached(&b).unwrap().decode().unwrap();
        assert!(Arc::ptr_eq(&checked, &again));
        // So is the top level.
        assert!(Arc::ptr_eq(
            a.script.checked.get().unwrap(),
            b.script.checked.get().unwrap()
        ));
        assert!(crate::bytecode::verify::verify(&fb).is_ok());
        // Bytes a cache copied are checked again (their buffer is not the one written).
        let copy: Arc<[u8]> = second.to_vec().into();
        let c = deserialize_shared(&copy, &mut fresh, &source).unwrap();
        let (_, own) = first_cached(&c).unwrap().decode().unwrap();
        assert!(!Arc::ptr_eq(&checked, &own));
    }

    /// The first undecoded placeholder in a runtime's tree.
    fn first_cached(f: &FunctionCode) -> Option<&CachedBody> {
        super::first_cached(f, Some(f))
    }

    /// Every placeholder's body in `f`'s tree, decoded (with theirs) where it decodes.
    fn decode_all(f: &Code, out: &mut usize) {
        for c in &f.consts {
            let g = match c {
                Const::Function(g) => g,
                Const::Class(c) => &c.constructor,
                _ => continue,
            };
            if let Some(body) = g.lazy.as_ref().and_then(|l| l.cached.as_ref())
                && let Some((d, _)) = body.decode()
            {
                *out += 1;
                decode_all(&d, out);
            }
        }
    }

    #[test]
    fn damaged_bytes_are_rejected_or_decode() {
        // Single-byte damage everywhere in a varied script: loading and decoding never panic
        // (debug builds also check one-pass environment needs against the full analysis).
        let src = "var o = { a: 1, get b() { return this.a; } }; \
                   function f(a, b = 2, ...r) { let s = 0; for (let i = 0; i < a; i++) { \
                   s += i * b; if (s > 9) break; } try { g(); } catch (e) { s = e; } \
                   finally { s++; } return [s, ...r, `t${a}`]; } \
                   function* g() { yield* [1, 2]; switch (o.a) { case 1: return 3; \
                   default: throw new TypeError('x'); } } \
                   class C extends Object { #p = 1; static s = 2; m(x) { return super.toString() + \
                   this.#p + x?.y ?? 0; } } \
                   async function h(p) { for await (const v of p) { with ({}) {} } return await p; } \
                   f(3, 4, 5); new C().m(1); o.b";
        let bytes = compiled(src);
        let source: Arc<str> = Arc::from(src);
        let (mut accepted, mut decoded) = (0, 0);
        for at in 0..bytes.len() {
            for x in [0u8, 1, 0x7F, 0x80, 0xFF] {
                let mut damaged = bytes.to_vec();
                if damaged[at] == x {
                    continue;
                }
                damaged[at] = x;
                let mut atoms = Atoms::new();
                if let Some(code) = deserialize(&damaged, &mut atoms, &source) {
                    accepted += 1;
                    decode_all(&code, &mut decoded);
                }
            }
        }
        assert!(accepted > 0 && decoded > 0);
    }
}
