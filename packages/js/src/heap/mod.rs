//! The garbage-collected heap: mark-sweep over variable-size cells (objects and environments).
//!
//! Handles ([`Gc`]) are 32-bit cell addresses in the cell space ([`space`], the only module
//! with `unsafe` cell access). Collection is precise: the runtime supplies
//! every root (VM registers, frames, intrinsics, job queue, host handles) and the heap traces
//! from them. Collection only runs at safe points chosen by the runtime, never inside an
//! allocation, so native code may hold handles in locals between safe points. The design
//! leaves room for incremental marking (the worklist is explicit) and generations (cells
//! could be segregated by age).

mod elements;
pub(crate) mod external;
mod slots;
mod space;
mod strings;

pub use elements::{DenseVec, Elements, ElemsMut, ElemsRef, Sparse};
pub use slots::{CellBox, EnvSlots, PackedSlot, Relocate, SlotVec};
use std::collections::BTreeMap;

use std::rc::Rc;

use space::Space;
pub use space::{AdoptRegion, SpaceOptions, StrUnits};

use crate::object::{
    GeneratorData, MapData, Object, ObjectKind, PrivateElement, PromiseState, Props,
    ReactionHandler, Slot,
};
use crate::value::{Atom, Gc, Value};

/// A declarative or object environment record.
#[derive(Debug)]
pub struct Env {
    /// Binding values (`Value::Empty` while in the TDZ), inline in the environment's cell.
    pub(crate) slots: EnvSlots,
    /// The enclosing environment.
    pub parent: Option<Gc>,
    /// Binding names and flags (for dynamic lookup and assignment checks), when recorded.
    pub layout: Option<Rc<crate::bytecode::EnvLayout>>,
    /// A `with` statement's object.
    pub with_object: Option<Gc>,
    /// Variables added by sloppy direct `eval` at function level.
    pub extra_vars: Option<Gc>,
    /// This environment is a function's (or eval's) variable scope.
    pub var_scope: bool,
    /// For a module environment: the module index.
    pub module: Option<u32>,
}

impl Env {
    /// Binding names for dynamic lookup (eval, `with`), when recorded.
    #[must_use]
    pub fn names(&self) -> Option<&Rc<[Atom]>> {
        self.layout.as_ref().map(|l| &l.names)
    }

    /// Slot flags (bit 0 const, bit 1 lexical), for dynamic assignment checks.
    #[must_use]
    pub fn consts(&self) -> Option<&Rc<[u8]>> {
        self.layout.as_ref().map(|l| &l.flags)
    }
}

/// The heap.
pub struct Heap {
    space: Space,
    worklist: Vec<Gc>,
    /// The empty string (one shared cell, always live).
    empty: crate::string::JsStr,
    /// The one-unit ASCII strings, made on first use and always live (raw handles, 0 for
    /// not made yet).
    chars: Vec<u32>,
    /// Every cell allocated since the current interpreter activation's last safe point,
    /// rooted: Rust code may hold new objects, strings and `BigInt`s in locals while it runs
    /// more script (a getter, a `then` lookup, a callback). The
    /// interpreter truncates the list to its activation's base at each safe point (where every
    /// live value is in a register), and a top-level host call clears it.
    pub(crate) pins: Vec<Gc>,
    /// Estimated bytes of the cells marked so far in this collection.
    live_bytes: usize,
    /// Cells marked so far in this collection.
    marked: usize,
    /// Cells the last finished lazy sweep freed.
    freed_before: usize,
    /// UTF-16 copies of one-byte strings read through `Heap::units`, by raw handle (dropped at
    /// the next collection).
    widened: std::cell::RefCell<std::collections::BTreeMap<u32, Box<[u16]>>>,
    /// Bytes of `widened` copies made since the last collection (pacing).
    widened_bytes: std::cell::Cell<usize>,
    /// Objects' private elements, by the object's raw handle (most objects have none, so they
    /// live outside the object cell); an entry goes when its object dies. A hash map, not a
    /// `BTreeMap`: every private field access looks the object up here (a tree lookup cost
    /// classes-heavy code 8% of its instructions).
    privates:
        std::collections::HashMap<u32, Vec<(Atom, PrivateElement)>, crate::atoms::UnitsHashBuilder>,
    /// The weak containers marked in this collection (processed after marking).
    weak_seen: Vec<Gc>,
    /// The embedder's weak table: key to object, cleared of dead objects by each
    /// collection (see `Runtime::host_wrapper`).
    host_weak: BTreeMap<u64, Gc>,
    /// Keys of `host_weak` entries collections cleared, until the embedder takes them.
    freed_host_keys: Vec<u64>,
    /// Whether new objects and environments are pinned too (not while native code runs, which
    /// roots its objects in the runtime's scratch list).
    pub(crate) pin_objects: bool,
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
    /// The current collection is a minor one: it marks only young cells (old ones are live)
    /// and traces old cells only through the remembered set.
    minor: bool,
    /// Old cells the write barrier recorded since the last collection.
    remembered: Vec<Gc>,
    /// Old ropes flattened since the last collection (they now point at a young flat
    /// string; flattening happens behind `&Heap`).
    remembered_ropes: std::cell::RefCell<Vec<Gc>>,
    /// Every weak container (`WeakRef`, `FinalizationRegistry`, `WeakMap`, `WeakSet`) not
    /// yet collected: a minor collection must clear old containers' young referents too.
    weak_all: Vec<Gc>,
    /// Estimated bytes of old cells: the live size after the last major collection plus
    /// what minor collections promoted since.
    old_bytes: usize,
    /// A major collection runs once this many bytes were allocated since the last one.
    major_limit: usize,
    /// Bytes allocated since the last major collection (before the current cycle).
    allocated_since_major: usize,
    /// Multiplies the young generation's size while most of it survives (1–16).
    young_scale: usize,
    /// Major collections performed.
    pub major_collections: u64,
}

