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
mod image;
mod slots;
mod space;
mod strings;

pub use elements::{DenseVec, Elements, ElemsMut, ElemsRef, Iter as DenseIter, Sparse};
pub use slots::{CellBox, EnvSlots, PackedSlot, Relocate, SlotVec};
use std::collections::BTreeMap;

pub use bmux_vmem::{limit_free_memory, release_free_memory, release_thread_memory};
pub use image::{Declined, HeapImage, Names};
#[cfg(test)]
pub(crate) use space::FAIL_MID_RESTORE;
use space::Space;
use space::Traced;
pub use space::{AdoptRegion, SpaceOptions, StrUnits, try_reserve};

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
    pub layout: Option<std::sync::Arc<crate::bytecode::EnvLayout>>,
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
    pub fn names(&self) -> Option<&std::sync::Arc<[Atom]>> {
        self.layout.as_ref().map(|l| &l.names)
    }

    /// Slot flags (bit 0 const, bit 1 lexical), for dynamic assignment checks.
    #[must_use]
    pub fn consts(&self) -> Option<&std::sync::Arc<[u8]>> {
        self.layout.as_ref().map(|l| &l.flags)
    }
}

/// The heap.
pub struct Heap {
    space: Space,
    /// The current collection's marking state.
    marker: Marker,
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
    /// Cells the last finished lazy sweep freed.
    freed_before: usize,
    /// UTF-16 copies of one-byte strings read through `Heap::units`, by raw handle (dropped at
    /// the next collection).
    widened: std::cell::RefCell<std::collections::BTreeMap<u32, Box<[u16]>>>,
    /// Bytes of `widened` copies made since the last collection (pacing).
    widened_bytes: std::cell::Cell<usize>,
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
    /// Bytes the young generation gets at least, and a major collection waits for: by default
    /// [`YOUNG_BYTES`] and [`MIN_MAJOR_LIMIT`].
    least: (usize, usize),
    /// Old cells the write barrier recorded since the last collection.
    remembered: Vec<Gc>,
    /// Old ropes flattened since the last collection (they now point at a young flat
    /// string; flattening happens behind `&Heap`).
    remembered_ropes: std::cell::RefCell<Vec<Gc>>,
    /// Every weak container (`WeakRef`, `FinalizationRegistry`, `WeakMap`, `WeakSet`) not
    /// yet collected: a minor collection must clear old containers' young referents too.
    weak_all: Vec<Gc>,
    /// Every object flagged as a prototype (see [`Object::is_proto`]) not yet collected.
    /// Inline caches name prototypes by cell index, checked against the prototype epoch, so
    /// a collection that frees a prototype starts a new epoch: its cell may next hold another
    /// object that becomes a prototype with no epoch change of its own.
    protos: Vec<Gc>,
    /// Whether the last collection freed a prototype (taken by [`Heap::take_freed_proto`]).
    freed_proto: bool,
    /// Estimated bytes of old cells: the live size after the last major collection plus
    /// what minor collections promoted since.
    old_bytes: usize,
    /// A major collection runs once this many bytes were allocated since the last one.
    major_limit: usize,
    /// Bytes allocated since the last major collection (before the current cycle).
    allocated_since_major: usize,
    /// Multiplies the young generation's size while most of it survives (1–16).
    young_scale: usize,
    /// The last minor collection found most of its young generation alive.
    young_survives: bool,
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
const MIN_GC_THRESHOLD: usize = 1 << 18;

/// Young bytes allocated between collections (a minor collection traces what survived of
/// them plus the remembered old cells). Small: a script whose young objects mostly die (React
/// style renders) then peaks near its live size, and minor collections cost what survives.
const YOUNG_BYTES: usize = 1 << 18;

/// The most young bytes between collections before scaling: a big heap with a high survival
/// rate (splay) pays for each minor collection in cache misses, so it keeps them rare.
const MAX_YOUNG_BYTES: usize = 8 << 20;

/// The least allocation volume a major collection waits for (its limit is the live size the
/// last one found, at least this). Under the 1 MiB it was, a script whose live size is a few
/// hundred KiB peaks lower; under about 768 KiB, its major collections (each a trace of the
/// whole live heap) cost more than the gate allows (React-style hooks).
const MIN_MAJOR_LIMIT: usize = 3 << 18;

/// The bytes a sparse element holds (see [`external`]).
pub const SPARSE_ENTRY: usize = external::btree_entry::<u32, (Slot, crate::shape::Attrs)>();

/// The `malloc` memory an object owns outside its cell (estimated), for collection pacing:
/// cells are counted exactly by the space.
fn external_size(o: &Object) -> usize {
    let props = match &o.props {
        Props::Shaped(_) => 0,
        Props::Dict(d) => d.heap_bytes(),
    };
    let elems = match o.elements.view() {
        ElemsRef::Dense(v) => v.heap_bytes(),
        ElemsRef::Sparse(m) => std::mem::size_of::<Sparse>() + m.len() * SPARSE_ENTRY,
    };
    let kind = match &o.kind {
        ObjectKind::Map(m)
        | ObjectKind::Set(m)
        | ObjectKind::WeakMap(m)
        | ObjectKind::WeakSet(m) => m.heap_bytes(),
        ObjectKind::Generator(g) => g.frame.as_ref().map_or(0, |f| f.regs.len() * 16 + 128),
        ObjectKind::ArrayBuffer(b) => boxed::<crate::object::BufferData>() + b.held(),
        ObjectKind::TypedArray(_) => boxed::<crate::object::TypedArrayData>(),
        ObjectKind::DataView(_) => boxed::<crate::object::ViewData>(),
        ObjectKind::List(list) => list.heap_bytes(),
        ObjectKind::WeakRef(_) => boxed::<Value>(),
        ObjectKind::Arguments { map, .. } => {
            boxed::<Vec<Option<u32>>>() + map.capacity() * size_of::<Option<u32>>()
        }
        ObjectKind::Native(n) => n.data.capacity() * size_of::<Value>(),
        ObjectKind::StringIterator(_) => boxed::<(Option<crate::string::JsStr>, usize)>(),
        ObjectKind::RegExpStringIterator(_) => boxed::<crate::object::RegExpStringIteratorData>(),
        ObjectKind::AsyncFromSyncIterator(_) => boxed::<(Value, Value)>(),
        ObjectKind::IteratorHelper(_) => boxed::<crate::object::IteratorHelperData>(),
        ObjectKind::Intl(_) => INTL_BYTES,
        ObjectKind::Namespace(n) => namespace_bytes(n),
        ObjectKind::ForIn(f) => f.heap_bytes(),
        ObjectKind::Promise(p) => p.heap_bytes(),
        ObjectKind::Bound(b) => b.heap_bytes(),
        ObjectKind::RegExp(r) => r.heap_bytes(),
        ObjectKind::Error(Some(s)) => s.heap_bytes(),
        ObjectKind::CallSite(_) => boxed::<crate::runtime::call_sites::CallSite>(),
        ObjectKind::FinalizationRegistry(r) => r.heap_bytes(),
        ObjectKind::DisposableStack(s) => s.heap_bytes(),
        _ => 0,
    };
    props + elems + kind
}

/// The `malloc` bytes of a box of `T`.
const fn boxed<T>() -> usize {
    size_of::<T>() + external::BLOCK
}

/// The `malloc` bytes of an `Intl` service object (estimated: its settings and their text).
const INTL_BYTES: usize = 1024;

/// The `malloc` bytes of a module namespace object.
const fn namespace_bytes(n: &crate::module::NamespaceData) -> usize {
    boxed::<crate::module::NamespaceData>()
        + n.bindings.capacity() * size_of::<(crate::value::Atom, crate::module::NsBinding)>()
}

impl Heap {
    /// Creates an empty heap.
    #[must_use]
    pub fn new(options: SpaceOptions) -> Self {
        let space = Space::new(options);
        let empty = crate::string::JsStr(space.alloc_str16(&[]));
        Self::with_space(space, empty)
    }

