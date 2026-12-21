//! The garbage-collected heap: a mark-sweep arena of objects and environments.
//!
//! Handles ([`Gc`]) are indices into the arena. Collection is precise: the runtime supplies
//! every root (VM registers, frames, intrinsics, job queue, host handles) and the heap traces
//! from them. Collection only runs at safe points chosen by the runtime, never inside an
//! allocation, so native code may hold handles in locals between safe points. The design
//! leaves room for incremental marking (the worklist is explicit) and generations (cells
//! could be segregated by age).

use std::rc::Rc;

use crate::object::{
    Elements, GeneratorData, MapData, Object, ObjectKind, PrivateElement, PromiseState, Props,
    ReactionHandler, Slot,
};
use crate::value::{Atom, Gc, Value};

/// A declarative or object environment record.
#[derive(Debug, Clone)]
pub struct Env {
    /// Binding values (`Value::Empty` while in the TDZ).
    pub(crate) slots: Vec<crate::value::Val>,
    /// The enclosing environment.
    pub parent: Option<Gc>,
    /// Binding names for dynamic lookup (eval, `with`), when recorded.
    pub names: Option<Rc<[Atom]>>,
    /// A `with` statement's object.
    pub with_object: Option<Gc>,
    /// Variables added by sloppy direct `eval` at function level.
    pub extra_vars: Option<Gc>,
    /// Slot flags (bit 0 const, bit 1 lexical), for dynamic assignment checks.
    pub consts: Option<Rc<[u8]>>,
    /// This environment is a function's (or eval's) variable scope.
    pub var_scope: bool,
    /// For a module environment: the module index.
    pub module: Option<u32>,
}

enum Cell {
    Free,
    Object(Object),
    Env(Env),
}

/// Cells in fixed-size chunks: growing the heap never moves (or copies) existing cells and
/// wastes at most one partly used chunk, unlike a doubling vector.
struct Cells {
    chunks: Vec<Box<[Cell]>>,
    len: usize,
}

/// Cells per chunk (a power of two).
const CHUNK_BITS: usize = 10;
const CHUNK: usize = 1 << CHUNK_BITS;

impl Cells {
    const fn new() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }

    const fn len(&self) -> usize {
        self.len
    }

    fn push(&mut self, cell: Cell) {
        if self.len == self.chunks.len() << CHUNK_BITS {
            self.chunks
                .push(std::iter::repeat_with(|| Cell::Free).take(CHUNK).collect());
        }
        let i = self.len;
        self.chunks[i >> CHUNK_BITS][i & (CHUNK - 1)] = cell;
        self.len += 1;
    }

    fn get(&self, i: usize) -> Option<&Cell> {
        if i < self.len {
            Some(&self.chunks[i >> CHUNK_BITS][i & (CHUNK - 1)])
        } else {
            None
        }
    }

    fn get_mut(&mut self, i: usize) -> Option<&mut Cell> {
        if i < self.len {
            Some(&mut self.chunks[i >> CHUNK_BITS][i & (CHUNK - 1)])
        } else {
            None
        }
    }

    fn iter(&self) -> impl Iterator<Item = &Cell> {
        self.chunks.iter().flat_map(|c| c.iter()).take(self.len)
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = &mut Cell> {
        self.chunks
            .iter_mut()
            .flat_map(|c| c.iter_mut())
            .take(self.len)
    }
}

impl std::ops::Index<usize> for Cells {
    type Output = Cell;
    fn index(&self, i: usize) -> &Cell {
        &self.chunks[i >> CHUNK_BITS][i & (CHUNK - 1)]
    }
}

impl std::ops::IndexMut<usize> for Cells {
    fn index_mut(&mut self, i: usize) -> &mut Cell {
        &mut self.chunks[i >> CHUNK_BITS][i & (CHUNK - 1)]
    }
}