impl Default for Heap {
    fn default() -> Self {
        Self::new(SpaceOptions::default())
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

/// The least empty-region memory kept committed after a collection.
const RETAIN_MIN: usize = 4 << 20;

/// Slots in an object's first slots cell when nothing better is known.
const INITIAL_SLOTS: usize = 4;

/// The most inline slots slack tracking gives an object.
pub const MAX_INLINE_SLOTS: usize = 16;

/// The smallest allocation volume between collections. After a collection the next one runs
/// once as many bytes were allocated as survived (the heap at most doubles between
/// collections), so peak memory tracks the live size while a collection costs at most one
/// mark per allocated byte.
const MIN_GC_THRESHOLD: usize = 1 << 20;

/// Young bytes allocated between collections (a minor collection traces what survived of
/// them plus the remembered old cells).
const YOUNG_BYTES: usize = 1 << 20;

/// The least old-generation size a major collection waits for.
const MIN_MAJOR_LIMIT: usize = 1 << 20;

/// The bytes a sparse element holds (see [`external`]).
pub const SPARSE_ENTRY: usize = external::btree_entry::<u32, (Slot, crate::shape::Attrs)>();

/// The bytes of an object's private-element list besides its entries (its table slot).
const PRIVATES_ENTRY: usize = 2 * std::mem::size_of::<(u32, Vec<(Atom, PrivateElement)>)>();

/// The `malloc` memory an object owns outside its cell (estimated), for collection pacing:
/// cells are counted exactly by the space.
fn external_size(o: &Object) -> usize {
    let props = match &o.props {
        Props::Shaped(_) => 0,
        Props::Dict(d) => d.heap_bytes(),
    };
    let elems = match o.elements.view() {
        ElemsRef::Dense(v) => 8 + v.capacity() * 8,
        ElemsRef::Sparse(m) => std::mem::size_of::<Sparse>() + m.len() * SPARSE_ENTRY,
    };
    let kind = match &o.kind {
        ObjectKind::Map(m)
        | ObjectKind::Set(m)
        | ObjectKind::WeakMap(m)
        | ObjectKind::WeakSet(m) => m.heap_bytes(),
        ObjectKind::Generator(g) => g.frame.as_ref().map_or(0, |f| f.regs.len() * 16 + 128),
        ObjectKind::ArrayBuffer(b) => b.bytes.len(),
        _ => 0,
    };
    props + elems + kind
}

impl Heap {
    /// Creates an empty heap.
    #[must_use]
    pub fn new(options: SpaceOptions) -> Self {
        let space = Space::new(options);
        let empty = crate::string::JsStr(space.alloc_str16(&[]));
        Self {
            space,
            empty,
            chars: Vec::new(),
            pins: Vec::new(),
            live_bytes: 0,
            marked: 0,
            freed_before: 0,
            weak_seen: Vec::new(),
            privates: std::collections::HashMap::default(),
            widened: std::cell::RefCell::default(),
            widened_bytes: std::cell::Cell::new(0),
            host_weak: BTreeMap::new(),
            freed_host_keys: Vec::new(),
            pin_objects: false,
            worklist: Vec::new(),
            finalized: Vec::new(),
            gc_interval: None,
            bytes: 0,
            allocated_since_gc: 0,
            gc_threshold: MIN_GC_THRESHOLD,
            collections: 0,
            minor: false,
            remembered: Vec::new(),
            remembered_ropes: std::cell::RefCell::default(),
            weak_all: Vec::new(),
            old_bytes: 0,
            major_limit: MIN_MAJOR_LIMIT,
            allocated_since_major: 0,
            young_scale: 1,
            major_collections: 0,
        }
    }

    /// Roots a new cell until the next safe point (see `pins`).
    #[inline]
    pub(crate) fn pin(&mut self, g: Gc) {
        self.pins.push(g);
    }

    /// Counts `size` bytes of `malloc` memory a new cell owns (the cell itself is counted by
    /// the space).
    pub(crate) const fn account(&mut self, size: usize) {
        self.bytes += size;
        self.allocated_since_gc += size;
    }

    /// Bytes allocated since the last collection: cells (exact) plus `malloc` memory noted for
    /// them.
    #[inline]
    #[must_use]
    pub fn allocated_since_gc(&self) -> usize {
        self.allocated_since_gc
            + self.space.allocated()
            + self.widened_bytes.get()
            + external::pending()
    }

    /// The estimated live bytes ([`Heap::bytes`]) plus the storage grown outside the cell
    /// heap since the last collection (see [`external`]): what the heap bound limits.
    #[inline]
    #[must_use]
    pub fn bytes_now(&self) -> usize {
        self.bytes.saturating_add(external::pending())
    }

    /// Allocates an object with `slots` inline property slots (0: the default for its kind).
    pub fn alloc_with_slots(&mut self, o: Object, slots: usize) -> Gc {
        self.account(external_size(&o));
        if let Some(p) = o.proto {
            self.mark_proto(p);
        }
        let inline = if slots == 0 { INITIAL_SLOTS } else { slots };
        let g = self.space.alloc_object_inline(o, inline);
        if self.pin_objects {
            self.pin(g);
        }
        g
    }

    /// Allocates an object.
    pub fn alloc(&mut self, o: Object) -> Gc {
        self.account(external_size(&o));
        let weak = matches!(
            o.kind,
            ObjectKind::WeakRef(_)
                | ObjectKind::FinalizationRegistry(_)
                | ObjectKind::WeakMap(_)
                | ObjectKind::WeakSet(_)
        );
        if let Some(p) = o.proto {
            self.mark_proto(p);
        }
        let inline = match (&o.props, &o.kind) {
            (Props::Shaped(s), _) if s.capacity() > 0 => 0,
            (_, ObjectKind::Ordinary | ObjectKind::Host { .. }) => INITIAL_SLOTS,
            (_, ObjectKind::Function(_) | ObjectKind::Native(_) | ObjectKind::Bound(_)) => 3,
            (_, ObjectKind::Error(_)) => 2,
            _ => 0,
        };
        let g = if inline == 0 {
            self.space.alloc_object(o)
        } else {
            self.space.alloc_object_inline(o, inline)
        };
        if weak {
            self.weak_all.push(g);
        }
        if self.pin_objects {
            self.pin(g);
        }
        g
    }

    /// Object `g`'s private elements.
    #[must_use]
    pub fn privates(&self, g: Gc) -> &[(Atom, PrivateElement)] {
        if self.obj(g).has_private() {
            self.privates.get(&g.raw()).map_or(&[], Vec::as_slice)
        } else {
            &[]
        }
    }

    /// Adds a private element to object `g`, noting the growth (see [`external`]).
    pub fn push_private(&mut self, g: Gc, entry: (Atom, PrivateElement)) {
        let list = self.privates_mut(g);
        let cap = list.capacity();
        list.push(entry);
        external::note_vec::<(Atom, PrivateElement)>(cap, list.capacity());
        if cap == 0 {
            external::note(PRIVATES_ENTRY);
        }
    }

    /// Object `g`'s private elements, to change or add to.
    pub fn privates_mut(&mut self, g: Gc) -> &mut Vec<(Atom, PrivateElement)> {
        self.obj_mut(g).set_has_private();
        self.privates.entry(g.raw()).or_default()
    }

    /// The index of object `g`'s private element `name`.
    #[must_use]
    pub fn private_index(&self, g: Gc, name: Atom) -> Option<usize> {
        self.privates(g).iter().position(|(n, _)| *n == name)
    }

    /// Allocates an object whose kind payload lives in its own cell (`wrap` makes the kind;
    /// see `CellBox`). Function kinds get three inline slots (`length`, `name`, `prototype`).
    pub fn alloc_payload<T>(
        &mut self,
        proto: Option<Gc>,
        payload: T,
        wrap: fn(CellBox<T>) -> ObjectKind,
        inline: usize,
    ) -> Gc {
        let o = Object::new(proto, ObjectKind::Ordinary);
        self.account(external_size(&o));
        if let Some(p) = o.proto {
            self.mark_proto(p);
        }
        let g = self.space.alloc_object_payload(o, inline, payload, wrap);
        if self.pin_objects {
            self.pin(g);
        }
        g
    }

    /// Allocates a function object for closure `c` (the closure lives in the object's cell).
    pub fn alloc_closure(&mut self, proto: Option<Gc>, c: crate::object::Closure) -> Gc {
        self.alloc_payload(proto, c, ObjectKind::Function, 3)
    }

    /// Makes room for `extra` more shaped properties on object `g` (a bigger slots cell, sized
    /// from the slot hint or by doubling).
    pub fn reserve_slots(&mut self, g: Gc, extra: usize) {
        let Some(o) = self.space.object(g) else {
            return;
        };
        let Props::Shaped(s) = &o.props else {
            return;
        };
        if s.len() + extra <= s.capacity() {
            return;
        }
        let cap = (s.len() + extra).max(if s.capacity() == 0 {
            INITIAL_SLOTS
        } else {
            s.capacity() * 2
        });
        // Pacing counts the new cell (the space counts every cell).
        let grown = self.space.alloc_slots(s.as_slice(), cap);
        self.obj_mut(g).props = Props::Shaped(grown);
    }

    /// The packed form of `slot`, making an accessor's pair cell.
    pub fn pack(&self, slot: Slot) -> PackedSlot {
        match slot {
            Slot::Accessor { get, set } => self.space.alloc_accessor(get, set),
            Slot::Data(v) => PackedSlot::data(v),
            _ => PackedSlot::plain(&slot),
        }
    }

    /// Adds or replaces an own named property of object `g` (see `Object::put_named`).
    pub fn put_named(
        &mut self,
        g: Gc,
        shapes: &mut crate::shape::Shapes,
        key: Atom,
        slot: Slot,
        attrs: crate::shape::Attrs,
    ) {
        if self.obj(g).slots_full() {
            self.reserve_slots(g, 1);
        }
        let slot = self.pack(slot);
        self.obj_mut(g).put_named_packed(shapes, key, slot, attrs);
    }

    /// Gives object `g` the shaped properties `slots` described by `shape` (a fresh object
    /// built in one step).
    pub fn set_shaped_slots(&mut self, g: Gc, slots: &[Slot], shape: crate::shape::ShapeId) {
        let fits = matches!(&self.obj(g).props, Props::Shaped(s) if s.is_empty() && s.capacity() >= slots.len());
        if !fits {
            let fresh = self.space.alloc_slots(&[], slots.len());
            self.obj_mut(g).props = Props::Shaped(fresh);
        }
        for slot in slots {
            let packed = self.pack(slot.clone());
            if let Props::Shaped(s) = &mut self.obj_mut(g).props {
                s.push(packed);
            }
        }
        self.obj_mut(g).set_shape_id(shape);
    }

    /// Flags `p` as used as a prototype.
    fn mark_proto(&mut self, p: Gc) {
        if let Some(po) = self.space.object_mut(p) {
            po.set_is_proto();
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
            if o.is_proto() {
                shapes.bump_epoch();
            }
            o.proto = proto;
        }
    }

    /// Allocates an environment with `len` bindings, binding `i` starting as `init(i)` (`e`'s
    /// own `slots` are replaced).
    pub fn alloc_env(
        &mut self,
        e: Env,
        len: usize,
        init: impl FnMut(usize) -> crate::value::Val,
    ) -> Gc {
        let g = self.space.alloc_env(e, len, init);
        if self.pin_objects {
            self.pin(g);
        }
        g
    }

    /// Allocates a copy of environment `g` (a loop iteration's fresh bindings).
    pub fn copy_env(&mut self, g: Gc) -> Gc {
        let e = self.env(g);
        let copy = Env {
            slots: EnvSlots::EMPTY,
            parent: e.parent,
            layout: e.layout.clone(),
            with_object: e.with_object,
            extra_vars: e.extra_vars,
            var_scope: e.var_scope,
            module: e.module,
        };
        let n = self.space.alloc_env_copy(copy, g);
        if self.pin_objects {
            self.pin(n);
        }
        n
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
        let Some(o) = self.space.object(g) else {
            panic!("handle {} is not an object", g.0);
        };
        o
    }

    /// Mutably borrows an object.
    ///
    /// # Panics
    ///
    /// Panics if `g` is not a live object (an engine bug).
    #[inline]
    pub fn obj_mut(&mut self, g: Gc) -> &mut Object {
        // The write barrier: every store into a cell goes through a mutable borrow from here
        // or `env_mut`, so an old cell borrowed mutably is remembered (it may now point at
        // young cells) until the next collection traces it.
        if self.space.needs_remembering(g) {
            self.remember(g);
        }
        let Some(o) = self.space.object_mut(g) else {
            panic!("handle {} is not an object", g.0);
        };
        o
    }

    /// Borrows an environment.
    ///
    /// # Panics
    ///
    /// Panics if `g` is not a live environment (an engine bug).
    #[must_use]
    pub fn env(&self, g: Gc) -> &Env {
        let Some(e) = self.space.env(g) else {
            panic!("handle {} is not an environment", g.0);
        };
        e
    }

    /// Whether `g` is a live environment with a slot `i`.
    #[must_use]
    pub fn has_env_slot(&self, g: Gc, i: usize) -> bool {
        self.space.env(g).is_some_and(|e| i < e.slots.len())
    }

    /// Mutably borrows an environment.
    ///
    /// # Panics
    ///
    /// Panics if `g` is not a live environment (an engine bug).
    #[inline]
    pub fn env_mut(&mut self, g: Gc) -> &mut Env {
        // The write barrier (see `obj_mut`).
        if self.space.needs_remembering(g) {
            self.remember(g);
        }
        let Some(e) = self.space.env_mut(g) else {
            panic!("handle {} is not an environment", g.0);
        };
        e
    }

    /// Whether `g` is a live object cell.
    #[must_use]
    pub fn is_object(&self, g: Gc) -> bool {
        self.space.object(g).is_some()
    }

    /// Calls `f` for every live object.
    pub fn for_each_object(&self, mut f: impl FnMut(&Object)) {
        for (_, o) in self.space.objects() {
            f(o);
        }
    }

    /// Bytes of cell memory held from the system (regions).
    #[must_use]
    pub fn committed_bytes(&self) -> usize {
        self.space.committed_bytes()
    }

    /// Whether the cell space is close to its address-space limit (a collection is due, and
    /// a heap that stays this full must stop the script).
    #[must_use]
    pub fn near_capacity(&self) -> bool {
        self.space.committed_bytes() > self.space.capacity() / 8 * 7
    }

    /// Number of live cells.
    #[must_use]
    pub fn live_cells(&self) -> usize {
        self.space.live_cells()
    }

    // ----- marking -----

    /// Marks a handle as reachable.
    pub fn mark(&mut self, g: Gc) {
        // A minor collection does not trace into old cells (they are live).
        if self.minor && self.space.is_old(g) {
            return;
        }
        if self.space.mark(g) {
            match self.space.kind(g) {
                // Leaves: account for them now instead of a trip through the worklist.
                space::KIND_STR16 | space::KIND_STR8 | space::KIND_BIGINT | space::KIND_SLOTS => {
                    self.live_bytes += self.space.cell_bytes(g);
                    self.marked += 1;
                }
                _ => self.worklist.push(g),
            }
        }
    }

    /// Marks a value's referent.
    pub(crate) fn mark_val(&mut self, v: &crate::value::Val) {
        if let Some(g) = v.as_cell() {
            self.mark(g);
        }
    }

    /// Marks a value's cell, if it has one.
    pub fn mark_value(&mut self, v: &Value) {
        if let Some(g) = v.as_cell() {
            self.mark(g);
        }
    }

    /// Whether the current collection found `g` live (marked, or old in a minor one).
    fn is_marked(&self, g: Gc) -> bool {
        self.space.is_live(g)
    }

    fn trace_slot(refs: &mut Vec<Gc>, s: &Slot) {
        match s {
            Slot::Data(v) => refs.extend(v.as_cell()),
            Slot::LazyPrototype | Slot::LazyBuiltin(_) => {}
            Slot::Accessor { get, set } => {
                refs.extend(get.iter().copied());
                refs.extend(set.iter().copied());
            }
        }
    }

    fn push_value(refs: &mut Vec<Gc>, v: &Value) {
        refs.extend(v.as_cell());
    }

    fn trace_generator(refs: &mut Vec<Gc>, g: &GeneratorData) {
        if let Some(f) = &g.frame {
            refs.extend(f.regs.iter().filter_map(crate::value::Val::as_cell));
            refs.extend(f.env.iter().copied());
            refs.extend(f.this.as_cell());
            refs.extend(f.callee.iter().copied());
            refs.extend(f.new_target.as_cell());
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
    /// Pushes the cells `g` refers to; returns its estimated size (for collection pacing).
    fn children(&self, g: Gc, refs: &mut Vec<Gc>) -> usize {
        if let Some(e) = self.space.env(g) {
            refs.extend(e.slots.iter().filter_map(crate::value::Val::as_cell));
            refs.extend(e.parent.iter().copied());
            refs.extend(e.with_object.iter().copied());
            refs.extend(e.extra_vars.iter().copied());
            return self.space.cell_bytes(g);
        }
        let Some(o) = self.space.object(g) else {
            self.rope_children(g, refs);
            return self.space.cell_bytes(g);
        };
        {
            refs.extend(o.proto.iter().copied());
            match &o.props {
                Props::Shaped(slots) => {
                    if let Some(p) = slots.cell_payload() {
                        refs.push(self.space.cell_of_payload(p.cast()));
                    }
                    for &s in slots.as_slice() {
                        if let Some(v) = s.as_data() {
                            refs.extend(v.as_cell());
                        } else if let Some(pair) = s.pair() {
                            // The pair cell is a leaf: its functions are traced here.
                            refs.push(self.space.cell_of_payload(pair));
                            Self::trace_slot(refs, &s.unpack());
                        }
                    }
                }
                Props::Dict(d) => {
                    for s in d.slots() {
                        Self::trace_slot(refs, s);
                    }
                }
            }
            match o.elements.view() {
                ElemsRef::Dense(v) => {
                    refs.extend(v.iter().filter_map(crate::value::Val::as_cell));
                }
                ElemsRef::Sparse(m) => {
                    for (s, _) in m.values() {
                        Self::trace_slot(refs, s);
                    }
                }
            }
            let privates = if o.has_private() {
                self.privates.get(&g.raw()).map_or(&[][..], Vec::as_slice)
            } else {
                &[]
            };
            for (_, p) in privates {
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
                    for fr in c.fields() {
                        Self::push_value(refs, &fr.key);
                        refs.extend(fr.init.iter().copied());
                    }
                    for (_, p) in c.private_methods() {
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
                    } else if let PromiseState::Fulfilled(v) | PromiseState::Rejected(v) = &p.state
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
                ObjectKind::RegExpStringIterator(r) => {
                    Self::push_value(refs, &r.regexp);
                    refs.push(r.string.0);
                }
                ObjectKind::AsyncFromSyncIterator(p) => {
                    Self::push_value(refs, &p.0);
                    Self::push_value(refs, &p.1);
                }
                ObjectKind::Intl(i) => {
                    for v in i.values() {
                        Self::push_value(refs, v);
                    }
                }
                ObjectKind::IteratorHelper(h) => {
                    Self::push_value(refs, &h.iterated.0);
                    Self::push_value(refs, &h.iterated.1);
                    Self::push_value(refs, &h.func);
                    if let Some((i, n)) = &h.inner {
                        Self::push_value(refs, i);
                        Self::push_value(refs, n);
                    }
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
                | ObjectKind::Host { .. }
                | ObjectKind::Array { .. }
                | ObjectKind::Error(_)
                | ObjectKind::Boolean(_)
                | ObjectKind::Number(_)
                | ObjectKind::Symbol(_)
                | ObjectKind::Date(_)
                | ObjectKind::ArrayBuffer(_) => {}
                ObjectKind::String(s) => refs.push(s.0),
                ObjectKind::BigInt(b) => refs.push(b.0),
                ObjectKind::StringIterator(it) => refs.extend(it.0.map(|s| s.0)),
                ObjectKind::RegExp(r) => {
                    refs.push(r.source.0);
                    refs.push(r.flags.0);
                }
                ObjectKind::TypedArray(t) => refs.push(t.buffer),
                ObjectKind::DataView(v) => refs.push(v.buffer),
            }
        }
        let privates = if o.has_private() {
            self.privates.get(&g.raw()).map_or(0, |p| {
                PRIVATES_ENTRY + p.capacity() * std::mem::size_of::<(Atom, PrivateElement)>()
            })
        } else {
            0
        };
        self.space.cell_bytes(g) + external_size(o) + privates
    }

    /// Processes the mark worklist.
    pub fn trace(&mut self) {
        let mut refs = Vec::with_capacity(64);
        while let Some(g) = self.worklist.pop() {
            refs.clear();
            self.live_bytes += self.children(g, &mut refs);
            self.marked += 1;
            for &r in &refs {
                self.mark(r);
            }
        }
    }

    /// The embedder's weak entry for `key`.
    pub(crate) fn host_weak(&self, key: u64) -> Option<Gc> {
        self.host_weak.get(&key).copied()
    }

    /// Sets the embedder's weak entry for `key` to the live object `g`.
    pub(crate) fn set_host_weak(&mut self, key: u64, g: Gc) {
        self.host_weak.insert(key, g);
    }

    /// Removes the embedder's weak entry for `key`.
    pub(crate) fn remove_host_weak(&mut self, key: u64) {
        self.host_weak.remove(&key);
    }

    /// The keys of weak entries collections cleared since the last call.
    pub(crate) fn take_freed_host_keys(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.freed_host_keys)
    }

    /// Clears weak references to unmarked objects and collects finalization callbacks.
    fn clear_weak(&mut self) {
        // The embedder's weak table only ever holds live objects: each collection drops the
        // dead (before the lazy sweep, while mark bits still say who lives).
        if !self.host_weak.is_empty() {
            let space = &self.space;
            let freed = &mut self.freed_host_keys;
            self.host_weak.retain(|&key, &mut g| {
                let live = space.is_live(g);
                if !live {
                    freed.push(key);
                }
                live
            });
        }
        // Dead objects' private elements go before their cells can be reused.
        let space = &self.space;
        self.privates
            .retain(|&raw, _| space.is_live(Gc::from_raw(raw)));
        let weak = std::mem::take(&mut self.weak_seen);
        for g in weak {
            let dead =
                |heap: &Self, v: &Value| matches!(v, Value::Object(t) if !heap.is_marked(*t));
            match &self.obj(g).kind {
                ObjectKind::WeakRef(target) => {
                    if dead(self, target)
                        && let ObjectKind::WeakRef(target) = &mut self.obj_mut(g).kind
                    {
                        **target = Value::Undefined;
                    }
                }
                ObjectKind::FinalizationRegistry(r) => {
                    let cleanup = r.cleanup.clone();
                    let verdicts: Vec<(bool, bool)> = r
                        .cells
                        .iter()
                        .map(|(target, _, token)| (dead(self, target), dead(self, token)))
                        .collect();
                    let ObjectKind::FinalizationRegistry(r) = &mut self.obj_mut(g).kind else {
                        continue;
                    };
                    let mut kept = Vec::with_capacity(r.cells.len());
                    let mut finalized = Vec::new();
                    for ((target, held, mut token), (dead_target, dead_token)) in
                        std::mem::take(&mut r.cells).into_iter().zip(verdicts)
                    {
                        if dead_target {
                            finalized.push((cleanup.clone(), held));
                            continue;
                        }
                        if dead_token {
                            token = Value::Undefined;
                        }
                        kept.push((target, held, token));
                    }
                    r.cells = kept;
                    self.finalized.extend(finalized);
                }
                ObjectKind::WeakMap(m) | ObjectKind::WeakSet(m) => {
                    let dead_keys: Vec<crate::object::MapKey> = m
                        .entries
                        .iter()
                        .flatten()
                        .filter(|(k, _)| dead(self, k))
                        .map(|(k, _)| crate::object::MapKey::from_value(k, self))
                        .collect();
                    if let ObjectKind::WeakMap(m) | ObjectKind::WeakSet(m) =
                        &mut self.obj_mut(g).kind
                    {
                        for k in dead_keys {
                            m.delete(&k);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Starts a collection, before any root is marked: finishes the previous lazy sweep (so
    /// every mark bit is clear and every dead cell free) and returns empty regions beyond the
    /// retention budget to the system.
    pub fn prepare_collection(&mut self, minor: bool) {
        self.widened.get_mut().clear();
        self.widened_bytes.set(0);
        self.freed_before = self.space.finish_sweep();
        self.minor = minor;
        self.space.set_minor(minor);
        // Keep a quarter of the live size (at least 4 MiB) of empty regions committed for
        // reuse; return the rest. Stress runs return everything, so a stale handle into a freed
        // region faults in protected mode.
        let retain = if self.gc_interval.is_some() {
            0
        } else {
            (self.bytes / 4).max(RETAIN_MIN)
        };
        self.space.trim(retain);
        self.live_bytes = 0;
        self.marked = 0;
        self.weak_seen.clear();
    }

    /// Finishes a collection after all roots were marked: ephemerons, weak clearing and sweep.
    /// Returns the number of freed cells.
    pub fn finish_collection(&mut self) -> usize {
        self.mark(self.empty.0);
        for i in 0..self.chars.len() {
            if self.chars[i] != 0 {
                self.mark(Gc::from_raw(self.chars[i]));
            }
        }
        for i in 0..self.pins.len() {
            self.mark(self.pins[i]);
        }
        if self.minor {
            self.mark_remembered();
        } else {
            self.mark_immortal_children();
        }
        self.trace();
        // The weak containers still alive (marked, or old in a minor collection).
        let mut weak_all = std::mem::take(&mut self.weak_all);
        weak_all.retain(|&g| self.is_marked(g));
        self.weak_all = weak_all;
        self.weak_seen.clone_from(&self.weak_all);
        // Ephemeron fixpoint for WeakMap: a value is live if its map and key are live.
        loop {
            let mut newly = Vec::new();
            for &g in &self.weak_seen {
                if let ObjectKind::WeakMap(m) = &self.obj(g).kind {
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
        if self.minor && self.gc_interval.is_some() {
            self.verify_generations();
        }
        // The remembered set is consumed: the cells it named are traced (minor) or every
        // live cell is (major), and the sweep makes this collection's survivors old.
        for g in std::mem::take(&mut self.remembered) {
            self.space.forget(g);
        }
        self.remembered_ropes.get_mut().clear();
        // The sweep is lazy (see `Space::begin_sweep`): the pause ends here.
        let live_bytes = self.live_bytes;
        self.space.begin_sweep(self.marked, self.minor);
        let freed = self.freed_before;
        let young_allocated = self.allocated_since_gc();
        // A major collection measured every survivor's outside storage again
        // (`external_size`); a minor one only the young cells', so what grew outside the heap
        // stays counted with the old generation (young cells' growth then counts twice until
        // the next major collection, which keeps the bound conservative).
        let external = external::take();
        if self.minor {
            self.old_bytes += live_bytes + external;
            // Most of the young generation surviving means minor collections only move work
            // forward (every survivor is traced again by the next major one): collect the
            // young generation less often until survival drops.
            if live_bytes * 2 > young_allocated {
                self.young_scale = (self.young_scale * 2).min(16);
            } else if live_bytes * 5 < young_allocated {
                self.young_scale = (self.young_scale / 2).max(1);
            }
        } else {
            self.old_bytes = live_bytes;
            self.major_limit = live_bytes.max(MIN_MAJOR_LIMIT);
            self.allocated_since_major = 0;
            self.major_collections += 1;
        }
        self.bytes = self.old_bytes;
        self.allocated_since_major += young_allocated;
        self.allocated_since_gc = 0;
        self.space.take_allocated();
        // The young generation grows with the old one (an eighth of it, 1–8 MiB): a big heap's
        // collections each cost its roots and remembered cells, so they come less often.
        self.gc_threshold = self.gc_interval.unwrap_or_else(|| {
            (self.old_bytes / 8).clamp(YOUNG_BYTES, 8 * YOUNG_BYTES) * self.young_scale
        });
        self.collections += 1;
        freed
    }

    /// [`Heap::obj_mut`] for a borrow that stores only `v` (and plain data): the barrier is
    /// needed only when `v` is a cell, since a number or other immediate cannot make an
    /// old-to-young edge.
    ///
    /// # Panics
    ///
    /// Panics if `g` is not a live object (an engine bug).
    #[inline]
    pub fn obj_mut_storing(&mut self, g: Gc, v: &crate::value::Val) -> &mut Object {
        if v.as_cell().is_some() && self.space.needs_remembering(g) {
            self.remember(g);
        }
        let Some(o) = self.space.object_mut(g) else {
            panic!("handle {} is not an object", g.0);
        };
        o
    }

    /// [`Heap::env_mut`] for a borrow that stores only `v` (see `obj_mut_storing`).
    ///
    /// # Panics
    ///
    /// Panics if `g` is not a live environment (an engine bug).
    #[inline]
    pub fn env_mut_storing(&mut self, g: Gc, v: &crate::value::Val) -> &mut Env {
        if v.as_cell().is_some() && self.space.needs_remembering(g) {
            self.remember(g);
        }
        let Some(e) = self.space.env_mut(g) else {
            panic!("handle {} is not an environment", g.0);
        };
        e
    }

    /// Takes over regions of cells copied in from a realm image (see
    /// [`space::Space::adopt_regions`]); returns the cage base the image's bytes go to.
    ///
    /// # Panics
    ///
    /// Panics if the heap already allocated cells, or a description is invalid.
    pub fn adopt_regions(&mut self, regions: &[AdoptRegion]) -> std::ptr::NonNull<u8> {
        self.space.adopt_regions(regions);
        self.space.base()
    }

    /// Rewrites cell `g`'s raw internal addresses after cells moved (see
    /// [`space::Space::relocate_cell`]).
    ///
    /// # Safety
    ///
    /// As for [`space::Space::relocate_cell`].
    pub unsafe fn relocate_cell(&mut self, g: Gc, map: Relocate<'_>) {
        // SAFETY: the caller's contract.
        unsafe { self.space.relocate_cell(g, map) };
    }

    /// The write barrier's slow path: records old cell `g` in the remembered set.
    #[cold]
    #[inline(never)]
    fn remember(&mut self, g: Gc) {
        if self.space.remember(g) {
            self.remembered.push(g);
        }
    }

    /// A minor collection's extra roots: old cells written since the last collection may
    /// point at young ones, so their children are marked (the old cells themselves stay
    /// unmarked: they are live).
    fn mark_remembered(&mut self) {
        let mut refs = Vec::new();
        let remembered = std::mem::take(&mut self.remembered);
        for &g in &remembered {
            refs.clear();
            self.children(g, &mut refs);
            for &r in &refs {
                self.mark(r);
            }
        }
        self.remembered = remembered;
        let ropes = std::mem::take(self.remembered_ropes.get_mut());
        for &g in &ropes {
            refs.clear();
            self.rope_children(g, &mut refs);
            for &r in &refs {
                self.mark(r);
            }
        }
    }

    /// A major collection's extra roots: immortal (adopted image) cells are never marked,
    /// so their children are marked here.
    fn mark_immortal_children(&mut self) {
        let mut refs = Vec::new();
        for g in self.space.immortal_cells() {
            if self.space.is_live(g) {
                refs.clear();
                self.children(g, &mut refs);
                for &r in &refs {
                    self.mark(r);
                }
            }
        }
    }

    /// Whether the next collection should be a major one: the old generation outgrew its
    /// limit, the cage is nearly full, or (GC stress) every fourth collection, so stress runs
    /// exercise both kinds.
    #[must_use]
    pub fn major_due(&self) -> bool {
        if self.gc_interval.is_some() {
            return self.collections.is_multiple_of(4);
        }
        // As many bytes allocated since the last major collection as it left live: the same
        // full traces a non-generational heap paced on its live size makes, with minor
        // collections between them reclaiming young garbage early.
        self.allocated_since_major + self.allocated_since_gc() > self.major_limit
            || self.near_capacity()
    }

    /// GC-stress check after a minor collection's marking: every live cell's children are
    /// live, so no old cell points at an unmarked young cell the barrier missed.
    ///
    /// # Panics
    ///
    /// Panics on such an edge (a missing write barrier).
    fn verify_generations(&self) {
        let mut refs = Vec::new();
        for g in self.space.all_cells() {
            if !self.space.is_live(g) {
                continue;
            }
            refs.clear();
            self.children(g, &mut refs);
            for &r in &refs {
                assert!(
                    self.space.is_live(r),
                    "write barrier missed: live cell {} (old: {}) points at dead young cell {}",
                    g.raw(),
                    self.space.is_old(g),
                    r.raw()
                );
            }
        }
    }
}