    /// A heap over `space`, with `empty` its empty string.
    fn with_space(space: Space, empty: crate::string::JsStr) -> Self {
        Self {
            space,
            empty,
            chars: Vec::new(),
            pins: Vec::new(),
            marker: Marker::default(),
            freed_before: 0,
            weak_seen: Vec::new(),
            widened: std::cell::RefCell::default(),
            widened_bytes: std::cell::Cell::new(0),
            host_weak: BTreeMap::new(),
            freed_host_keys: Vec::new(),
            pin_objects: false,
            finalized: Vec::new(),
            gc_interval: None,
            least: (YOUNG_BYTES, MIN_MAJOR_LIMIT),
            bytes: 0,
            allocated_since_gc: 0,
            gc_threshold: MIN_GC_THRESHOLD,
            collections: 0,
            remembered: Vec::new(),
            remembered_ropes: std::cell::RefCell::default(),
            weak_all: Vec::new(),
            protos: Vec::new(),
            freed_proto: false,
            old_bytes: 0,
            major_limit: MIN_MAJOR_LIMIT,
            allocated_since_major: 0,
            young_scale: 1,
            young_survives: false,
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

    /// Makes the next safe point collect.
    pub(crate) const fn request_collection(&mut self) {
        self.allocated_since_gc += self.gc_threshold;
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

    /// The part of [`Self::allocated_since_gc`] that [`Self::bytes_now`] leaves out: cells made
    /// since the last collection, and widened copies of strings.
    pub(crate) const fn uncollected_bytes(&self) -> usize {
        self.space.allocated() + self.widened_bytes.get()
    }

    /// Gives the young generation at least `bytes` (256 KiB to 8 MiB) from now on, and major
    /// collections four times as many to wait for.
    pub(crate) fn set_young_bytes(&mut self, bytes: usize) {
        let young = bytes.clamp(YOUNG_BYTES, MAX_YOUNG_BYTES);
        self.least = (young, (4 * young).max(MIN_MAJOR_LIMIT));
        self.major_limit = self.major_limit.max(self.least.1);
        self.pace_young();
    }

    /// Makes the next collection due after at most `bytes` of allocation (or 256 KiB).
    pub(crate) fn pace_within(&mut self, bytes: usize) {
        self.gc_threshold = self.gc_threshold.min(bytes.max(YOUNG_BYTES));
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
            (Props::Dict(_), _) => 0,
            (_, ObjectKind::Ordinary | ObjectKind::Host { .. } | ObjectKind::Guarded(_)) => {
                INITIAL_SLOTS
            }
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

    /// [`Heap::put_named`] for a name `g` is known not to have (the caller looked it up): the
    /// addition does not look it up again.
    pub fn put_new_named(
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
        self.obj_mut(g)
            .put_new_named_packed(shapes, key, slot, attrs);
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

    /// Gives the shaped object `dst`, which has no named properties, a copy of the shaped
    /// object `src`'s slots and its shape (`Object.assign` onto an empty object). Returns
    /// false, changing nothing, unless every slot of `src` is a data slot.
    pub fn copy_shaped_slots(&mut self, dst: Gc, src: Gc) -> bool {
        let (shape, len) = {
            let Some(o) = self.space.object(src) else {
                return false;
            };
            let Props::Shaped(s) = &o.props else {
                return false;
            };
            if s.as_slice().iter().any(|p| p.as_data().is_none()) {
                return false;
            }
            (o.shape_id(), s.len())
        };
        let fits =
            matches!(&self.obj(dst).props, Props::Shaped(s) if s.is_empty() && s.capacity() >= len);
        if fits {
            for i in 0..len {
                let Props::Shaped(s) = &self.obj(src).props else {
                    unreachable!("checked above")
                };
                let packed = s.as_slice()[i];
                if let Props::Shaped(d) = &mut self.obj_mut(dst).props {
                    d.push(packed);
                }
            }
            self.note_growth(len * std::mem::size_of::<PackedSlot>());
        } else {
            let Some(Props::Shaped(s)) = self.space.object(src).map(|o| &o.props) else {
                unreachable!("checked above")
            };
            let fresh = self.space.alloc_slots(s.as_slice(), len);
            self.obj_mut(dst).props = Props::Shaped(fresh);
        }
        self.obj_mut(dst).set_shape_id(shape);
        true
    }

    /// The young generation's scale (see `young_scale`).
    #[cfg(test)]
    pub(crate) const fn young_scale(&self) -> usize {
        self.young_scale
    }

    /// Whether `g` is an adopted image cell, and whether the heap lists it as a prototype.
    #[cfg(test)]
    pub(crate) fn immortal_and_listed(&self, g: Gc) -> (bool, bool) {
        (
            self.space.immortal_cells().any(|c| c == g),
            self.protos.contains(&g),
        )
    }

    /// Flags `p` as used as a prototype.
    pub(crate) fn mark_proto(&mut self, p: Gc) {
        if let Some(po) = self.space.object_mut(p)
            && !po.is_proto()
        {
            po.set_is_proto();
            self.protos.push(p);
        }
    }

    /// Whether a collection freed a prototype since this was last called (the runtime then
    /// starts a new prototype epoch; see `Heap::protos`).
    pub const fn take_freed_proto(&mut self) -> bool {
        std::mem::replace(&mut self.freed_proto, false)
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
    #[inline]
    pub fn mark(&mut self, g: Gc) {
        self.marker.mark(&self.space, g);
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
    pub(crate) fn is_marked(&self, g: Gc) -> bool {
        self.space.is_live(g)
    }

    /// Processes the mark worklist: each queued cell's children are marked straight from the
    /// cell (no intermediate list), leaves counted on the spot.
    pub fn trace(&mut self) {
        let Self { space, marker, .. } = self;
        while let Some(g) = marker.worklist.pop() {
            let bytes = children(space, g, &mut Marking { space, marker });
            marker.live_bytes += bytes;
            marker.marked += 1;
        }
    }

    /// Marks what weak maps hold: a value is alive if its map and its key are. Either may be
    /// alive only through such a value, so this goes on until nothing new is found. Each entry is
    /// looked at once: one whose key is not marked waits under its key.
    ///
    /// When nothing is left, `mark_more` marks what is alive for another reason, if there is
    /// something (see [`Heap::finish_collection`]).
    fn trace_weak_maps(&mut self, mark_more: MarkMore<'_>) {
        let mut waiting: BTreeMap<Gc, Vec<Gc>> = BTreeMap::new();
        // The cells marked since `mark_more` was called.
        let mut found: Option<Vec<Gc>> = None;
        // The maps whose entries are still to be looked at.
        let mut maps: Vec<Gc> = (self.weak_all.iter().copied())
            .filter(|&g| self.is_marked(g))
            .collect();
        loop {
            let Self { space, marker, .. } = self;
            for map in std::mem::take(&mut maps) {
                let Some(ObjectKind::WeakMap(m)) = space.object(map).map(|o| &o.kind) else {
                    continue;
                };
                for (key, value) in m.entries.iter().flatten() {
                    let Some(value) = value.as_cell().filter(|&g| !space.is_live(g)) else {
                        continue;
                    };
                    match key {
                        Value::Object(key) if !space.is_live(*key) => {
                            waiting.entry(*key).or_default().push(value);
                        }
                        _ => marker.mark(space, value),
                    }
                }
            }
            while let Some(g) = marker.worklist.pop() {
                let bytes = children(space, g, &mut Marking { space, marker });
                marker.live_bytes += bytes;
                marker.marked += 1;
                if let Some(found) = &mut found {
                    found.push(g);
                }
                for value in waiting.remove(&g).into_iter().flatten() {
                    marker.mark(space, value);
                }
                if (space.object(g)).is_some_and(|o| matches!(o.kind, ObjectKind::WeakMap(_))) {
                    maps.push(g);
                }
            }
            if maps.is_empty() {
                if !mark_more(self, found.as_deref()) {
                    return;
                }
                found = Some(Vec::new());
            }
        }
    }

    /// Marks the children of `g` (which stays as it is: old in a minor collection, immortal
    /// in a major one).
    fn mark_children(&mut self, g: Gc) {
        let Self { space, marker, .. } = self;
        children(space, g, &mut Marking { space, marker });
    }

    /// Calls `f` with every realm that a cell needs that the current collection found live.
    pub(crate) fn for_each_realm_use(&self, cells: Option<&[Gc]>, f: impl FnMut(RealmUse)) {
        let mut uses = RealmUses(f);
        if let Some(cells) = cells {
            for &g in cells {
                children(&self.space, g, &mut uses);
            }
            return;
        }
        for g in self.space.all_cells() {
            if self.space.is_live(g) {
                children(&self.space, g, &mut uses);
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

    /// Finishes the lazy sweep of the last collection now (every dead cell freed).
    pub(crate) fn finish_sweep(&mut self) {
        self.freed_before += self.space.finish_sweep();
    }

    /// Starts a collection, before any root is marked: finishes the previous lazy sweep (so
    /// every mark bit is clear and every dead cell free) and returns empty regions beyond the
    /// retention budget to the system.
    pub fn prepare_collection(&mut self, minor: bool) {
        self.widened.get_mut().clear();
        self.widened_bytes.set(0);
        self.freed_before = self.space.finish_sweep();
        self.marker.minor = minor;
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
        self.marker.live_bytes = 0;
        self.marker.marked = 0;
        self.weak_seen.clear();
    }

    /// Finishes a collection after all roots were marked: ephemerons, weak clearing and sweep.
    /// Returns the number of freed cells. `mark_more` marks what is only a root because of what
    /// was marked before it is called, and returns whether it did ([`MarkMore`]).
    pub fn finish_collection(&mut self, mark_more: MarkMore<'_>) -> usize {
        self.mark(self.empty.0);
        for i in 0..self.chars.len() {
            if self.chars[i] != 0 {
                self.mark(Gc::from_raw(self.chars[i]));
            }
        }
        for i in 0..self.pins.len() {
            self.mark(self.pins[i]);
        }
        if self.marker.minor {
            self.mark_remembered();
        } else {
            self.mark_immortal_children();
        }
        self.trace();
        self.trace_weak_maps(mark_more);
        // The weak containers still alive (marked, or old in a minor collection).
        let mut weak_all = std::mem::take(&mut self.weak_all);
        weak_all.retain(|&g| self.is_marked(g));
        self.weak_all = weak_all;
        self.weak_seen.clone_from(&self.weak_all);
        self.clear_weak();
        let mut protos = std::mem::take(&mut self.protos);
        let before = protos.len();
        protos.retain(|&g| self.is_marked(g));
        self.freed_proto |= protos.len() != before;
        self.protos = protos;
        if self.gc_interval.is_some() {
            self.verify_generations();
        }
        // The remembered set is consumed: the cells it named are traced (minor) or every
        // live cell is (major), and the sweep makes this collection's survivors old.
        for g in std::mem::take(&mut self.remembered) {
            self.space.forget(g);
        }
        self.remembered_ropes.get_mut().clear();
        // The sweep is lazy (see `Space::begin_sweep`): the pause ends here.
        let live_bytes = self.marker.live_bytes;
        let minor = self.marker.minor;
        self.space.begin_sweep(self.marker.marked, minor);
        let freed = self.freed_before;
        let young_allocated = self.allocated_since_gc();
        // A major collection measured every survivor's outside storage again
        // (`external_size`); a minor one only the young cells', so what grew outside the heap
        // stays counted with the old generation (young cells' growth then counts twice until
        // the next major collection, which keeps the bound conservative).
        let external = external::take();
        if minor {
            self.old_bytes += live_bytes + external;
            // Most of the young generation surviving means minor collections only move work
            // forward (every survivor is traced again by the next major one): collect the
            // young generation less often until survival drops.
            self.young_survives = live_bytes * 2 > young_allocated;
            if self.young_survives {
                self.young_scale = (self.young_scale * 2).min(16);
            } else if live_bytes * 5 < young_allocated {
                self.young_scale = (self.young_scale / 2).max(1);
            }
        } else {
            self.old_bytes = live_bytes;
            self.major_limit = live_bytes.max(self.least.1);
            // Only minor collections measure young survival: when none ran since the last
            // major collection, a raised scale would never come down again, so the major
            // collection relaxes it, unless the last minor collection found most of its young
            // generation alive (then relaxing only brings back a minor collection that marks
            // what the next major collection marks again: splay).
            if self.allocated_since_major == 0 && !self.young_survives {
                self.young_scale = (self.young_scale / 2).max(1);
            }
            self.allocated_since_major = 0;
            self.major_collections += 1;
        }
        self.bytes = self.old_bytes;
        if minor {
            self.allocated_since_major += young_allocated;
        }
        self.allocated_since_gc = 0;
        self.space.take_allocated();
        self.pace_young();
        self.collections += 1;
        freed
    }

    /// Sets the allocation that makes the next collection due. The young generation grows
    /// with the old one (an eighth of it, 256 KiB–8 MiB): a big heap's collections each cost
    /// its roots and remembered cells, so they come less often. It never runs past the
    /// allocation that makes the next major collection due, so a scaled-up young generation
    /// cannot postpone it.
    fn pace_young(&mut self) {
        let to_major = self
            .major_limit
            .saturating_sub(self.allocated_since_major)
            .max(self.least.0);
        self.gc_threshold = self.gc_interval.unwrap_or_else(|| {
            ((self.old_bytes / 8).clamp(self.least.0, MAX_YOUNG_BYTES) * self.young_scale)
                .min(to_major)
        });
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
        let remembered = std::mem::take(&mut self.remembered);
        for &g in &remembered {
            self.mark_children(g);
        }
        self.remembered = remembered;
        let ropes = std::mem::take(self.remembered_ropes.get_mut());
        for &g in &ropes {
            self.mark_children(g);
        }
    }

    /// A major collection's extra roots: immortal (adopted image) cells are never marked,
    /// so their children are marked here. They are live, so their sizes (cells and the memory
    /// they own outside the cage, which grows as scripts add to realm objects) count toward
    /// the live bytes the heap bound and collection pacing see.
    fn mark_immortal_children(&mut self) {
        for g in self.space.immortal_cells() {
            if self.space.is_live(g) {
                let Self { space, marker, .. } = self;
                let bytes = children(space, g, &mut Marking { space, marker });
                marker.live_bytes += bytes;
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

    /// GC-stress check after a collection's marking: every live cell's children are live, so
    /// no old cell points at an unmarked young cell the barrier missed (minor), and no live
    /// cell, an adopted immortal one included, at an unmarked one (major).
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
            children(&self.space, g, &mut refs);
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

/// Marks more in a collection where nothing is left to follow. It gets the cells marked since the
/// last call (all but leaves), `None` in the first one.
pub type MarkMore<'a> = &'a mut dyn FnMut(&mut Heap, Option<&[Gc]>) -> bool;

/// A collection's marking state, apart from the space so the tracer can borrow a cell while it
/// marks the cell's children (see [`Space::mark_shared`]).
#[derive(Default)]
struct Marker {
    /// Marked cells whose children are not marked yet.
    worklist: Vec<Gc>,
    /// Estimated bytes of the cells marked so far in this collection.
    live_bytes: usize,
    /// Cells marked so far in this collection.
    marked: usize,
    /// The current collection is a minor one: old cells are live and not traced.
    minor: bool,
}

impl Marker {
    /// Marks `g`: a leaf (string, `BigInt`, slots cell) is counted now, any other cell queued
    /// for its children.
    #[inline(always)] // Measured: called once per traced edge; out of line it costs a frame each.
    #[allow(clippy::inline_always)]
    fn mark(&mut self, space: &Space, g: Gc) {
        match space.mark_shared(g, self.minor) {
            space::KIND_FREE => {}
            space::KIND_STR16 | space::KIND_STR8 | space::KIND_SLOTS => {
                self.live_bytes += space.cell_bytes(g);
                self.marked += 1;
            }
            space::KIND_BIGINT => self.mark_bigint(space, g),
            _ => self.worklist.push(g),
        }
    }

    /// Counts a newly marked `BigInt`: its cell and its digits.
    #[cold]
    fn mark_bigint(&mut self, space: &Space, g: Gc) {
        let digits = space.bigint(g).map_or(0, |b| 4 * b.magnitude().len());
        self.live_bytes += space.cell_bytes(g) + digits;
        self.marked += 1;
    }
}

/// What the tracer does with each edge it finds (a trait rather than a closure, so marking's
/// small body is inlined at every edge).
trait Edge {
    /// Handles an edge to `g`.
    fn edge(&mut self, g: Gc);

    /// Handles something that belongs to a realm. (Marking has nothing to do for it.)
    #[inline]
    fn realm(&mut self, _: RealmUse) {}
}

/// Names a realm that something in the heap needs without having its cells.
pub(crate) enum RealmUse {
    /// A function's or a suspended frame's.
    Index(u32),
    /// That of a builtin method that was not used yet.
    Builtin(u32),
    /// That of an accessor that was not used yet.
    Accessor(u32),
}

/// Collecting the realms.
struct RealmUses<F>(F);

impl<F: FnMut(RealmUse)> Edge for RealmUses<F> {
    fn edge(&mut self, _: Gc) {}

    fn realm(&mut self, realm: RealmUse) {
        (self.0)(realm);
    }
}

/// Marking through a collection's edges.
struct Marking<'a> {
    space: &'a Space,
    marker: &'a mut Marker,
}

impl Edge for Marking<'_> {
    #[inline(always)] // Measured: one call per traced edge, otherwise out of line.
    #[allow(clippy::inline_always)]
    fn edge(&mut self, g: Gc) {
        self.marker.mark(self.space, g);
    }
}

/// Collecting edges (heap checks).
impl Edge for Vec<Gc> {
    fn edge(&mut self, g: Gc) {
        self.push(g);
    }
}

/// Calls `f` with the cell an optional handle names.
#[inline]
fn visit_opt(f: &mut impl Edge, g: Option<Gc>) {
    if let Some(g) = g {
        f.edge(g);
    }
}

/// Calls `f` with a value's cell, if it has one.
#[inline]
fn visit_value(f: &mut impl Edge, v: &Value) {
    if let Some(g) = v.as_cell() {
        f.edge(g);
    }
}

fn visit_slot(f: &mut impl Edge, s: &Slot) {
    match s {
        Slot::Data(v) => visit_opt(f, v.as_cell()),
        Slot::LazyPrototype => {}
        Slot::LazyBuiltin(index) => f.realm(RealmUse::Builtin(*index)),
        Slot::LazyAccessor(index) => f.realm(RealmUse::Accessor(*index)),
        Slot::Accessor { get, set } => {
            visit_opt(f, *get);
            visit_opt(f, *set);
        }
    }
}

fn visit_generator(f: &mut impl Edge, g: &GeneratorData) {
    if let Some(fr) = &g.frame {
        f.realm(RealmUse::Index(fr.realm));
        for v in &fr.regs {
            visit_opt(f, v.as_cell());
        }
        visit_opt(f, fr.env);
        visit_opt(f, fr.this.as_cell());
        visit_opt(f, fr.callee);
        visit_opt(f, fr.new_target.as_cell());
    }
    visit_opt(f, g.promise);
    for r in &g.queue {
        visit_value(f, &r.value);
        f.edge(r.promise);
    }
}

fn visit_map(f: &mut impl Edge, m: &MapData) {
    for (k, v) in m.entries.iter().flatten() {
        visit_value(f, k);
        visit_value(f, v);
    }
}

/// Calls `f` with each cell `g` refers to; returns `g`'s estimated size (cell plus outside
/// storage, for collection pacing).
#[inline]
fn children(space: &Space, g: Gc, f: &mut impl Edge) -> usize {
    let (cell, bytes) = space.traced(g);
    match cell {
        Traced::Object(o) => {
            let external = object_children(space, o, f);
            debug_assert_eq!(external, external_size(o), "the tracer's outside storage");
            bytes + external
        }
        Traced::Env(e) => {
            for v in e.slots.iter() {
                visit_opt(f, v.as_cell());
            }
            visit_opt(f, e.parent);
            visit_opt(f, e.with_object);
            visit_opt(f, e.extra_vars);
            bytes
        }
        Traced::Rope(rope) => {
            for raw in [rope.left.get(), rope.right.get(), rope.flat.get()] {
                if raw != 0 {
                    f.edge(Gc::from_raw(raw));
                }
            }
            bytes
        }
        Traced::Leaf => bytes,
    }
}

#[allow(clippy::too_many_lines)] // One arm per object kind.
/// Calls `f` with each cell object `o` refers to; returns the `malloc` memory it owns outside
/// its cell (what [`external_size`] estimates, measured on the same pass).
#[inline]
fn object_children(space: &Space, o: &Object, f: &mut impl Edge) -> usize {
    visit_opt(f, o.proto);
    let mut external = 0;
    match &o.props {
        Props::Shaped(slots) => {
            if let Some(p) = slots.cell_payload() {
                f.edge(space.cell_of_payload(p.cast()));
            }
            for &s in slots.as_slice() {
                if let Some(v) = s.as_data() {
                    visit_opt(f, v.as_cell());
                } else if let Some(pair) = s.pair() {
                    // The pair cell is a leaf: its functions are traced here.
                    f.edge(space.cell_of_payload(pair));
                    visit_slot(f, &s.unpack());
                } else {
                    visit_slot(f, &s.unpack());
                }
            }
        }
        Props::Dict(d) => {
            external += d.heap_bytes();
            for s in d.slots() {
                visit_slot(f, s);
            }
        }
    }
    if !o.elements.is_unallocated() {
        match o.elements.view() {
            ElemsRef::Dense(v) => {
                external += v.heap_bytes();
                v.for_each_cell(|g| f.edge(g));
            }
            ElemsRef::Sparse(m) => {
                external += std::mem::size_of::<Sparse>() + m.len() * SPARSE_ENTRY;
                for (s, _) in m.values() {
                    visit_slot(f, s);
                }
            }
        }
    }
    match &o.kind {
        ObjectKind::Function(c) => {
            f.realm(RealmUse::Index(c.realm));
            visit_opt(f, c.env);
            visit_opt(f, c.home);
            for fr in c.fields() {
                visit_value(f, &fr.key);
                visit_opt(f, fr.init);
            }
            for (_, p) in c.private_methods() {
                match p {
                    PrivateElement::Field(v) => visit_value(f, v),
                    PrivateElement::Method(m) => f.edge(*m),
                    PrivateElement::Accessor { get, set } => {
                        visit_opt(f, *get);
                        visit_opt(f, *set);
                    }
                }
            }
        }
        ObjectKind::Native(n) => {
            f.realm(RealmUse::Index(n.realm));
            external += n.data.capacity() * size_of::<Value>();
            for v in &n.data {
                visit_value(f, v);
            }
        }
        ObjectKind::Bound(b) => {
            external += b.heap_bytes();
            f.edge(b.target);
            visit_value(f, &b.this);
            for v in &b.args {
                visit_value(f, v);
            }
        }
        ObjectKind::Map(m) | ObjectKind::Set(m) => {
            external += m.heap_bytes();
            visit_map(f, m);
        }
        ObjectKind::Promise(p) => {
            external += p.heap_bytes();
            if let PromiseState::Pending { fulfill, reject } = &p.state {
                for r in fulfill.iter().chain(reject) {
                    visit_opt(f, r.context);
                    if let Some((a, b, c)) = &r.capability {
                        visit_value(f, a);
                        visit_value(f, b);
                        visit_value(f, c);
                    }
                    match &r.handler {
                        ReactionHandler::Callable(Some(v)) => visit_value(f, v),
                        ReactionHandler::Callable(None) => {}
                        ReactionHandler::Resume { coroutine, .. } => f.edge(*coroutine),
                    }
                }
            } else if let PromiseState::Fulfilled(v) | PromiseState::Rejected(v) = &p.state {
                visit_value(f, v);
            }
        }
        ObjectKind::Proxy(p) => {
            visit_opt(f, p.target);
            visit_opt(f, p.handler);
        }
        ObjectKind::Generator(gd) => {
            external += gd.frame.as_ref().map_or(0, |fr| fr.regs.len() * 16 + 128);
            visit_generator(f, gd);
        }
        ObjectKind::Arguments { env, map } => {
            external += boxed::<Vec<Option<u32>>>() + map.capacity() * size_of::<Option<u32>>();
            visit_opt(f, *env);
        }
        ObjectKind::ArrayIterator { target, .. } | ObjectKind::MapIterator { target, .. } => {
            visit_opt(f, *target);
        }
        ObjectKind::RegExpStringIterator(r) => {
            external += boxed::<crate::object::RegExpStringIteratorData>();
            visit_value(f, &r.regexp);
            f.edge(r.string.0);
        }
        ObjectKind::AsyncFromSyncIterator(p) => {
            external += boxed::<(Value, Value)>();
            visit_value(f, &p.0);
            visit_value(f, &p.1);
        }
        ObjectKind::Intl(i) => {
            external += INTL_BYTES;
            for v in i.values() {
                visit_value(f, v);
            }
        }
        ObjectKind::IteratorHelper(h) => {
            external += boxed::<crate::object::IteratorHelperData>();
            visit_value(f, &h.iterated.0);
            visit_value(f, &h.iterated.1);
            visit_value(f, &h.func);
            if let Some((i, n)) = &h.inner {
                visit_value(f, i);
                visit_value(f, n);
            }
        }
        ObjectKind::Context(held) | ObjectKind::Guarded(held) => f.edge(*held),
        ObjectKind::ForIn(fi) => {
            external += fi.heap_bytes();
            visit_opt(f, fi.object);
        }
        ObjectKind::Namespace(ns) => {
            external += namespace_bytes(ns);
            visit_opt(f, ns.env);
            for (_, v) in &ns.bindings {
                match v {
                    crate::module::NsBinding::Value(v) => visit_value(f, v),
                    crate::module::NsBinding::Slot(env, _) => f.edge(*env),
                }
            }
        }
        ObjectKind::FinalizationRegistry(r) => {
            external += r.heap_bytes();
            visit_value(f, &r.cleanup);
            for (_, held, _) in &r.cells {
                visit_value(f, held);
            }
        }
        ObjectKind::DisposableStack(s) => {
            external += s.heap_bytes();
            for r in &s.resources {
                visit_value(f, &r.value);
                visit_value(f, &r.method);
            }
            if let Some(v) = &s.failure {
                visit_value(f, v);
            }
        }
        // Weak collections are traced as ephemerons in `finish_collection`.
        ObjectKind::WeakMap(m) | ObjectKind::WeakSet(m) => external += m.heap_bytes(),
        ObjectKind::ArrayBuffer(b) => {
            external += boxed::<crate::object::BufferData>() + b.held();
        }
        ObjectKind::WeakRef(_) => external += boxed::<Value>(),
        ObjectKind::Ordinary
        | ObjectKind::Host { .. }
        | ObjectKind::Array { .. }
        | ObjectKind::Error(None)
        | ObjectKind::Boolean(_)
        | ObjectKind::Number(_)
        | ObjectKind::Symbol(_)
        | ObjectKind::Date(_) => {}
        ObjectKind::Error(Some(s)) => {
            external += s.heap_bytes();
            s.for_each_value(|value| visit_value(f, value));
        }
        ObjectKind::CallSite(site) => {
            external += boxed::<crate::runtime::call_sites::CallSite>();
            visit_value(f, &site.this);
            visit_opt(f, site.function);
        }
        ObjectKind::String(s) => f.edge(s.0),
        ObjectKind::BigInt(b) => f.edge(b.0),
        ObjectKind::StringIterator(it) => {
            external += boxed::<(Option<crate::string::JsStr>, usize)>();
            visit_opt(f, it.0.map(|s| s.0));
        }
        ObjectKind::RegExp(r) => {
            external += r.heap_bytes();
            f.edge(r.source.0);
            f.edge(r.flags.0);
        }
        ObjectKind::TypedArray(t) => {
            external += boxed::<crate::object::TypedArrayData>();
            f.edge(t.buffer);
        }
        ObjectKind::List(list) => {
            external += list.heap_bytes();
            for item in &list.items {
                visit_value(f, item);
            }
            visit_opt(f, list.source);
            visit_opt(f, list.names);
        }
        ObjectKind::DataView(v) => {
            external += boxed::<crate::object::ViewData>();
            f.edge(v.buffer);
        }
    }
    external
}