/// The heap.
pub struct Heap {
    cells: Cells,
    marks: Vec<bool>,
    free: Vec<u32>,
    worklist: Vec<Gc>,
    /// Estimated live bytes after the last collection plus allocations since.
    pub bytes: usize,
    /// Allocations since the last collection (bytes).
    pub allocated_since_gc: usize,
    /// Collect when `allocated_since_gc` exceeds this.
    pub gc_threshold: usize,
    /// Collections performed.
    pub collections: u64,
    /// `(cleanup callback, held value)` for registrations whose target was collected.
    pub finalized: Vec<(Value, Value)>,
    /// A fixed collection interval in allocated bytes (GC stress testing); `None` adapts to
    /// the live size.
    pub gc_interval: Option<usize>,
}

impl Default for Heap {
    fn default() -> Self {
        Self::new()
    }
}

/// A collection's start or end, reported to the process-wide observer (see
/// [`set_collection_observer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionEvent {
    /// A collection is starting (before roots are marked).
    Started,
    /// A collection finished.
    Finished {
        /// Cells freed by the sweep.
        freed_cells: usize,
        /// Estimated live bytes after the collection.
        live_bytes: usize,
    },
}

static COLLECTION_OBSERVER: std::sync::OnceLock<fn(CollectionEvent)> = std::sync::OnceLock::new();

/// Installs a process-wide observer of every collection in every runtime.
///
/// It is called at the start and end of each collection (benchmarks use it to time collection
/// pauses) and can be installed once per process: returns `false` if an observer was already
/// installed.
pub fn set_collection_observer(observer: fn(CollectionEvent)) -> bool {
    COLLECTION_OBSERVER.set(observer).is_ok()
}

/// Reports `event` to the observer, if one is installed.
#[inline]
pub(crate) fn notify_collection(event: CollectionEvent) {
    if let Some(observer) = COLLECTION_OBSERVER.get() {
        observer(event);
    }
}

const OBJECT_BASE: usize = 160;
const ENV_BASE: usize = 96;

/// The smallest allocation volume between collections. After a collection the next one runs
/// once as many bytes were allocated as survived (the heap at most doubles between
/// collections), so peak memory tracks the live size while a collection costs at most one
/// mark per allocated byte.
const MIN_GC_THRESHOLD: usize = 1 << 20;

fn object_size(o: &Object) -> usize {
    let props = match &o.props {
        Props::Shaped(slots) => slots.len() * 24,
        Props::Dict(_) => 256,
    };
    let elems = match &o.elements {
        Elements::Dense(v) => v.len() * 16,
        Elements::Sparse(m) => m.len() * 64,
    };
    let kind = match &o.kind {
        ObjectKind::Map(m)
        | ObjectKind::Set(m)
        | ObjectKind::WeakMap(m)
        | ObjectKind::WeakSet(m) => m.entries.len() * 64,
        ObjectKind::Generator(g) => g.frame.as_ref().map_or(0, |f| f.regs.len() * 16 + 128),
        ObjectKind::ArrayBuffer(b) => b.bytes.len(),
        _ => 0,
    };
    OBJECT_BASE + props + elems + kind
}

impl Heap {
    /// Creates an empty heap.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            cells: Cells::new(),
            marks: Vec::new(),
            free: Vec::new(),
            worklist: Vec::new(),
            finalized: Vec::new(),
            gc_interval: None,
            bytes: 0,
            allocated_since_gc: 0,
            gc_threshold: MIN_GC_THRESHOLD,
            collections: 0,
        }
    }

    fn alloc_cell(&mut self, cell: Cell, size: usize) -> Gc {
        self.bytes += size;
        self.allocated_since_gc += size;
        if let Some(i) = self.free.pop() {
            self.cells[i as usize] = cell;
            return Gc::new(i);
        }
        let i = u32::try_from(self.cells.len()).unwrap_or(u32::MAX);
        self.cells.push(cell);
        self.marks.push(false);
        Gc::new(i)
    }

    /// Allocates an object.
    pub fn alloc(&mut self, o: Object) -> Gc {
        let size = object_size(&o);
        if let Some(p) = o.proto {
            self.mark_proto(p);
        }
        self.alloc_cell(Cell::Object(o), size)
    }

    /// Flags `p` as used as a prototype.
    fn mark_proto(&mut self, p: Gc) {
        if let Some(Cell::Object(po)) = self.cells.get_mut(p.idx()) {
            po.is_proto = true;
        }
    }

    /// Sets an object's `[[Prototype]]`. Changing a prototype object's own prototype starts a
    /// new prototype epoch in `shapes`.
    pub fn set_proto(&mut self, g: Gc, proto: Option<Gc>, shapes: &crate::shape::Shapes) {
        if let Some(p) = proto {
            self.mark_proto(p);
        }
        let o = self.obj_mut(g);
        if o.proto != proto {
            if o.is_proto {
                shapes.bump_epoch();
            }
            o.proto = proto;
        }
    }

    /// Allocates an environment.
    pub fn alloc_env(&mut self, e: Env) -> Gc {
        let size = ENV_BASE + e.slots.len() * 16;
        self.alloc_cell(Cell::Env(e), size)
    }

    /// Accounts for growth of an existing cell (for example a large array).
    pub const fn note_growth(&mut self, bytes: usize) {
        self.bytes += bytes;
        self.allocated_since_gc += bytes;
    }

    /// Borrows an object.
    ///
    /// # Panics
    ///
    /// Panics if `g` is not a live object (an engine bug).
    #[must_use]
    pub fn obj(&self, g: Gc) -> &Object {
        match &self.cells[g.idx()] {
            Cell::Object(o) => o,
            _ => panic!("handle {} is not an object", g.0),
        }
    }

    /// Mutably borrows an object.
    ///
    /// # Panics
    ///
    /// Panics if `g` is not a live object (an engine bug).
    pub fn obj_mut(&mut self, g: Gc) -> &mut Object {
        match &mut self.cells[g.idx()] {
            Cell::Object(o) => o,
            _ => panic!("handle {} is not an object", g.0),
        }
    }

    /// Borrows an environment.
    ///
    /// # Panics
    ///
    /// Panics if `g` is not a live environment (an engine bug).
    #[must_use]
    pub fn env(&self, g: Gc) -> &Env {
        match &self.cells[g.idx()] {
            Cell::Env(e) => e,
            _ => panic!("handle {} is not an environment", g.0),
        }
    }

    /// Mutably borrows an environment.
    ///
    /// # Panics
    ///
    /// Panics if `g` is not a live environment (an engine bug).
    pub fn env_mut(&mut self, g: Gc) -> &mut Env {
        match &mut self.cells[g.idx()] {
            Cell::Env(e) => e,
            _ => panic!("handle {} is not an environment", g.0),
        }
    }

    /// Whether `g` is a live object cell.
    #[must_use]
    pub fn is_object(&self, g: Gc) -> bool {
        matches!(self.cells.get(g.idx()), Some(Cell::Object(_)))
    }

    /// Calls `f` for every live object.
    pub fn for_each_object(&self, mut f: impl FnMut(&Object)) {
        for c in self.cells.iter() {
            if let Cell::Object(o) = c {
                f(o);
            }
        }
    }

    /// Number of live cells.
    #[must_use]
    pub const fn live_cells(&self) -> usize {
        self.cells.len() - self.free.len()
    }

    // ----- marking -----

    /// Marks a handle as reachable.
    pub fn mark(&mut self, g: Gc) {
        let i = g.idx();
        if i < self.marks.len() && !self.marks[i] {
            self.marks[i] = true;
            self.worklist.push(g);
        }
    }

    /// Marks a value's referent.
    pub(crate) fn mark_val(&mut self, v: &crate::value::Val) {
        if let Some(g) = v.as_object() {
            self.mark(g);
        }
    }

    /// Marks a value's cell, if it has one.
    pub fn mark_value(&mut self, v: &Value) {
        if let Value::Object(g) = v {
            self.mark(*g);
        }
    }

    fn is_marked(&self, g: Gc) -> bool {
        self.marks.get(g.idx()).copied().unwrap_or(false)
    }

    fn trace_slot(refs: &mut Vec<Gc>, s: &Slot) {
        match s {
            Slot::Data(v) => refs.extend(v.as_object()),
            Slot::LazyPrototype => {}
            Slot::Accessor { get, set } => {
                refs.extend(get.iter().copied());
                refs.extend(set.iter().copied());
            }
        }
    }

    fn push_value(refs: &mut Vec<Gc>, v: &Value) {
        if let Value::Object(g) = v {
            refs.push(*g);
        }
    }

    fn trace_generator(refs: &mut Vec<Gc>, g: &GeneratorData) {
        if let Some(f) = &g.frame {
            refs.extend(f.regs.iter().filter_map(crate::value::Val::as_object));
            refs.extend(f.env.iter().copied());
            refs.extend(f.this.as_object());
            refs.extend(f.callee.iter().copied());
            refs.extend(f.new_target.as_object());
            for v in &f.args {
                Self::push_value(refs, v);
            }
        }
        refs.extend(g.promise.iter().copied());
        for r in &g.queue {
            Self::push_value(refs, &r.value);
            refs.push(r.promise);
        }
    }

    fn trace_map(refs: &mut Vec<Gc>, m: &MapData) {
        for (k, v) in m.entries.iter().flatten() {
            Self::push_value(refs, k);
            Self::push_value(refs, v);
        }
    }

    #[allow(clippy::too_many_lines)] // One arm per object kind.
    fn children(&self, g: Gc, refs: &mut Vec<Gc>) {
        match &self.cells[g.idx()] {
            Cell::Free => {}
            Cell::Env(e) => {
                refs.extend(e.slots.iter().filter_map(crate::value::Val::as_object));
                refs.extend(e.parent.iter().copied());
                refs.extend(e.with_object.iter().copied());
                refs.extend(e.extra_vars.iter().copied());
            }
            Cell::Object(o) => {
                refs.extend(o.proto.iter().copied());
                match &o.props {
                    Props::Shaped(slots) => {
                        for s in slots {
                            Self::trace_slot(refs, s);
                        }
                    }
                    Props::Dict(d) => {
                        let _ = d;
                        for s in dict_slots(&o.props) {
                            Self::trace_slot(refs, s);
                        }
                    }
                }
                match &o.elements {
                    Elements::Dense(v) => {
                        refs.extend(v.iter().filter_map(crate::value::Val::as_object));
                    }
                    Elements::Sparse(m) => {
                        for (s, _) in m.values() {
                            Self::trace_slot(refs, s);
                        }
                    }
                }
                for (_, p) in o.private.iter() {
                    match p {
                        PrivateElement::Field(v) => Self::push_value(refs, v),
                        PrivateElement::Method(m) => refs.push(*m),
                        PrivateElement::Accessor { get, set } => {
                            refs.extend(get.iter().copied());
                            refs.extend(set.iter().copied());
                        }
                    }
                }
                match &o.kind {
                    ObjectKind::Function(c) => {
                        refs.extend(c.env.iter().copied());
                        refs.extend(c.home.iter().copied());
                        for fr in &c.fields {
                            Self::push_value(refs, &fr.key);
                            refs.extend(fr.init.iter().copied());
                        }
                        for (_, p) in &c.private_methods {
                            match p {
                                PrivateElement::Field(v) => Self::push_value(refs, v),
                                PrivateElement::Method(m) => refs.push(*m),
                                PrivateElement::Accessor { get, set } => {
                                    refs.extend(get.iter().copied());
                                    refs.extend(set.iter().copied());
                                }
                            }
                        }
                    }
                    ObjectKind::Native(n) => {
                        for v in &n.data {
                            Self::push_value(refs, v);
                        }
                    }
                    ObjectKind::Bound(b) => {
                        refs.push(b.target);
                        Self::push_value(refs, &b.this);
                        for v in &b.args {
                            Self::push_value(refs, v);
                        }
                    }
                    ObjectKind::Map(m) | ObjectKind::Set(m) => Self::trace_map(refs, m),
                    ObjectKind::Promise(p) => {
                        if let PromiseState::Pending { fulfill, reject } = &p.state {
                            for r in fulfill.iter().chain(reject) {
                                if let Some((a, b, c)) = &r.capability {
                                    Self::push_value(refs, a);
                                    Self::push_value(refs, b);
                                    Self::push_value(refs, c);
                                }
                                match &r.handler {
                                    ReactionHandler::Callable(Some(v)) => Self::push_value(refs, v),
                                    ReactionHandler::Callable(None) => {}
                                    ReactionHandler::Resume { coroutine, .. } => {
                                        refs.push(*coroutine);
                                    }
                                }
                            }
                        } else if let PromiseState::Fulfilled(v) | PromiseState::Rejected(v) =
                            &p.state
                        {
                            Self::push_value(refs, v);
                        }
                    }
                    ObjectKind::Proxy(p) => {
                        refs.extend(p.target.iter().copied());
                        refs.extend(p.handler.iter().copied());
                    }
                    ObjectKind::Generator(gd) => Self::trace_generator(refs, gd),
                    ObjectKind::Arguments { env, .. } => refs.extend(env.iter().copied()),
                    ObjectKind::ArrayIterator { target, .. }
                    | ObjectKind::MapIterator { target, .. } => {
                        refs.extend(target.iter().copied());
                    }
                    ObjectKind::RegExpStringIterator(r) => Self::push_value(refs, &r.regexp),
                    ObjectKind::AsyncFromSyncIterator(p) => {
                        Self::push_value(refs, &p.0);
                        Self::push_value(refs, &p.1);
                    }
                    ObjectKind::ForIn(f) => {
                        refs.extend(f.object.iter().copied());
                    }
                    ObjectKind::Namespace(ns) => {
                        refs.extend(ns.env.iter().copied());
                        for (_, v) in &ns.bindings {
                            if let crate::module::NsBinding::Value(v) = v {
                                Self::push_value(refs, v);
                            }
                        }
                    }
                    ObjectKind::FinalizationRegistry(r) => {
                        Self::push_value(refs, &r.cleanup);
                        for (_, held, _) in &r.cells {
                            Self::push_value(refs, held);
                        }
                    }
                    // Weak collections are traced as ephemerons in `finish_collection`.
                    ObjectKind::WeakRef(_)
                    | ObjectKind::WeakMap(_)
                    | ObjectKind::WeakSet(_)
                    | ObjectKind::Ordinary
                    | ObjectKind::Array { .. }
                    | ObjectKind::Error(_)
                    | ObjectKind::Boolean(_)
                    | ObjectKind::Number(_)
                    | ObjectKind::String(_)
                    | ObjectKind::Symbol(_)
                    | ObjectKind::BigInt(_)
                    | ObjectKind::Date(_)
                    | ObjectKind::RegExp(_)
                    | ObjectKind::StringIterator(_)
                    | ObjectKind::ArrayBuffer(_) => {}
                    ObjectKind::TypedArray(t) => refs.push(t.buffer),
                    ObjectKind::DataView(v) => refs.push(v.buffer),
                }
            }
        }
    }

    /// Processes the mark worklist.
    pub fn trace(&mut self) {
        let mut refs = Vec::new();
        while let Some(g) = self.worklist.pop() {
            refs.clear();
            self.children(g, &mut refs);
            for r in std::mem::take(&mut refs) {
                self.mark(r);
            }
        }
    }

    /// Clears weak references to unmarked objects and collects finalization callbacks.
    fn clear_weak(&mut self) {
        let marks = std::mem::take(&mut self.marks);
        for (i, c) in self.cells.iter_mut().enumerate() {
            if !marks[i] {
                continue;
            }
            let dead_ref = |v: &Value| matches!(v, Value::Object(g) if !marks[g.idx()]);
            if let Cell::Object(Object {
                kind: ObjectKind::WeakRef(target),
                ..
            }) = c
            {
                if dead_ref(target) {
                    **target = Value::Undefined;
                }
                continue;
            }
            if let Cell::Object(Object {
                kind: ObjectKind::FinalizationRegistry(r),
                ..
            }) = c
            {
                let cleanup = r.cleanup.clone();
                let mut kept = Vec::with_capacity(r.cells.len());
                for (target, held, mut token) in std::mem::take(&mut r.cells) {
                    if dead_ref(&target) {
                        self.finalized.push((cleanup.clone(), held));
                        continue;
                    }
                    if dead_ref(&token) {
                        token = Value::Undefined;
                    }
                    kept.push((target, held, token));
                }
                r.cells = kept;
                continue;
            }
            if let Cell::Object(Object {
                kind: ObjectKind::WeakMap(m) | ObjectKind::WeakSet(m),
                ..
            }) = c
            {
                let dead: Vec<Value> = m
                    .entries
                    .iter()
                    .flatten()
                    .filter(|(k, _)| matches!(k, Value::Object(g) if !marks[g.idx()]))
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in dead {
                    m.delete(&k);
                }
            }
        }
        self.marks = marks;
    }

    /// Finishes a collection after all roots were marked: ephemerons, weak clearing and sweep.
    /// Returns the number of freed cells.
    pub fn finish_collection(&mut self) -> usize {
        self.trace();
        // Ephemeron fixpoint for WeakMap: a value is live if its map and key are live.
        loop {
            let mut newly = Vec::new();
            for (i, c) in self.cells.iter().enumerate() {
                if !self.marks[i] {
                    continue;
                }
                if let Cell::Object(Object {
                    kind: ObjectKind::WeakMap(m),
                    ..
                }) = c
                {
                    for (k, v) in m.entries.iter().flatten() {
                        if let (Value::Object(kg), Value::Object(vg)) = (k, v)
                            && self.is_marked(*kg)
                            && !self.is_marked(*vg)
                        {
                            newly.push(*vg);
                        }
                    }
                }
            }
            if newly.is_empty() {
                break;
            }
            for g in newly {
                self.mark(g);
            }
            self.trace();
        }
        self.clear_weak();
        // Sweep.
        let mut freed = 0;
        let mut live_bytes = 0;
        for i in 0..self.cells.len() {
            if self.marks[i] {
                self.marks[i] = false;
                live_bytes += match &mut self.cells[i] {
                    Cell::Object(o) => {
                        o.trim();
                        object_size(o)
                    }
                    Cell::Env(e) => ENV_BASE + e.slots.len() * 16,
                    Cell::Free => 0,
                };
            } else if !matches!(self.cells[i], Cell::Free) {
                self.cells[i] = Cell::Free;
                self.free.push(u32::try_from(i).unwrap_or(u32::MAX));
                freed += 1;
            }
        }
        self.bytes = live_bytes;
        self.allocated_since_gc = 0;
        self.gc_threshold = self
            .gc_interval
            .unwrap_or_else(|| live_bytes.max(MIN_GC_THRESHOLD));
        self.collections += 1;
        freed
    }
}

fn dict_slots(p: &Props) -> Vec<&Slot> {
    match p {
        Props::Dict(d) => d.slots(),
        Props::Shaped(slots) => slots.iter().collect(),
    }
}
