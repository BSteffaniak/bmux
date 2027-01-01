//! The runtime: heap, VM state, intrinsics and the embedding API.

mod call;
pub(crate) mod call_sites;
mod callee;
pub(crate) mod code_paths;
mod context;
pub mod diagnostics;
mod eval;
pub(crate) mod image;
mod interp;
mod kept_scripts;
pub mod list;
mod module;
mod offers;
pub(crate) mod ops;
pub(crate) mod realm;
pub(crate) mod refusals;

pub(crate) use call::Callback;
pub(crate) use call::native_data;
pub use eval::{CompileHook, CompileKind, CompileRequest, CompiledScript, DynamicKind, InputValue};
pub use interp::js_pow;
pub use module::{GivenModule, GivenState, ImportHook, ImportMetaHook, Request};

use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use crate::atoms::Atoms;
use crate::bytecode::FunctionCode;
use crate::heap::Heap;
use crate::object::{NativeFunction, NativeImpl, Object, ObjectKind, ReactionHandler};
use crate::shape::Shapes;
use crate::string::JsStr;
use crate::value::{Atom, Gc, JsResult, PropertyKey, Termination, Throw, Val, Value};

pub use image::RealmImage;
pub use realm::{Intrinsics, Realm};

/// Runtime configuration.
pub struct RuntimeOptions {
    /// Maximum number of executed instructions (an interrupt counter); `None` is unlimited.
    pub max_steps: Option<u64>,
    /// Approximate heap limit in bytes; `None` is unlimited.
    pub max_heap_bytes: Option<usize>,
    /// Maximum call depth before a `RangeError`.
    pub max_call_depth: usize,
    /// The clock for `Date.now()` and `new Date()` (milliseconds since the epoch).
    pub clock: Option<Box<dyn Fn() -> f64>>,
    /// The local time zone offset in minutes (`Date` local time); UTC by default.
    pub tz_offset_minutes: i32,
    /// Make the heap's uncommitted address space inaccessible, so a stale cell handle faults
    /// instead of reading freed memory (debug builds by default; GC-stress runs turn it on).
    pub protect_uncommitted_heap: bool,
    /// The local time zone as an IANA name (`"Europe/Berlin"`), used by `Date` local time and
    /// as `Intl.DateTimeFormat`'s default instead of `tz_offset_minutes` when the name is known
    /// (named zones need the `intl-tzdb` feature).
    pub time_zone: Option<String>,
    /// A frozen atom table to start from ([`Runtime::freeze_atoms`] of an earlier runtime of
    /// this process), so the names it already has keep their ids and cost no allocation.
    pub atom_base: Option<std::sync::Arc<crate::atoms::AtomBase>>,
    /// On an atom base, copy the realm from the process's realm image for that base (made
    /// by the first runtime on it) instead of building it (on by default).
    pub realm_image: bool,
    /// Whether `Atomics.wait` may stop the thread until another one wakes it. Without that, it
    /// waits for nothing, and fails if it would wait forever.
    pub can_block: bool,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            max_steps: None,
            max_heap_bytes: None,
            max_call_depth: 4000,
            clock: None,
            tz_offset_minutes: 0,
            protect_uncommitted_heap: cfg!(debug_assertions),
            time_zone: None,
            atom_base: None,
            realm_image: true,
            can_block: false,
        }
    }
}

/// The object that a tagged template gives to its function each time.
pub(crate) struct TemplateObject {
    /// The code with the template: while this refers to it, no other code has its address.
    pub(crate) code: std::rc::Weak<crate::bytecode::FunctionCode>,
    pub(crate) object: Gc,
    /// The realm it was made in, which need not live for it.
    pub(crate) realm: u32,
}

/// A builtin method created on first access (see `Slot::LazyBuiltin`). Its name is the key of
/// the slot that refers to it, so it is not kept here (every document holds some 400).
#[derive(Clone, Copy)]
pub(crate) struct LazyBuiltin {
    pub(crate) f: LazyFn,
    pub(crate) length: u32,
    /// The realm whose object holds the slot: the function is made in that realm.
    pub(crate) realm: u32,
}

/// What a lazy builtin slot creates.
#[derive(Clone, Copy)]
pub(crate) enum LazyFn {
    /// A builtin function pointer.
    Builtin(crate::object::NativeFnPtr),
    /// A host function by identity.
    Host(crate::object::HostId),
}

/// A host accessor pair created on first access (see `Slot::LazyAccessor`).
#[derive(Clone, Copy)]
pub(crate) struct LazyAccessor {
    pub(crate) get: crate::object::HostId,
    pub(crate) set: Option<crate::object::HostId>,
    /// The realm whose object holds the slot: the functions are made in that realm.
    pub(crate) realm: u32,
}

/// Functions to create on first access, by the index in the slot that will have each.
#[derive(Clone)]
pub(crate) struct LazyTable<T> {
    entries: Vec<T>,
    /// The indexes that no slot has any more.
    free: Vec<u32>,
}

impl<T: Copy> LazyTable<T> {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
            free: Vec::new(),
        }
    }

    pub(crate) fn add(&mut self, entry: T) -> u32 {
        if let Some(index) = self.free.pop() {
            self.entries[index as usize] = entry;
            return index;
        }
        self.entries.push(entry);
        u32::try_from(self.entries.len() - 1).expect("fewer than 2^32 functions")
    }

    pub(crate) fn get(&self, index: u32) -> Option<T> {
        self.entries.get(index as usize).copied()
    }

    /// The entry of a slot.
    pub(crate) fn at(&mut self, index: u32) -> &mut T {
        &mut self.entries[index as usize]
    }

    /// Gives back the entries that `is_dead` picks.
    fn free(&mut self, is_dead: impl Fn(&T) -> bool) {
        let known: std::collections::BTreeSet<u32> = self.free.iter().copied().collect();
        for (index, entry) in (0..).zip(&self.entries) {
            if is_dead(entry) && !known.contains(&index) {
                self.free.push(index);
            }
        }
    }
}

/// Runtime ids (0 is never used).
static NEXT_RUNTIME_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Where `Math.random()`'s sequence starts unless the host says (see
/// [`Runtime::set_random_seed`]).
const RANDOM_STATE: u64 = 0x9E37_79B9_7F4A_7C15;

/// Entries of a runtime's own cache of string constants' atoms (`Runtime::const_atoms`, 2 KiB).
const CONST_ATOMS: usize = 128;

/// Each string with its atom, at [`const_atom_place`].
type ConstAtoms = Box<[Option<(crate::string::ConstStr, Atom)>]>;

/// A string constant's place in `Runtime::const_atoms`, from its address.
#[allow(clippy::cast_possible_truncation)] // Below `CONST_ATOMS`.
const fn const_atom_place(address: usize) -> usize {
    // Fibonacci hashing: the product's high bits depend on all of the address's.
    let mixed = (address as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (mixed >> (u64::BITS - CONST_ATOMS.ilog2())) as usize
}

/// A queued job.
#[derive(Debug, Clone)]
pub(crate) enum Job {
    /// A promise reaction.
    Reaction {
        handler: ReactionHandler,
        argument: Value,
        fulfill: bool,
        /// The async context it runs in, as in the other kinds.
        context: Option<Gc>,
        capability: Option<(Value, Value, Value)>,
    },
    /// `NewPromiseResolveThenableJob`.
    ResolveThenable {
        context: Option<Gc>,
        promise: Gc,
        thenable: Value,
        then: Value,
    },
    /// A host callback.
    Callback(Value, Vec<Value>, Option<Gc>),
}

// The context is no reason for a larger queue.
const _: () = assert!(size_of::<Job>() <= 88);

impl Job {
    pub(crate) const fn context(&self) -> Option<Gc> {
        match self {
            Self::Reaction { context, .. }
            | Self::ResolveThenable { context, .. }
            | Self::Callback(_, _, context) => *context,
        }
    }

    fn mark(&self, heap: &mut Heap) {
        if let Some(context) = self.context() {
            heap.mark(context);
        }
        match self {
            Self::Reaction {
                handler,
                argument,
                capability,
                ..
            } => {
                heap.mark_value(argument);
                if let Some((a, b, c)) = capability {
                    heap.mark_value(a);
                    heap.mark_value(b);
                    heap.mark_value(c);
                }
                match handler {
                    ReactionHandler::Callable(Some(v)) => heap.mark_value(v),
                    ReactionHandler::Callable(None) => {}
                    ReactionHandler::Resume { coroutine, .. } => heap.mark(*coroutine),
                }
            }
            Self::ResolveThenable {
                promise,
                thenable,
                then,
                ..
            } => {
                heap.mark(*promise);
                heap.mark_value(thenable);
                heap.mark_value(then);
            }
            Self::Callback(f, args, _) => {
                heap.mark_value(f);
                for a in args {
                    heap.mark_value(a);
                }
            }
        }
    }
}

/// Where a frame's result goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ret {
    /// Into a register of the calling frame.
    Reg(u16),
    /// Back to the Rust caller of `run`.
    Native,
    /// Nowhere: the result is dropped (a setter run for an assignment).
    Discard,
}

/// An activation record. Only the code reference has drop glue: a frame's actual arguments,
/// when its function needs them (`arguments`, rest parameters), sit on the value stack just
/// below its registers (`argc` of them), so pushing and popping a frame allocates nothing.
#[derive(Debug, Clone)]
pub(crate) struct Frame {
    pub code: Rc<FunctionCode>,
    pub pc: usize,
    pub base: usize,
    pub env: Option<Gc>,
    pub env_depth: u32,
    pub this: Val,
    pub callee: Option<Gc>,
    pub new_target: Val,
    /// The number of actual arguments saved below `base` (0 unless the code `needs_args`).
    pub argc: u32,
    pub ret: Ret,
    /// The coroutine object for generator / async frames.
    pub coroutine: Option<Gc>,
    /// The result promise of an async function frame (before it first suspends).
    pub async_promise: Option<Gc>,
    /// Entered by `[[Construct]]`: a non-object result is replaced by `this`.
    pub construct: bool,
    /// The realm the frame runs in (made current whenever the frame is on top).
    pub realm: u32,
}

impl Frame {
    /// Where the frame's part of the value stack starts: its saved arguments, then its
    /// registers.
    #[inline]
    pub const fn stack_start(&self) -> usize {
        self.base - self.argc as usize
    }
}

/// A global lexical binding.
#[derive(Debug, Clone)]
pub(crate) struct GlobalLex {
    pub value: Value,
    pub mutable: bool,
}

/// Entries in each of [`Runtime::private_slots`] and [`Runtime::private_adds`].
pub(crate) const PRIVATE_CACHE_SIZE: usize = 32;

/// Entries in [`Runtime::key_cache`].
const KEY_CACHE_SIZE: usize = 512;

/// The bytes of code and source at which the scripts still in use are first measured
/// (`Runtime::note_code`).
const SCRIPTS_DUE: usize = 4 << 20;
/// What a script takes besides its code and its source: its record, and this runtime's entry
/// for it.
const SCRIPT_BYTES: usize = 256;

/// Strings this long (code units) check the heap bound before they are made or copied.
pub const LONG_TEXT: usize = 32 * 1024;

/// Argument lists this long count against the heap bound while a call holds them.
const LONG_ARGS: usize = 256;

/// Most entries in [`Runtime::lookup_cache`] (a power of two).
pub(crate) const LOOKUP_CACHE_SIZE: usize = 1 << 11;
/// Entries a new runtime's [`Runtime::lookup_cache`] starts with (a power of two): every
/// document pays for it, so it grows with use (see `Runtime::lookup_store`).
pub(crate) const LOOKUP_CACHE_START: usize = 1 << 8;

/// Global lexical bindings by name, each at a stable index (bindings are never removed), so
/// inline caches can refer to them by index.
#[derive(Debug, Default, Clone)]
pub(crate) struct GlobalLexTable {
    index: BTreeMap<Atom, u32>,
    slots: Vec<GlobalLex>,
}

impl GlobalLexTable {
    pub fn get(&self, name: Atom) -> Option<&GlobalLex> {
        self.index.get(&name).map(|&i| &self.slots[i as usize])
    }

    pub fn get_mut(&mut self, name: Atom) -> Option<&mut GlobalLex> {
        self.index.get(&name).map(|&i| &mut self.slots[i as usize])
    }

    pub fn contains_key(&self, name: Atom) -> bool {
        self.index.contains_key(&name)
    }

    pub fn names(&self) -> impl Iterator<Item = Atom> {
        self.index.keys().copied()
    }

    /// Adds (or replaces) a binding.
    pub fn insert(&mut self, name: Atom, b: GlobalLex) {
        if let Some(slot) = self.get_mut(name) {
            *slot = b;
            return;
        }
        let i = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
        self.index.insert(name, i);
        self.slots.push(b);
    }

    pub fn values(&self) -> impl Iterator<Item = &GlobalLex> {
        self.slots.iter()
    }

    /// The index of a binding.
    pub fn index_of(&self, name: Atom) -> Option<u32> {
        self.index.get(&name).copied()
    }

    /// The binding at an index from [`GlobalLexTable::index_of`].
    pub fn at(&self, i: u32) -> Option<&GlobalLex> {
        self.slots.get(i as usize)
    }

    /// The binding at an index from [`GlobalLexTable::index_of`].
    pub fn at_mut(&mut self, i: u32) -> Option<&mut GlobalLex> {
        self.slots.get_mut(i as usize)
    }
}

/// A host cache of compiled module code, keyed by source text (see [`crate::code_cache`]).
pub trait ModuleCodeCache {
    /// Whether modules with this source are cached at all (small sources compile faster than
    /// they serialize).
    fn accepts(&self, source: &str) -> bool {
        let _ = source;
        true
    }
    /// Bytes from an earlier [`ModuleCodeCache::store`] of exactly this source, if kept.
    fn lookup(&self, source: &str) -> Option<std::sync::Arc<[u8]>>;
    /// Offers the compiled code of `source` (the host may decline, for example for small
    /// sources).
    fn store(&self, source: &str, bytes: Vec<u8>);
    /// [`ModuleCodeCache::lookup`] that also hands out the cache's own copy of the source, so
    /// the code loaded keeps that copy instead of making another (the default makes one).
    fn lookup_shared(&self, source: &str) -> Option<(std::sync::Arc<[u8]>, std::sync::Arc<str>)> {
        self.lookup(source)
            .map(|bytes| (bytes, std::sync::Arc::from(source)))
    }
    /// [`ModuleCodeCache::store`] of the runtime's copy of the source, which a cache may keep
    /// instead of copying it.
    fn store_shared(&self, source: &std::sync::Arc<str>, bytes: Vec<u8>) {
        self.store(source, bytes);
    }
    /// [`ModuleCodeCache::store_shared`] of bytes already in a shared buffer. A cache that
    /// keeps this very buffer and hands it out again from
    /// [`ModuleCodeCache::lookup_shared`] lets every runtime of the process skip checking
    /// what the process checked before (see [`crate::code_cache`]); the default copies it.
    fn store_blob(&self, source: &std::sync::Arc<str>, bytes: std::sync::Arc<[u8]>) {
        self.store_shared(source, bytes.to_vec());
    }
    /// The latest bytes offered for the source this cache handed out as `source` (from
    /// [`ModuleCodeCache::lookup_shared`]), when the cache can tell without reading the text
    /// (by the shared copy's address). A runtime asks before compiling from source a function
    /// whose body its bytes lack, and decodes it from later bytes another runtime offered
    /// instead (`None`, the default: it compiles).
    fn latest(&self, source: &std::sync::Arc<str>) -> Option<std::sync::Arc<[u8]>> {
        let _ = source;
        None
    }
    /// Offers what a load of `bytes` (from [`ModuleCodeCache::lookup_shared`] for `source`)
    /// made that later loads of them can use: for a script, its tree of decoded code, which
    /// they run instead of decoding their own even once every runtime that ran it is gone (see
    /// [`crate::code_cache::KeptCode`]). Called on every load. A cache keeps the latest with
    /// the bytes, counts [`crate::code_cache::KeptCode::bytes`] against its bound, and drops it
    /// with them; the default keeps nothing.
    fn keep_code(
        &self,
        source: &std::sync::Arc<str>,
        bytes: &std::sync::Arc<[u8]>,
        code: crate::code_cache::KeptCode,
    ) {
        let _ = (source, bytes, code);
    }
    /// A runtime that loaded code of `source` (the cache's own copy, by address) from the cache
    /// is closing: what the cache keeps with it may take more bytes than when it was kept
    /// (bodies are decoded as functions are first called). While the runtime lived, it held
    /// the tree too; from now on only the cache may.
    fn code_grew(&self, source: &std::sync::Arc<str>) {
        let _ = source;
    }
}

/// Code offered to a code cache.
pub(crate) struct CachedCode {
    /// The cache.
    pub cache: Rc<dyn ModuleCodeCache>,
    /// A script's code, or `None` for module `module`.
    pub code: Option<Rc<crate::bytecode::FunctionCode>>,
    /// The module record index for a module.
    pub module: usize,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // Offer code again when functions in it were compiled since, so the next runtime that
        // loads the same source starts with them compiled (code nothing compiled in is not
        // serialized again).
        let offers: Vec<_> = std::mem::take(&mut self.cached_code)
            .into_iter()
            .filter_map(|c| {
                let (code, info) = if let Some(code) = &c.code {
                    (code.clone(), None)
                } else {
                    let m = self.modules.records.get(c.module)?;
                    (m.code.clone(), Some(m.info.clone()))
                };
                let dirty = code.source().is_some_and(|source| {
                    self.lazy_compiled_sources
                        .contains(&(std::sync::Arc::as_ptr(source).cast::<u8>() as usize))
                });
                if !dirty && let Some(source) = code.source() {
                    c.cache.code_grew(source);
                }
                dirty.then_some((c.cache, code, info))
            })
            .collect();
        if offers.is_empty() {
            return;
        }
        // The code and the atoms are all serializing needs: the heap goes first, so the bytes
        // reuse its memory instead of adding to the document's peak.
        drop(std::mem::replace(
            &mut self.heap,
            Heap::new(crate::heap::SpaceOptions {
                protect_uncommitted: false,
                max_bytes: 0,
            }),
        ));
        for (cache, code, info) in offers {
            let bytes = if let Some(info) = &info {
                crate::code_cache::serialize_module_shared(&code, info, &self.atoms)
            } else {
                crate::code_cache::serialize_shared(&code, &self.atoms)
            };
            // (None: a placeholder's damaged body kept it from being written.) The code's own
            // copy of the source goes with it, not another.
            if let Some(source) = code.source()
                && let Some(bytes) = bytes
            {
                cache.store_blob(source, bytes);
            }
        }
    }
}

/// Loads modules: `(specifier, referrer) -> (resolved name, source)`.
pub type ModuleLoader = Box<dyn FnMut(&str, &str) -> Result<(String, String), String>>;

/// Loads modules for a realm: `(realm, specifier, referrer) -> (resolved name, source)` (each
/// realm resolves through its own document's import maps).
pub type RealmModuleLoader = Box<dyn FnMut(Realm, &str, &str) -> Result<(String, String), String>>;

/// An error escaping to the host.
#[derive(Debug, Clone)]
pub enum JsError {
    /// A syntax error at compile time.
    Syntax(crate::lexer::SyntaxError),
    /// An uncaught exception: its name (`TypeError`, ...) and display string.
    Thrown {
        /// The constructor name of the thrown value (or `""`).
        name: String,
        /// `String(value)`.
        message: String,
        /// The thrown value.
        value: Value,
    },
    /// The step or heap limit, or an interrupt.
    Terminated(Termination),
}

impl JsError {
    /// The error constructor name (`SyntaxError` for compile errors, `RangeError` for source
    /// nested too deep to compile).
    #[must_use]
    pub fn error_name(&self) -> &str {
        match self {
            Self::Syntax(e) if e.too_deep => "RangeError",
            Self::Syntax(_) => "SyntaxError",
            Self::Thrown { name, .. } => name,
            Self::Terminated(_) => "",
        }
    }

    /// Whether this is an early (compile-time) syntax error.
    #[must_use]
    pub const fn is_syntax_error(&self) -> bool {
        matches!(self, Self::Syntax(_))
    }
}

impl core::fmt::Display for JsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Syntax(e) => write!(f, "{e}"),
            Self::Thrown { message, .. } => write!(f, "Uncaught {message}"),
            Self::Terminated(t) => write!(f, "terminated: {t:?}"),
        }
    }
}

impl std::error::Error for JsError {}

/// The JavaScript runtime: one heap and job queue shared by any number of realms (see
/// [`Runtime::create_realm`]).
#[allow(clippy::struct_excessive_bools)] // Independent switches of rare paths, not a state.
pub struct Runtime {
    pub(crate) heap: Heap,
    pub(crate) atoms: Atoms,
    pub(crate) shapes: Shapes,
    /// The current realm's, behind a pointer: entering another realm changes only that.
    pub(crate) intrinsics: Box<Intrinsics>,
    /// `intrinsics.global`, for the inline caches of globals.
    pub(crate) global: Gc,
    /// The current realm (its intrinsics, global lexical bindings and `RegExp` fast-path state
    /// are the fields here).
    pub(crate) realm: u32,
    /// Every realm's state, by index; `None` at the current realm's index.
    pub(crate) realms: Vec<Option<Box<realm::RealmState>>>,
    /// The contexts by the object that each shows (see `runtime::context`).
    pub(crate) contexts: BTreeMap<Gc, u32>,
    /// The indexes of contexts that were freed.
    pub(crate) free_realms: Vec<u32>,
    /// The realms that host code is in ([`Runtime::with_realm`]).
    pub(crate) entered: Vec<u32>,
    /// The last global lexical version handed out (see `Runtime::next_global_lex_version`).
    pub(crate) global_lex_counter: u32,
    /// The realm that was current when the innermost `run` started (its entry frame's caller).
    pub(crate) run_caller_realm: u32,
    /// `(native depth, realm)` of the innermost native call that crossed into another realm:
    /// the realm that called it (see `Runtime::caller_realm`).
    pub(crate) native_caller: (u32, u32),
    /// Instruction samples by script name while profiling (see
    /// `Runtime::set_script_profile`).
    pub(crate) script_profile: Option<BTreeMap<usize, (Rc<FunctionCode>, u64)>>,
    /// Instructions run under the script profile, across entries into the interpreter (so
    /// short native-to-script calls are sampled like long runs).
    #[cfg(feature = "script-profile")]
    pub(crate) profile_ticks: u64,
    /// Instructions run under the script profile by variant, and by (previous, current)
    /// variant pair, plus the previous variant.
    #[cfg(feature = "script-profile")]
    pub(crate) op_profile: Option<Box<OpProfile>>,
    /// Whether the step limit is the host's (not only the script profile's).
    pub(crate) host_step_limit: bool,
    pub(crate) global_lex: GlobalLexTable,
    /// Changes whenever a global lexical binding is added (global inline caches check it).
    pub(crate) global_lex_version: u32,
    pub(crate) stack: Vec<Val>,
    pub(crate) frames: Vec<Frame>,
    pub(crate) jobs: VecDeque<Job>,
    /// Temporary roots for values held by native code.
    pub(crate) scratch: Vec<Value>,
    /// Argument lists calls under way hold outside the value stack, in bytes (long ones only:
    /// recursion through `apply` and bound functions keeps one per level).
    pub(crate) held_args: usize,
    /// The scripts compiled or loaded here, by address, with the bytes of their source and of
    /// the code compiled from them ([`Self::note_code`]). Runtimes share scripts loaded from
    /// one code cache, so each counts its own.
    scripts: BTreeMap<usize, (std::sync::Weak<crate::bytecode::Script>, usize)>,
    /// The bytes of `scripts` when last measured, and of the code added since.
    script_bytes: usize,
    /// The [`Self::code_bytes`] at which the scripts still alive are measured again.
    scripts_due: usize,
    /// All that [`Self::note_code`] ever counted.
    noted_bytes: u64,
    /// The bytes of the instances of code that may have any number of them
    /// ([`crate::bytecode::Script::instances`]).
    pub(crate) instances: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    kept_scripts: kept_scripts::KeptScripts,
    pub(crate) in_native: bool,
    /// The heap's pin count when the innermost interpreter activation started (see
    /// `Heap::pins`).
    pub(crate) pin_base: usize,
    /// This runtime's process-unique id (keys `ConstStr`'s atom cache); 0, which no cache entry
    /// matches, once a process has made 2^32 runtimes.
    pub(crate) id: u32,
    /// Builtin methods not created yet (`Slot::LazyBuiltin` indexes).
    pub(crate) lazy_builtins: LazyTable<LazyBuiltin>,
    /// Host accessor pairs not created yet (`Slot::LazyAccessor` indexes).
    pub(crate) lazy_accessors: LazyTable<LazyAccessor>,
    /// Each realm's host data ([`Runtime::set_realm_host_data`]), by realm id.
    pub(crate) realm_host_data: Vec<Option<Rc<dyn std::any::Any>>>,
    /// The interned `typeof` results (see `ops::TYPEOF_NAMES`).
    pub(crate) typeof_atoms: [Atom; 8],
    pub(crate) native_depth: u32,
    pub(crate) steps_left: u64,
    /// Steps left before the dispatch loop's next periodic check (see
    /// `Runtime::checkpoint_due`), already taken from `steps_left`.
    pub(crate) check_left: u64,
    pub(crate) step_limited: bool,
    pub(crate) max_heap: Option<usize>,
    /// Iterations of native loops since the last bound check (see [`Runtime::native_tick`]).
    pub(crate) native_ticks: u32,
    /// Names of properties that native code is about to read, and their slots: they stay interned
    /// if a getter removes them.
    pub(crate) held_names: Vec<(PropertyKey, u32)>,
    /// Shapes plus atoms right after the last name sweep: the next one waits until they grew
    /// (a sweep walks every live object).
    names_at_sweep: usize,
    pub(crate) max_call_depth: usize,
    /// The template objects by the address of the code that made each, and its constant.
    pub(crate) template_cache: BTreeMap<(usize, u32), TemplateObject>,
    /// A direct-mapped cache of named-property lookups by (receiver shape, name), shared by
    /// all get sites: a site whose own inline cache holds another shape (a polymorphic site)
    /// finds the lookup here instead of walking shapes and prototypes again.
    pub(crate) lookup_cache: Box<[(u32, u32, crate::bytecode::IcEntry)]>,
    /// Hits and misses of `lookup_cache` (tests check that its hit rate does not depend on
    /// where prototypes sit in the heap).
    #[cfg(test)]
    pub(crate) lookup_stats: std::cell::Cell<(u32, u32)>,
    /// `instanceof` constructor checks by constructor (see `plain_has_instance_prototype`):
    /// shape + 1, prototype + 1, prototype epoch, `prototype` slot.
    pub(crate) instanceof_cache: [std::cell::Cell<[u32; 4]>; 16],
    /// Source shapes whose copy by `Object.assign` onto an empty ordinary object may take the
    /// shape whole (see `builtins::object::assign_clone`): source shape + 1, the target's
    /// prototype + 1, prototype epoch.
    pub(crate) assign_clone_cache: [[u32; 3]; 16],
    /// Proxy traps found as own data properties of ordinary shaped handlers (see
    /// `Runtime::trap`): handler shape + 1, trap name, the property's slot.
    pub(crate) trap_cache: [[u32; 3]; 16],
    /// What shaped proxy targets have for a name, by target shape (see
    /// `Runtime::trap_unconstrained`): shape + 1, name, `TARGET_ABSENT` /
    /// `TARGET_CONFIGURABLE` / `TARGET_FIXED`. Shape ids are never reused, and a shape
    /// fixes its objects' named properties and their attributes.
    pub(crate) target_cache: [std::cell::Cell<[u32; 3]>; 32],
    /// Where `Array.prototype.constructor` and `%Array%[@@species]` are (see
    /// `builtins::array::plain_species`): `Array.prototype`'s shape + 1, its slot, `%Array%`'s
    /// shape + 1, its slot.
    pub(crate) species_slots: std::cell::Cell<[u32; 4]>,
    /// The atoms of `"null"`, `"true"` and `"false"` once `ToString` needed them.
    pub(crate) literal_atoms: [Option<Atom>; 3],
    /// Stores into `lookup_cache` since it last grew.
    pub(crate) lookup_stores: u32,
    /// Private element slots by shape and private name (see `Runtime::private_lookup`):
    /// `[shape + 1, name, slot, attributes]`. Shape ids are never reused, so an entry stays
    /// valid for as long as objects have its shape.
    pub(crate) private_slots: [[u32; 4]; PRIVATE_CACHE_SIZE],
    /// Private field additions by shape and private name (see `Runtime::private_define`):
    /// `[shape + 1, name, next shape, 0]`, used while the next shape is live.
    pub(crate) private_adds: [[u32; 4]; PRIVATE_CACHE_SIZE],
    /// Property keys made from string cells (see `key_js`), cleared by each collection.
    pub(crate) key_cache: [Option<(u32, PropertyKey)>; KEY_CACHE_SIZE],
    /// The shapes `make_closure` gives functions without and with a `prototype` (shape + 1;
    /// 0 until the first is made).
    pub(crate) closure_shapes: [u32; 2],
    pub(crate) persistent: BTreeMap<u64, Value>,
    pub(crate) next_persistent: u64,
    pub(crate) pending_exception: Option<Value>,
    pub(crate) clock: Box<dyn Fn() -> f64>,
    pub(crate) tz_offset_minutes: i32,
    /// The host's named local time zone, when known.
    pub(crate) time_zone: Option<(String, crate::intl::tz::Zone)>,
    pub(crate) print_output: Vec<String>,
    pub(crate) module_loader: Option<crate::module::Loader>,
    pub(crate) module_code_cache: Option<Rc<dyn ModuleCodeCache>>,
    pub(crate) script_code_cache: Option<Rc<dyn ModuleCodeCache>>,
    /// What counts how often code runs, if anything does.
    coverage: Option<Box<crate::coverage::Coverage>>,
    /// `HostEnsureCanCompileStrings` / `HostGetCodeForEval`, when the host supplies them.
    pub(crate) compile_hook: Option<eval::CompileHook>,
    /// Code offered to a code cache, offered again on drop when functions in it were compiled
    /// lazily since.
    pub(crate) cached_code: Vec<CachedCode>,
    /// In a runtime copied from a realm image, its scripts' code (loaded from their bytes):
    /// kept for the runtime's life, as `cached_code` keeps a script's, since caches name
    /// code by address (template objects).
    pub(crate) image_code: Vec<Rc<crate::bytecode::FunctionCode>>,
    /// Bytes of source compiled lazily since code was last offered
    /// ([`Runtime::offer_compiled_code`]).
    pub(crate) compiled_since_offer: usize,
    /// Later bytes of the runtime's scripts it picks function bodies up from (see
    /// `offers`).
    pub(crate) pickups: Vec<offers::Pickup>,
    /// String constants' atoms in this runtime, by the strings' addresses (direct-mapped),
    /// for strings whose remembered atom another runtime running the same code took (see
    /// [`Runtime::const_string`]); allocated when that first happens.
    const_atoms: Option<ConstAtoms>,
    /// The sources (their `Rc<str>` addresses) with functions compiled lazily since they were
    /// loaded: only their cached code is offered again on drop.
    pub(crate) lazy_compiled_sources: std::collections::BTreeSet<usize>,
    pub(crate) modules: crate::runtime::call::Modules,
    pub(crate) interrupt: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// See [`RuntimeOptions::can_block`].
    pub(crate) can_block: bool,
    pub(crate) host_defined: BTreeMap<String, Value>,
    pub(crate) suspend: call::Suspend,
    pub(crate) current_native: Option<Gc>,
    pub(crate) async_return_pending: Vec<Gc>,
    /// See [`Runtime::async_context`].
    pub(crate) async_context: Option<Gc>,
    /// What the `RegExp` fast paths check (see `builtins::regexp::RegExpFast`).
    pub(crate) regexp_fast: crate::builtins::regexp::RegExpFast,
    /// Recently converted numbers' strings, direct-mapped by the number's bits (allocated on
    /// first use; the strings are collection roots).
    pub(crate) number_strings: Vec<(u64, Option<crate::string::JsStr>)>,
    /// The syntax tree arena, reused by every parse (see [`Runtime::take_arena`]).
    arena: crate::arena::Arena,
    pub(crate) job_errors: Vec<Value>,
    /// Jobs run since the last check for an interrupt between jobs.
    pub(crate) unchecked_jobs: u8,
    /// The next script may declare `let`, `const` and `class` names again.
    pub(crate) redeclare: bool,
    pub(crate) join_stack: std::collections::BTreeSet<u32>,
    pub(crate) random_state: u64,
    pub(crate) host_roots: Rc<crate::host::RootTable>,
    pub(crate) deadline: Rc<std::cell::Cell<Option<std::time::Instant>>>,
    /// `HostPromiseRejectionTracker` records.
    pub(crate) rejections: diagnostics::RejectionTracker,
    pub(crate) traces: call_sites::StackTraces,
}

/// A handle that keeps a value alive across calls (see [`Runtime::persist`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Persistent(u64);

/// The longest string, in UTF-16 code units (longer results throw a `RangeError`).
pub const MAX_STRING_UNITS: usize = 1 << 30;

impl Runtime {
    /// Creates a runtime with a fresh realm.
    ///
    /// A runtime on a frozen atom base ([`RuntimeOptions::atom_base`]) copies its realm from
    /// the process's realm image for that base when there is one, instead of building it, and
    /// the first such runtime captures one (see [`RuntimeOptions::realm_image`]).
    #[must_use]
    pub fn new(options: RuntimeOptions) -> Self {
        let space = crate::heap::SpaceOptions {
            protect_uncommitted: options.protect_uncommitted_heap,
            ..crate::heap::SpaceOptions::default()
        };
        let on_base = options
            .realm_image
            .then(|| options.atom_base.clone())
            .flatten();
        let image = on_base.as_ref().and_then(image::process_image);
        if let Some(image) = image {
            return image::copy(options, &image);
        }
        let atoms = options
            .atom_base
            .clone()
            .map_or_else(Atoms::new, Atoms::with_base);
        let mut rt = Self::with_heap(options, Heap::new(space), atoms);
        realm::init(&mut rt);
        if let Some(base) = on_base {
            image::offer(&mut rt, &base);
        }
        rt
    }

    /// A runtime over `heap` and `atoms`, before its realm is made (or copied in).
    #[allow(clippy::too_many_lines)] // A line per field.
    fn with_heap(options: RuntimeOptions, heap: Heap, mut atoms: Atoms) -> Self {
        let clock = options.clock.unwrap_or_else(|| Box::new(|| 0.0));
        let typeof_atoms = ops::TYPEOF_NAMES.map(|name| atoms.intern_str(name));
        Self {
            heap,
            atoms,
            shapes: Shapes::new(),
            intrinsics: Box::default(),
            global: Gc::new(0),
            realm: 0,
            realms: vec![None],
            contexts: BTreeMap::new(),
            free_realms: Vec::new(),
            entered: Vec::new(),
            global_lex_counter: 1,
            run_caller_realm: 0,
            native_caller: (u32::MAX, 0),
            script_profile: None,
            #[cfg(feature = "script-profile")]
            profile_ticks: 0,
            #[cfg(feature = "script-profile")]
            op_profile: None,
            host_step_limit: options.max_steps.is_some(),
            global_lex: GlobalLexTable::default(),
            global_lex_version: 1,
            stack: Vec::with_capacity(1024),
            frames: Vec::new(),
            jobs: VecDeque::new(),
            scratch: Vec::new(),
            held_args: 0,
            scripts: BTreeMap::new(),
            script_bytes: 0,
            scripts_due: SCRIPTS_DUE,
            noted_bytes: 0,
            instances: std::sync::Arc::default(),
            kept_scripts: kept_scripts::KeptScripts::default(),
            in_native: true,
            pin_base: 0,
            typeof_atoms,
            lazy_builtins: LazyTable::with_capacity(512),
            realm_host_data: Vec::new(),
            lazy_accessors: LazyTable::with_capacity(0),
            id: u32::try_from(NEXT_RUNTIME_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                .unwrap_or(0),
            native_depth: 0,
            steps_left: options.max_steps.unwrap_or(u64::MAX),
            check_left: 0,
            step_limited: options.max_steps.is_some(),
            max_heap: options.max_heap_bytes,
            can_block: options.can_block,
            native_ticks: 0,
            held_names: Vec::new(),
            names_at_sweep: 0,
            max_call_depth: options.max_call_depth,
            template_cache: BTreeMap::new(),
            lookup_cache: vec![(0, 0, crate::bytecode::IcEntry::default()); LOOKUP_CACHE_START]
                .into_boxed_slice(),
            instanceof_cache: Default::default(),
            assign_clone_cache: [[0; 3]; 16],
            trap_cache: [[0; 3]; 16],
            target_cache: Default::default(),
            species_slots: std::cell::Cell::new([0; 4]),
            literal_atoms: [None; 3],
            lookup_stores: 0,
            #[cfg(test)]
            lookup_stats: std::cell::Cell::new((0, 0)),
            key_cache: [None; KEY_CACHE_SIZE],
            private_slots: [[0; 4]; PRIVATE_CACHE_SIZE],
            private_adds: [[0; 4]; PRIVATE_CACHE_SIZE],
            closure_shapes: [0; 2],
            persistent: BTreeMap::new(),
            next_persistent: 0,
            pending_exception: None,
            clock,
            tz_offset_minutes: options.tz_offset_minutes,
            time_zone: options
                .time_zone
                .as_deref()
                .and_then(crate::intl::tz::lookup),
            print_output: Vec::new(),
            module_loader: None,
            module_code_cache: None,
            script_code_cache: None,
            coverage: None,
            compile_hook: None,
            cached_code: Vec::new(),
            image_code: Vec::new(),
            compiled_since_offer: 0,
            pickups: Vec::new(),
            const_atoms: None,
            lazy_compiled_sources: std::collections::BTreeSet::new(),
            modules: call::Modules::default(),
            interrupt: std::sync::Arc::default(),
            host_defined: BTreeMap::new(),
            suspend: call::Suspend::None,
            current_native: None,
            async_return_pending: Vec::new(),
            async_context: None,
            regexp_fast: crate::builtins::regexp::RegExpFast::default(),
            number_strings: Vec::new(),
            arena: crate::arena::Arena::new(),
            job_errors: Vec::new(),
            unchecked_jobs: 0,
            redeclare: false,
            join_stack: std::collections::BTreeSet::new(),
            random_state: RANDOM_STATE,
            host_roots: Rc::default(),
            deadline: Rc::default(),
            rejections: diagnostics::RejectionTracker::default(),
            traces: call_sites::StackTraces::default(),
        }
    }

    // ----- allocation -----

    /// Allocates an object (rooted in the scratch list while native code runs).
    pub(crate) fn alloc(&mut self, o: Object) -> Gc {
        let g = self.heap.alloc(o);
        if self.in_native {
            self.scratch.push(Value::Object(g));
        }
        g
    }

    /// Inline slots for a constructed object: what `new.target` learned (the derived class
    /// adds its own fields after the base constructor that allocates the object returned),
    /// else `own`, the allocating constructor's slack.
    pub(crate) fn instance_slots(&self, new_target: &Value, own: u8) -> u8 {
        if let Value::Object(g) = new_target
            && let ObjectKind::Function(c) = &self.heap.obj(*g).kind
        {
            // A closure without its instance never constructed anything.
            let learned = c.instance().map_or(0, |code| code.slack.slots.get());
            if learned != 0 {
                return learned;
            }
        }
        own
    }

    /// A constructor's `this` object with `slots` inline property slots (its slack-tracking
    /// hint; 0 for the default).
    pub(crate) fn new_instance(&mut self, proto: Gc, slots: u8) -> Gc {
        let g = self.heap.alloc_with_slots(
            Object::new(Some(proto), ObjectKind::Ordinary),
            usize::from(slots),
        );
        if self.in_native {
            self.scratch.push(Value::Object(g));
        }
        g
    }

    pub(crate) fn new_object_with(&mut self, proto: Option<Gc>, kind: ObjectKind) -> Gc {
        self.alloc(Object::new(proto, kind))
    }

    /// A new object whose kind payload lives in its cell (see `Heap::alloc_payload`).
    pub(crate) fn new_object_payload<T>(
        &mut self,
        proto: Option<Gc>,
        payload: T,
        wrap: fn(crate::heap::CellBox<T>) -> ObjectKind,
        inline: usize,
    ) -> Gc {
        let g = self.heap.alloc_payload(proto, payload, wrap, inline);
        if self.in_native {
            self.scratch.push(Value::Object(g));
        }
        g
    }

    /// Creates an ordinary object with `Object.prototype`.
    pub fn new_object(&mut self) -> Gc {
        let p = self.intrinsics.object_prototype;
        self.new_object_with(Some(p), ObjectKind::Ordinary)
    }

    /// Creates an array from values.
    pub fn new_array(&mut self, values: Vec<Value>) -> Gc {
        let p = self.intrinsics.array_prototype;
        let len = u32::try_from(values.len()).unwrap_or(u32::MAX);
        let mut o = Object::new(
            Some(p),
            ObjectKind::Array {
                length: len,
                length_writable: true,
            },
        );
        o.elements = crate::object::Elements::from_values(values);
        self.alloc(o)
    }

    /// Interns a property name.
    pub fn atom(&mut self, s: &str) -> Atom {
        self.atoms.intern_str(s)
    }

    /// Creates a native function object.
    pub(crate) fn native_fn(
        &mut self,
        name: &str,
        length: u32,
        f: crate::object::NativeFnPtr,
        constructor: bool,
    ) -> Gc {
        self.native_fn_with(
            name,
            length,
            NativeImpl::Builtin(f),
            constructor,
            Vec::new(),
        )
    }

    pub(crate) fn native_fn_with(
        &mut self,
        name: &str,
        length: u32,
        imp: NativeImpl,
        constructor: bool,
        data: Vec<Value>,
    ) -> Gc {
        let proto = self.intrinsics.function_prototype;
        let g = self.new_object_payload(
            Some(proto),
            NativeFunction {
                imp,
                data,
                constructor,
                realm: self.realm,
            },
            ObjectKind::Native,
            3,
        );
        let len_atom = crate::atoms::names::LENGTH;
        let name_atom = crate::atoms::names::NAME;
        self.define_value(
            g,
            len_atom.into(),
            Value::from(length),
            crate::shape::CONFIGURABLE,
        );
        let n = Value::String(JsStr::from_text(name, &mut self.heap));
        self.define_value(g, name_atom.into(), n, crate::shape::CONFIGURABLE);
        g
    }

    /// Defines a host function on an object.
    pub fn define_function(
        &mut self,
        obj: Gc,
        name: &str,
        length: u32,
        f: impl Fn(&mut Self, &Value, &[Value]) -> JsResult<Value> + 'static,
    ) {
        let fun = self.native_fn_with(
            name,
            length,
            NativeImpl::Host(Rc::new(f)),
            false,
            Vec::new(),
        );
        let key = self.atoms.key_str(name);
        self.define_value(
            obj,
            key,
            Value::Object(fun),
            crate::shape::WRITABLE | crate::shape::CONFIGURABLE,
        );
    }

    /// Creates a host function by identity (see [`crate::object::HostId`]).
    pub fn create_host_function(
        &mut self,
        name: &str,
        length: u32,
        id: crate::object::HostId,
    ) -> Value {
        Value::Object(self.native_fn_with(name, length, NativeImpl::Id(id), false, Vec::new()))
    }

    /// Defines a method of `obj` (writable, configurable, non-enumerable) whose function is
    /// the host function `id`, named `key`. Its function object is made on first access to
    /// the property, which is a data property all along.
    ///
    /// # Panics
    ///
    /// Panics past 2^32 lazy methods.
    pub fn define_host_method(
        &mut self,
        obj: Gc,
        key: &str,
        length: u32,
        id: crate::object::HostId,
    ) {
        if obj == self.intrinsics.global {
            let f = self.create_host_function(key, length, id);
            let k = self.atoms.key_str(key);
            self.define_value(
                obj,
                k,
                f,
                crate::shape::WRITABLE | crate::shape::CONFIGURABLE,
            );
            return;
        }
        let k = self.atoms.key_str(key);
        let crate::value::PropertyKey::Atom(atom) = k else {
            let f = self.create_host_function(key, length, id);
            self.define_value(
                obj,
                k,
                f,
                crate::shape::WRITABLE | crate::shape::CONFIGURABLE,
            );
            return;
        };
        let index = self.lazy_builtins.add(LazyBuiltin {
            f: LazyFn::Host(id),
            length,
            realm: self.realm,
        });
        self.heap.put_named(
            obj,
            &mut self.shapes,
            atom,
            crate::object::Slot::LazyBuiltin(index),
            crate::shape::WRITABLE | crate::shape::CONFIGURABLE,
        );
    }

    /// Defines accessor `key` of `obj` (configurable; `enumerable` as given) with host
    /// functions `get` and `set` (lengths 0 and 1, named `key`). Their function objects are
    /// made the first time the property is read, written or described; until then the
    /// property is an accessor all the same (`in`, the prototype chain and descriptors see
    /// one).
    ///
    /// # Panics
    ///
    /// Panics past 2^32 lazy accessors.
    pub fn define_host_accessor(
        &mut self,
        obj: Gc,
        key: &str,
        get: crate::object::HostId,
        set: Option<crate::object::HostId>,
        enumerable: bool,
    ) {
        let attrs = crate::shape::CONFIGURABLE
            | if enumerable {
                crate::shape::ENUMERABLE
            } else {
                0
            };
        let k = self.atoms.key_str(key);
        let crate::value::PropertyKey::Atom(atom) = k else {
            let getter = self.create_host_function(key, 0, get).as_object();
            let setter = set.and_then(|s| self.create_host_function(key, 1, s).as_object());
            self.define_accessor(obj, k, getter, setter, attrs);
            return;
        };
        let index = self.lazy_accessors.add(LazyAccessor {
            get,
            set,
            realm: self.realm,
        });
        if self.heap.obj(obj).slots_full() {
            self.heap.reserve_slots(obj, 1);
        }
        self.heap.put_named(
            obj,
            &mut self.shapes,
            atom,
            crate::object::Slot::LazyAccessor(index),
            attrs | crate::shape::ACCESSOR,
        );
    }

    /// Creates the functions of `holder`'s lazy accessor `atom` (entry `index`), stores the
    /// pair in its slot and returns it.
    pub(crate) fn materialize_accessor(
        &mut self,
        holder: Gc,
        atom: crate::value::Atom,
        index: u32,
    ) -> (Option<Gc>, Option<Gc>) {
        let Some(entry) = self.lazy_accessors.get(index) else {
            return (None, None);
        };
        let Some((_, p)) = self.heap.obj(holder).get_named(&self.shapes, atom) else {
            return (None, None);
        };
        let attrs = p.attrs;
        let name = self
            .atoms
            .string(atom)
            .map(crate::string::ConstStr::to_rust_string);
        let name = name.as_deref().unwrap_or("");
        let (get, set) = self.with_realm(Realm(entry.realm), |rt| {
            let get = rt.native_fn_with(name, 0, NativeImpl::Id(entry.get), false, Vec::new());
            // The getter stays reachable from the stack while the setter is made.
            rt.heap.pin(get);
            let set = entry
                .set
                .map(|s| rt.native_fn_with(name, 1, NativeImpl::Id(s), false, Vec::new()));
            (get, set)
        });
        let slot = crate::object::Slot::Accessor {
            get: Some(get),
            set,
        };
        self.heap
            .put_named(holder, &mut self.shapes, atom, slot, attrs);
        (Some(get), set)
    }

    /// Sets the current realm's host data, which host functions by identity read
    /// ([`Runtime::realm_host_data`]) while they run in that realm.
    pub fn set_realm_host_data(&mut self, data: Rc<dyn std::any::Any>) {
        let realm = self.realm as usize;
        if self.realm_host_data.len() <= realm {
            self.realm_host_data.resize(realm + 1, None);
        }
        self.realm_host_data[realm] = Some(data);
    }

    /// The current realm's host data ([`Runtime::set_realm_host_data`]).
    #[must_use]
    pub fn realm_host_data(&self) -> Option<&Rc<dyn std::any::Any>> {
        self.realm_host_data.get(self.realm as usize)?.as_ref()
    }

    /// Creates a host function value.
    pub fn create_function(
        &mut self,
        name: &str,
        length: u32,
        f: impl Fn(&mut Self, &Value, &[Value]) -> JsResult<Value> + 'static,
    ) -> Value {
        Value::Object(self.native_fn_with(
            name,
            length,
            NativeImpl::Host(Rc::new(f)),
            false,
            Vec::new(),
        ))
    }

    /// The global object.
    #[must_use]
    pub const fn global_object(&self) -> Gc {
        self.intrinsics.global
    }

    /// Sets a global property.
    pub fn set_global(&mut self, name: &str, value: Value) {
        let g = self.intrinsics.global;
        let key = self.atoms.key_str(name);
        self.define_value(
            g,
            key,
            value,
            crate::shape::WRITABLE | crate::shape::CONFIGURABLE,
        );
    }

    /// Reads a global property.
    ///
    /// # Errors
    ///
    /// * A getter throws.
    pub fn get_global(&mut self, name: &str) -> JsResult<Value> {
        let g = self.intrinsics.global;
        let key = self.atoms.key_str(name);
        self.get(g, key)
    }

    /// Keeps a value alive until [`Runtime::release`].
    pub fn persist(&mut self, v: Value) -> Persistent {
        let id = self.next_persistent;
        self.next_persistent += 1;
        self.persistent.insert(id, v);
        Persistent(id)
    }

    /// Reads a persistent value.
    #[must_use]
    pub fn persistent_value(&self, p: Persistent) -> Value {
        self.persistent.get(&p.0).cloned().unwrap_or_default()
    }

    /// Releases a persistent value.
    pub fn release(&mut self, p: Persistent) {
        self.persistent.remove(&p.0);
    }

    /// A flag the host can set from elsewhere to interrupt execution.
    #[must_use]
    pub fn interrupt_handle(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::clone(&self.interrupt)
    }

    /// Sets where `Math.random()`'s sequence starts.
    ///
    /// Without this every runtime gives the same sequence. It is not a cryptographic one,
    /// whatever the seed.
    pub const fn set_random_seed(&mut self, seed: u64) {
        // The generator never leaves an all-zero state.
        self.random_state = if seed == 0 { RANDOM_STATE } else { seed };
    }

    /// Sets the remaining instruction budget.
    pub const fn set_step_budget(&mut self, steps: Option<u64>) {
        self.steps_left = match steps {
            Some(s) => s,
            None => u64::MAX,
        };
        self.check_left = 0;
        self.host_step_limit = steps.is_some();
        self.step_limited = steps.is_some() || self.script_profile.is_some();
    }

    /// Count where scripts spend their instructions (with the `script-profile` feature; without
    /// it nothing is counted): one sample per 64 instructions, for the
    /// function running then (the interrupt and deadline checks run as often meanwhile). `false` stops counting and drops the counts.
    pub fn set_script_profile(&mut self, on: bool) {
        self.script_profile = on.then(BTreeMap::new);
        #[cfg(feature = "script-profile")]
        {
            self.op_profile = on.then(|| {
                Box::new(OpProfile {
                    counts: vec![0; 256],
                    pairs: vec![0; 256 * 256],
                    prev: 0xFF,
                })
            });
        }
        // Sampled on the step-limited path (every 64 instructions), so the normal one pays
        // nothing.
        self.step_limited = on || self.host_step_limit;
        self.check_left = 0;
    }

    /// The samples counted since profiling started or was last taken, by function: its
    /// script's name, a tab, and the function's name (`(anonymous)` for none) and source
    /// offset.
    pub fn take_script_profile(&mut self) -> Vec<(String, u64)> {
        let rows = self.script_profile.as_mut().map_or_default(|profile| {
            std::mem::take(profile)
                .into_values()
                .map(|(code, n)| {
                    let name = code.name.to_rust_string();
                    let name = if name.is_empty() {
                        "(anonymous)".to_string()
                    } else {
                        name
                    };
                    (format!("{}\t{name}@{}", code.script_name(), code.span.0), n)
                })
                .collect::<Vec<_>>()
        });
        self.with_op_profile(rows)
    }

    /// `rows` and the executed-instruction counts (see `OpProfile`), which are reset.
    #[cfg(feature = "script-profile")]
    fn with_op_profile(&mut self, mut rows: Vec<(String, u64)>) -> Vec<(String, u64)> {
        if let Some(ops) = self.op_profile.as_mut() {
            rows.extend(ops.take());
        }
        rows
    }

    /// `rows` (nothing else is counted without the `script-profile` feature).
    #[cfg(not(feature = "script-profile"))]
    #[allow(clippy::unused_self)] // Same shape as the profiling build's.
    const fn with_op_profile(&self, rows: Vec<(String, u64)>) -> Vec<(String, u64)> {
        rows
    }

    /// Sets the module loader used by `import` declarations and `import()`.
    pub fn set_module_loader(&mut self, mut loader: ModuleLoader) {
        self.set_realm_module_loader(Box::new(move |_, specifier, referrer| {
            loader(specifier, referrer)
        }));
    }

    /// Sets a module loader that is told which realm imports (see [`RealmModuleLoader`]).
    pub fn set_realm_module_loader(&mut self, loader: RealmModuleLoader) {
        self.module_loader = Some(crate::module::Loader::Whole(loader));
    }

    /// Sets what finds modules, instead of a loader: each is read once, however often it is
    /// imported.
    pub fn set_module_host(&mut self, host: Box<dyn crate::module::ModuleHost>) {
        self.module_loader = Some(crate::module::Loader::Steps(host));
    }

    /// Sets what is asked about modules instead of the host, for `import` and `import()`, until
    /// this is called with `None`. Modules that are loaded stay. [`Runtime::run_module_now`]
    /// asks the host for the module itself, and these for what it imports.
    pub fn set_module_hooks(&mut self, hooks: Option<Rc<dyn crate::module::ModuleHooks>>) {
        self.modules.hooks = hooks;
    }

    /// Caches compiled classic scripts in `cache` (see [`Runtime::eval_script`]).
    pub fn set_script_code_cache(&mut self, cache: Option<Rc<dyn ModuleCodeCache>>) {
        self.script_code_cache = cache;
    }

    /// Consult `hook` before compiling strings (`eval`, the function constructors) in the
    /// current realm: the host's `HostEnsureCanCompileStrings` and `HostGetCodeForEval`
    /// (HTML's CSP `'unsafe-eval'` and Trusted Types checks). Each realm has its own hook (set
    /// another realm's inside [`Runtime::with_realm`]); an `eval` or function constructor
    /// consults the hook of the realm it belongs to. See [`eval::CompileRequest`].
    pub fn set_compile_hook(&mut self, hook: Option<eval::CompileHook>) {
        self.compile_hook = hook;
    }

    /// Caches compiled modules in `cache`, so loading a module with the same source again
    /// skips parsing and compiling it.
    pub fn set_module_code_cache(&mut self, cache: Option<Rc<dyn ModuleCodeCache>>) {
        self.module_code_cache = cache;
    }

    /// Counts from now on how often the parts of scripts run that are compiled from now on and
    /// whose names `wants` wants (see [`crate::coverage`]). They are compiled without a code
    /// cache. Code that `eval` and the function constructors compile is never counted.
    pub fn count_coverage(&mut self, wants: impl Fn(&str) -> bool + 'static) {
        self.coverage = Some(Box::new(crate::coverage::Coverage::new(Box::new(wants))));
    }

    /// How often the parts of the counted scripts ran. After [`Self::reset_coverage`], only
    /// functions that ran since then or were not known before are told.
    #[must_use]
    pub fn coverage(&self) -> Vec<crate::coverage::ScriptCoverage> {
        let origin = self.traces.origin.0.as_deref();
        self.coverage
            .as_ref()
            .map_or_else(Vec::new, |all| all.report(origin))
    }

    /// Sets all counters back to zero.
    pub fn reset_coverage(&mut self) {
        if let Some(coverage) = &mut self.coverage {
            coverage.reset();
        }
    }

    /// Whether a script of this name is counted.
    fn counts(&self, name: &str) -> bool {
        self.coverage.as_ref().is_some_and(|all| all.wants(name))
    }

    /// Runs [`crate::bytecode::Instr::Count`].
    #[cold]
    #[inline(never)]
    fn count(&mut self, slot: u32) {
        if let Some(coverage) = &mut self.coverage {
            coverage.count(slot);
        }
    }

    /// Lines printed by the `print` host function (when installed).
    pub fn take_print_output(&mut self) -> Vec<String> {
        std::mem::take(&mut self.print_output)
    }

    /// Statistics: (live heap cells, estimated heap bytes, collections).
    #[must_use]
    pub fn heap_stats(&self) -> (usize, usize, u64) {
        (
            self.heap.live_cells(),
            self.heap.bytes,
            self.heap.collections,
        )
    }

    // ----- garbage collection -----

    /// Runs a full collection now.
    pub fn collect_garbage(&mut self) {
        self.collect(true);
    }

    /// Live interned names (atoms) and hidden-class shapes, for memory diagnostics. A full
    /// [`Runtime::collect_garbage`] followed by this reflects what is still reachable once
    /// names have been swept (every fourth collection).
    #[must_use]
    pub fn name_counts(&self) -> (usize, usize) {
        (self.atoms.live_len(), self.shapes.live_len())
    }

    /// The dispatch loop's collection check at back-edges and returns: the allocation
    /// budget and the heap limit only. Address-space pressure (`Heap::near_capacity`, which
    /// reads the cage's commit state) is left to the periodic safe point every few thousand
    /// instructions, as checking it here cost a return about 30 instructions.
    /// Storage grown outside the cell heap counts in `allocated_since_gc`, so it reaches a
    /// safe point here and [`Runtime::maybe_gc`] checks the full bound (`bound_bytes`) there.
    #[inline]
    pub(crate) fn gc_due_fast(&self) -> bool {
        self.heap.allocated_since_gc() > self.heap.gc_threshold
            || self.max_heap.is_some_and(|max| self.heap.bytes > max)
    }

    /// What scripts hold now, with the cells allocated since the last collection (dead ones
    /// included: nothing frees them before the next one) and the list that roots them. Native
    /// code, which may run long without a collection, checks the bound against this.
    pub(crate) fn used_bytes(&self) -> usize {
        self.bound_bytes()
            .saturating_add(self.heap.uncollected_bytes())
            .saturating_add(self.heap.pins.capacity() * size_of::<Gc>())
    }

    /// The bytes the heap bound limits: the cell heap's live estimate, storage grown outside
    /// it since the last collection, the atom table, the job queue, the value stack, argument
    /// lists held by calls, and compiled code with its source.
    #[inline]
    fn bound_bytes(&self) -> usize {
        self.heap
            .bytes_now()
            .saturating_add(self.atoms.heap_bytes())
            .saturating_add(self.jobs.capacity() * size_of::<Job>())
            .saturating_add(self.stack.capacity() * size_of::<Val>())
            .saturating_add(self.scratch.capacity() * size_of::<Value>())
            .saturating_add(self.held_names.capacity() * size_of::<(PropertyKey, u32)>())
            .saturating_add(self.held_args)
            .saturating_add(self.code_bytes())
            .saturating_add(self.regexp_fast.compiled_bytes())
    }

    /// Counts `code`, just compiled or loaded, for the heap bound, with its script's source.
    pub(crate) fn note_code(&mut self, code: &crate::bytecode::Code) {
        let mut bytes = code.tree_bytes();
        let script = &code.script;
        let (_, counted) = self
            .scripts
            .entry(std::sync::Arc::as_ptr(script).addr())
            .or_insert_with(|| {
                bytes += SCRIPT_BYTES
                    + script.name.len()
                    + script.source.as_ref().map_or(0, |s| s.len());
                (std::sync::Arc::downgrade(script), 0)
            });
        *counted += bytes;
        self.script_bytes += bytes;
        self.noted_bytes += bytes as u64;
        self.note_instances();
    }

    /// Asks for a collection when there is much more code, or instances of it, than there was.
    pub(crate) fn note_instances(&mut self) {
        if self.code_bytes() > self.scripts_due {
            // A safe point collects soon, and measures what is left (`measure_scripts`).
            self.heap.request_collection();
        }
    }

    fn instance_bytes(&self) -> usize {
        self.instances.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The bytes of scripts, their code and its instances.
    #[inline]
    fn code_bytes(&self) -> usize {
        let coverage = self.coverage.as_ref().map_or(0, |all| all.bytes());
        self.script_bytes + self.instance_bytes() + coverage
    }

    /// Measures the scripts something still uses, after a full collection.
    fn measure_scripts(&mut self) {
        // Dead closures hold their code until they are swept.
        self.heap.finish_sweep();
        self.scripts
            .retain(|_, (script, _)| script.strong_count() > 0);
        self.script_bytes = self.scripts.values().map(|(_, bytes)| bytes).sum();
        let half = self.max_heap.map_or(SCRIPTS_DUE, |max| max / 2);
        self.scripts_due = (self.code_bytes() * 2).max(SCRIPTS_DUE.min(half));
    }

    /// Counts a call's long argument list, kept while the call runs
    /// ([`Self::release_args`]), against the heap bound.
    #[inline]
    pub(crate) fn hold_args(&mut self, count: usize) -> JsResult<usize> {
        if count < LONG_ARGS {
            return Ok(0);
        }
        self.hold_long_args(count)
    }

    #[cold]
    fn hold_long_args(&mut self, count: usize) -> JsResult<usize> {
        // The caller's list and the copies that root it for the call.
        let bytes = count * size_of::<Value>();
        self.check_heap_room(2 * bytes)?;
        self.held_args += bytes;
        Ok(bytes)
    }

    /// Ends a [`Self::hold_args`] that returned `bytes`.
    #[inline]
    pub(crate) const fn release_args(&mut self, bytes: usize) {
        self.held_args -= bytes;
    }

    /// Checks the heap bound for text of `units` code units being built outside the heap, each
    /// time it grew by a good deal since the last check, `checked`: the buffer, and the string
    /// copied from it at the end.
    #[inline]
    pub(crate) fn building(&self, units: usize, checked: &mut usize) -> JsResult<()> {
        if units >= *checked + 32 * 1024 {
            self.check_heap_room(units * 4)?;
            *checked = units;
        }
        Ok(())
    }

    /// Checks the heap bound for a built-in about to read the string `s` into buffers of
    /// `per_unit` bytes for each of its code units, collecting first when they would not fit.
    /// Every value the caller holds must be rooted.
    #[inline]
    pub(crate) fn text_room(&mut self, s: JsStr, per_unit: usize) -> JsResult<()> {
        let units = s.len(&self.heap);
        if units < LONG_TEXT {
            return Ok(());
        }
        self.reserve_heap(units.saturating_mul(per_unit))
    }

    /// Whether [`Runtime::maybe_gc`] would collect.
    #[inline]
    pub(crate) fn gc_due(&self) -> bool {
        self.heap.allocated_since_gc() > self.heap.gc_threshold
            || self.heap.near_capacity()
            || self.max_heap.is_some_and(|max| self.bound_bytes() > max)
    }

    /// Drops the current activation's pins, between two of its instructions: every live value
    /// is in a register then. Native code may collect, and must not find what earlier
    /// instructions made still pinned.
    #[inline]
    pub(crate) fn drop_pins(&mut self) {
        self.heap.pins.truncate(self.pin_base);
    }

    /// A collection check at an interpreter safe point: every live value of the current
    /// activation is in a register, so its pins can go first.
    pub(crate) fn safepoint_gc(&mut self) -> JsResult<()> {
        self.drop_pins();
        self.maybe_gc()
    }

    /// One iteration of a native loop whose trip count comes from a script (an array-like's
    /// length, a repeat count): every 1024 iterations the step budget is charged and the
    /// interrupt, the deadline and the heap bound are checked. It never collects, so it is
    /// safe wherever values sit in Rust locals.
    #[inline]
    pub(crate) fn native_tick(&mut self) -> JsResult<()> {
        self.native_ticks = self.native_ticks.wrapping_add(1);
        if self.native_ticks.is_multiple_of(1024) {
            self.native_bound(1024, 0)
        } else {
            Ok(())
        }
    }

    /// The bound check of a native loop whose trip count comes from a script, by the loop's
    /// own index `k` (which moves by one each iteration): every 1024 iterations it runs
    /// [`Runtime::native_tick`]'s checks. Unlike that counter it costs nothing but a test of a
    /// register, so hot builtin loops (every array method) use it. The builtin also counts
    /// once per call on the shared counter, so builtins nested through native callbacks are
    /// still bounded; a recursive walk (flattening, JSON) keeps the shared counter per
    /// iteration, which also counts the iterations of short inner loops.
    #[inline]
    pub(crate) fn loop_tick(&mut self, k: u64) -> JsResult<()> {
        if k & 1023 == 1023 {
            self.native_bound(1024, 0)
        } else {
            Ok(())
        }
    }

    /// [`Runtime::loop_tick`] for a loop building `building` bytes off the heap.
    #[inline]
    pub(crate) fn loop_tick_building(&mut self, k: u64, building: usize) -> JsResult<()> {
        if k & 1023 == 1023 {
            self.native_bound(1024, building)
        } else {
            Ok(())
        }
    }

    /// [`Runtime::native_tick`] for a loop building `building` bytes off the heap (a string
    /// being joined or serialized), which count against the heap bound.
    #[inline]
    pub(crate) fn native_tick_building(&mut self, building: usize) -> JsResult<()> {
        self.native_ticks = self.native_ticks.wrapping_add(1);
        if self.native_ticks.is_multiple_of(1024) {
            self.native_bound(1024, building)
        } else {
            Ok(())
        }
    }

    /// [`Runtime::native_tick`] for `steps` iterations at once that store `extra` bytes more
    /// (a bulk fill): charges the steps and checks the interrupt, the deadline and the heap
    /// bound with those bytes, without collecting.
    pub(crate) fn native_ticks(&mut self, steps: u64, extra: usize) -> JsResult<()> {
        self.native_bound(steps, extra)
    }

    /// The checks of [`Runtime::native_tick`]: `steps` charged, the interrupt, the deadline,
    /// and the heap bound with `extra` bytes more (without collecting).
    #[cold]
    #[inline(never)]
    pub(crate) fn native_bound(&mut self, steps: u64, extra: usize) -> JsResult<()> {
        if self.step_limited {
            if self.steps_left < steps {
                self.steps_left = 0;
                return Err(Throw::Terminate(Termination::StepLimit));
            }
            self.steps_left -= steps;
        }
        self.check_interrupt()?;
        self.check_heap_room(extra)
    }

    /// Fails when the host interrupted the script or its deadline passed.
    pub(crate) fn check_interrupt(&self) -> JsResult<()> {
        if self
            .interrupt
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            return Err(Throw::Terminate(Termination::Interrupted));
        }
        if self
            .deadline
            .get()
            .is_some_and(|d| std::time::Instant::now() >= d)
        {
            return Err(Throw::Terminate(Termination::Interrupted));
        }
        Ok(())
    }

    /// Whether `bytes` more fit the heap bound, without collecting (safe wherever values sit in
    /// Rust locals).
    pub(crate) fn check_heap_room(&self, bytes: usize) -> JsResult<()> {
        if self
            .max_heap
            .is_some_and(|max| self.used_bytes().saturating_add(bytes) > max)
        {
            return Err(Throw::Terminate(Termination::HeapLimit));
        }
        Ok(())
    }

    /// Whether `bytes` more (an allocation about to be made off the heap's pacing, such as a
    /// repeated string) fit the heap bound, collecting first when they would not. Every value
    /// the caller holds must be rooted.
    pub(crate) fn reserve_heap(&mut self, bytes: usize) -> JsResult<()> {
        self.make_room(bytes);
        self.check_heap_room(bytes)
    }

    /// Collects when `bytes` more would not fit the heap bound: everything, when a collection
    /// of the young cells does not make the room. Every value the caller holds must be rooted.
    pub(crate) fn make_room(&mut self, bytes: usize) {
        for full in [false, true] {
            if self.check_heap_room(bytes).is_ok() {
                break;
            }
            self.collect(full);
        }
    }

    /// Bounds a loop the runtime runs natively (one that may run as long as a script's): charges
    /// `steps` against the step budget and checks the interrupt, the deadline and the heap
    /// bound, as the interpreter does every few thousand instructions. Values the loop holds
    /// outside registers must be pinned (a collection may run).
    pub(crate) fn native_loop_check(&mut self, steps: u64) -> JsResult<()> {
        self.maybe_gc()?;
        self.native_bound(steps, 0)
    }

    /// `a + b` for strings: a `RangeError` past the longest string (2^30 code units), and the
    /// heap bound where the text (which a rope takes only when it is read) would not fit. The
    /// caller's values must be rooted (what an activation returned and new cells are): a long
    /// result may collect.
    #[inline]
    pub(crate) fn concat_strings(&mut self, a: JsStr, b: JsStr) -> JsResult<JsStr> {
        if let Some(s) = self.heap.concat_str_within(a, b, LONG_TEXT) {
            return Ok(s);
        }
        self.concat_long_strings(a, b)
    }

    #[cold]
    fn concat_long_strings(&mut self, a: JsStr, b: JsStr) -> JsResult<JsStr> {
        self.check_long_text(a.len(&self.heap) + b.len(&self.heap))?;
        Ok(self.heap.concat_str(a, b))
    }

    /// [`Self::concat_strings`] for an instruction, whose operands and every other live value
    /// are in registers: a long result may collect what earlier instructions made.
    #[inline]
    pub(crate) fn concat_registers(&mut self, a: JsStr, b: JsStr) -> JsResult<JsStr> {
        if let Some(s) = self.heap.concat_str_within(a, b, LONG_TEXT) {
            return Ok(s);
        }
        self.concat_long_registers(a, b)
    }

    #[cold]
    fn concat_long_registers(&mut self, a: JsStr, b: JsStr) -> JsResult<JsStr> {
        self.drop_pins();
        self.concat_long_strings(a, b)
    }

    /// [`Self::concat_strings`] of several strings.
    #[inline]
    pub(crate) fn concat_all(&mut self, parts: &[JsStr]) -> JsResult<JsStr> {
        if let Some(s) = self.heap.concat_many_within(parts, LONG_TEXT) {
            return Ok(s);
        }
        self.check_long_text(parts.iter().map(|p| p.len(&self.heap)).sum())?;
        Ok(self.heap.concat_many(parts))
    }

    /// Whether a string of `units` code units may be made: it is no longer than the longest
    /// string, and its flat text fits the heap bound with a buffer a built-in reads it into
    /// (as `String.prototype.repeat` checks).
    #[cold]
    fn check_long_text(&mut self, units: usize) -> JsResult<()> {
        if units > MAX_STRING_UNITS {
            return self.range_error("Invalid string length");
        }
        self.reserve_heap(4 * units)
    }

    pub(crate) fn maybe_gc(&mut self) -> JsResult<()> {
        if self.heap.allocated_since_gc() > self.heap.gc_threshold {
            self.gc();
        }
        if self.heap.near_capacity() {
            self.gc();
            if self.heap.near_capacity() {
                return Err(Throw::Terminate(Termination::HeapLimit));
            }
        }
        if let Some(max) = self.max_heap
            && self.bound_bytes() > max
        {
            self.gc();
            self.check_heap_room(0)?;
        }
        Ok(())
    }

    pub(crate) fn gc(&mut self) {
        self.collect(false);
    }

    /// A collection: a major one when `full` (an explicit request) or when one is due.
    fn collect(&mut self, full: bool) {
        self.key_cache = [None; KEY_CACHE_SIZE];
        crate::heap::notify_collection(crate::heap::CollectionEvent::Started);
        // Near the bound, the memory of scripts that are only kept is for something else.
        let is_near = |rt: &Self| {
            rt.max_heap
                .is_some_and(|max| rt.bound_bytes() > max - max / 8)
        };
        let dropped = (full || is_near(self)) && self.kept_scripts.clear();
        let major = full
            || dropped
            || self.heap.major_due()
            || self.code_bytes() > self.scripts_due
            || self.max_heap.is_some_and(|max| self.bound_bytes() > max);
        // (Before marking: objects count their share of the patterns still cached.)
        self.regexp_fast
            .trim_compiled(self.max_heap.map_or(usize::MAX, |max| max / 8));
        self.heap.prepare_collection(!major);
        // Contexts that may be garbage: only a major collection finds out.
        let mut unreached = if major {
            self.contexts_not_running()
        } else {
            BTreeMap::new()
        };
        self.mark_roots(&unreached);
        let freed_cells = self.finish_collection(&mut unreached);
        for realm in unreached.into_keys() {
            self.free_context(realm);
        }
        if self.heap.take_freed_proto() {
            self.shapes.bump_epoch();
        }
        if major
            && (dropped
                || self.code_bytes() > self.scripts_due
                || self.max_heap.is_some_and(|max| self.bound_bytes() > max))
        {
            self.measure_scripts();
        }
        for (cleanup, held) in std::mem::take(&mut self.heap.finalized) {
            // Whatever runs when there is a collection is no context for it.
            self.jobs
                .push_back(Job::Callback(cleanup, vec![held], None));
        }
        self.regexp_fast.measure_compiled();
        // Near the bound, collections come before the garbage since the last one passes it
        // by much (but not at every few objects, when next to nothing is left).
        if let Some(max) = self.max_heap {
            let room = max.saturating_sub(self.bound_bytes());
            self.heap.pace_within((room / 2).max(max / 16));
        }
        let names = self.shapes.len() + self.atoms.len();
        if major
            && self.heap.major_collections % 4 == 1
            && names - self.names_at_sweep.min(names) >= (self.names_at_sweep / 4).max(1024)
        {
            self.sweep_names();
            self.names_at_sweep = self.shapes.len() + self.atoms.len();
        }
        crate::heap::notify_collection(crate::heap::CollectionEvent::Finished {
            freed_cells,
            live_bytes: self.heap.bytes,
        });
    }

    /// Marks every root the runtime holds (the heap traces from them).
    /// `unreached` are contexts of which nobody knows yet that they are roots, too.
    fn mark_roots(&mut self, unreached: &BTreeMap<u32, Gc>) {
        let heap = &mut self.heap;
        for v in &self.stack {
            heap.mark_val(v);
        }
        for f in &self.frames {
            if let Some(e) = f.env {
                heap.mark(e);
            }
            heap.mark_val(&f.this);
            if let Some(c) = f.callee {
                heap.mark(c);
            }
            heap.mark_val(&f.new_target);
            if let Some(c) = f.coroutine {
                heap.mark(c);
            }
            if let Some(p) = f.async_promise {
                heap.mark(p);
            }
        }
        for v in &self.scratch {
            heap.mark_value(v);
        }
        for v in self.persistent.values() {
            heap.mark_value(v);
        }
        self.host_roots.mark(heap);
        // Code that is gone runs no more, and gives its address back here.
        self.template_cache
            .retain(|_, template| template.code.strong_count() > 0);
        for template in self.template_cache.values() {
            if !unreached.contains_key(&template.realm) {
                heap.mark(template.object);
            }
        }
        for b in self.global_lex.values() {
            heap.mark_value(&b.value);
        }
        for v in self.host_defined.values() {
            heap.mark_value(v);
        }
        for v in &self.job_errors {
            heap.mark_value(v);
        }
        for g in &self.async_return_pending {
            heap.mark(*g);
        }
        if let Some(g) = self.current_native {
            heap.mark(g);
        }
        if let Some(e) = &self.pending_exception {
            heap.mark_value(e);
        }
        if let Some(context) = self.async_context {
            heap.mark(context);
        }
        for job in &self.jobs {
            job.mark(heap);
        }
        self.rejections.mark(heap);
        if let Some(prototype) = self.traces.prototype {
            heap.mark(prototype);
        }
        self.intrinsics.mark(heap);
        self.regexp_fast.realm.mark(heap);
        realm::mark_states(&self.realms, unreached, heap);
        self.modules.mark(unreached, heap);
        for g in self.atoms.cells() {
            heap.mark(g);
        }
        for (_, s) in &self.number_strings {
            if let Some(s) = s {
                heap.mark(s.0);
            }
        }
    }

    /// Frees hidden-class shapes no live object uses and runtime-interned property names no
    /// live object has as a key (see [`crate::shape::Shapes::sweep`] and
    /// [`crate::atoms::Atoms::sweep`]). Runs after a collection, when every remaining cell is
    /// live.
    fn sweep_names(&mut self) {
        let mut shape_marks = vec![false; self.shapes.len()];
        let mut atom_marks = vec![false; self.atoms.len()];
        let shapes = &self.shapes;
        self.heap.for_each_object(|o| match &o.props {
            crate::object::Props::Shaped(_) => {
                shapes.mark_chain(o.shape_id(), &mut shape_marks, |k| {
                    if let Some(m) = atom_marks.get_mut(k.0 as usize) {
                        *m = true;
                    }
                });
            }
            crate::object::Props::Dict(d) => {
                for k in d.keys() {
                    if let Some(m) = atom_marks.get_mut(k.0 as usize) {
                        *m = true;
                    }
                }
            }
        });
        // Keys a for-in loop has yet to produce (or must skip) stay interned.
        self.heap.for_each_object(|o| {
            if let crate::object::ObjectKind::ForIn(f) = &o.kind {
                for k in f.pending.iter().chain(&f.visited) {
                    if let crate::value::PropertyKey::Atom(a) = k
                        && let Some(m) = atom_marks.get_mut(a.0 as usize)
                    {
                        *m = true;
                    }
                }
            }
        });
        for (key, _) in &self.held_names {
            if let PropertyKey::Atom(name) = key
                && let Some(mark) = atom_marks.get_mut(name.0 as usize)
            {
                *mark = true;
            }
        }
        self.shapes.sweep(&shape_marks);
        if self.atoms.has_collectable() {
            self.atoms.sweep(&atom_marks);
        }
    }

    // ----- errors -----

    /// Creates an error object of the given intrinsic constructor kind.
    pub(crate) fn make_error(&mut self, proto: Gc, msg: &str) -> Value {
        let msg = JsStr::from_text(msg, &mut self.heap);
        self.make_error_of(proto, msg)
    }

    fn make_error_of(&mut self, proto: Gc, msg: JsStr) -> Value {
        let stack = Some(Box::new(self.capture_stack(None)));
        let o = self.new_object_with(Some(proto), ObjectKind::Error(stack));
        self.add_own_stack(o);
        let m = Value::String(msg);
        self.define_value(
            o,
            crate::atoms::names::MESSAGE.into(),
            m,
            crate::shape::WRITABLE | crate::shape::CONFIGURABLE,
        );
        Value::Object(o)
    }

    /// A `TypeError` completion.
    pub(crate) fn type_error<T>(&mut self, msg: &str) -> JsResult<T> {
        let p = self.intrinsics.type_error_prototype;
        Err(Throw::Value(self.make_error(p, msg)))
    }

    /// A `RangeError` completion.
    pub(crate) fn range_error<T>(&mut self, msg: &str) -> JsResult<T> {
        let p = self.intrinsics.range_error_prototype;
        Err(Throw::Value(self.make_error(p, msg)))
    }

    /// A `ReferenceError` completion.
    pub(crate) fn reference_error<T>(&mut self, msg: &str) -> JsResult<T> {
        let p = self.intrinsics.reference_error_prototype;
        Err(Throw::Value(self.make_error(p, msg)))
    }

    /// A `SyntaxError` completion.
    pub(crate) fn syntax_error<T>(&mut self, msg: &str) -> JsResult<T> {
        let p = self.intrinsics.syntax_error_prototype;
        Err(Throw::Value(self.make_error(p, msg)))
    }

    /// A `SyntaxError` completion whose message shows text that may be no valid UTF-16.
    pub(crate) fn syntax_error_of_units<T>(&mut self, msg: &[u16]) -> JsResult<T> {
        let p = self.intrinsics.syntax_error_prototype;
        let msg = self.heap.alloc_str(msg);
        Err(Throw::Value(self.make_error_of(p, msg)))
    }

    /// The error scripts see for source that did not compile: a `SyntaxError`, or the
    /// `RangeError` of a call stack too deep for source nested deeper than the stack allows.
    pub(crate) fn compile_error<T>(&mut self, e: &crate::lexer::SyntaxError) -> JsResult<T> {
        if e.out_of_memory {
            Err(Throw::Terminate(Termination::HeapLimit))
        } else if e.too_deep {
            self.range_error(&e.message)
        } else {
            self.syntax_error(&e.message)
        }
    }

    /// The host's error for source that did not compile.
    pub(crate) fn compile_failure(e: crate::lexer::SyntaxError) -> JsError {
        if e.out_of_memory {
            JsError::Terminated(Termination::HeapLimit)
        } else {
            JsError::Syntax(e)
        }
    }

    /// Fails with a `RangeError` when the native stack is low (see [`crate::stack`]).
    pub(crate) fn check_stack(&mut self) -> JsResult<()> {
        if crate::stack::is_low() {
            return self.range_error(crate::stack::TOO_DEEP);
        }
        Ok(())
    }

    /// Converts an abrupt completion into a host error.
    pub(crate) fn js_error_from(&mut self, t: Throw) -> JsError {
        match t {
            Throw::Terminate(t) => JsError::Terminated(t),
            Throw::Value(v) => {
                let name = self.error_name_of(&v);
                let message = self.display_value(&v);
                JsError::Thrown {
                    name,
                    message,
                    value: v,
                }
            }
        }
    }

    fn error_name_of(&self, v: &Value) -> String {
        let Value::Object(g) = v else {
            return String::new();
        };
        // The constructor's name, read without invoking getters where possible.
        let mut cur = Some(*g);
        while let Some(o) = cur {
            if let Some((_, p)) = self
                .heap
                .obj(o)
                .get_named(&self.shapes, crate::atoms::names::CONSTRUCTOR)
                && let crate::object::Slot::Data(ref c) = p.slot
                && let Some(c) = c.as_object()
            {
                if let Some((_, n)) = self
                    .heap
                    .obj(c)
                    .get_named(&self.shapes, crate::atoms::names::NAME)
                    && let crate::object::Slot::Data(ref s) = n.slot
                    && let Some(s) = s.as_str()
                {
                    return s.to_rust_string(&self.heap);
                }
                return String::new();
            }
            cur = self.heap.obj(o).proto;
        }
        String::new()
    }

    /// A best-effort display string (`String(v)`, falling back on errors).
    pub fn display_value(&mut self, v: &Value) -> String {
        match self.to_string(v) {
            Ok(s) => s.to_rust_string(&self.heap),
            Err(_) => match v {
                Value::Object(_) => "[object]".into(),
                Value::Symbol(s) => self.atoms.debug_name(*s),
                _ => "<value>".into(),
            },
        }
    }

    /// Records whether native code is running: its new objects are rooted in the scratch list
    /// then, so the heap pins only strings and `BigInt`s; otherwise it pins every new cell.
    #[inline]
    pub(crate) const fn set_in_native(&mut self, in_native: bool) {
        self.in_native = in_native;
        self.heap.pin_objects = !in_native;
    }

    /// A string value holding Rust text (rooted until the next top-level entry point, like
    /// every value the host gets back; root it with a `host::RootTable` to keep it longer).
    pub fn string_value(&mut self, text: &str) -> Value {
        Value::String(self.heap.alloc_str_text(text))
    }

    /// A string value holding UTF-16 code units (rooted as for [`Runtime::string_value`]).
    pub fn string_from_units(&mut self, units: &[u16]) -> Value {
        Value::String(self.heap.alloc_str(units))
    }

    /// `ToBoolean`.
    #[must_use]
    pub fn truthy(&self, v: &Value) -> bool {
        self.heap.truthy(v)
    }

    /// The text of a string (lone surrogates become U+FFFD).
    #[must_use]
    pub fn string_text(&self, s: JsStr) -> String {
        self.heap.to_rust_string(s)
    }

    /// Copies an ASCII string into `out` when it fits, returning its length (`None` for
    /// longer strings and strings with other characters): text for the host without a Rust
    /// `String`.
    #[must_use]
    pub fn copy_ascii(&self, s: JsStr, out: &mut [u8]) -> Option<usize> {
        match self.heap.str_units(s) {
            crate::heap::StrUnits::Latin1(bytes)
                if bytes.len() <= out.len() && bytes.is_ascii() =>
            {
                out[..bytes.len()].copy_from_slice(bytes);
                Some(bytes.len())
            }
            _ => None,
        }
    }

    /// The elements of array `g` as numbers when every element is a number held in its
    /// dense storage (reading them runs no script); `None` for anything else.
    #[must_use]
    pub fn dense_numbers(&self, g: Gc) -> Option<Vec<f64>> {
        let o = self.heap.obj(g);
        let ObjectKind::Array { length, .. } = o.kind else {
            return None;
        };
        let len = length as usize;
        if len == 0 {
            return Some(Vec::new());
        }
        let v = o.elements.dense_vec()?;
        if v.len() != len {
            return None;
        }
        (0..len).map(|i| v.get(i)?.as_number()).collect()
    }

    /// The code units of a string.
    #[must_use]
    pub fn string_units(&self, s: JsStr) -> &[u16] {
        self.heap.units(s)
    }

    /// The arena for one parse and compile; give it back with [`Self::put_arena`] so its
    /// memory is reused (a nested parse meanwhile gets a fresh one).
    pub(crate) fn take_arena(&mut self) -> crate::arena::Arena {
        let arena = std::mem::take(&mut self.arena);
        // Half of what is left, as the code made from the tree takes about as much again; at
        // least a share of the bound, as garbage no collection freed yet counts too.
        arena.set_budget(
            self.max_heap
                .map(|max| (max.saturating_sub(self.used_bytes()) / 2).max(max / 8)),
        );
        arena
    }

    /// Returns the arena taken with [`Self::take_arena`], emptied.
    pub(crate) fn put_arena(&mut self, mut arena: crate::arena::Arena) {
        arena.reset();
        crate::stack::recover();
        self.arena = arena;
    }

    /// The string cell of a string atom (made on first use; it lives as long as the atom).
    pub(crate) fn atom_string(&mut self, a: Atom) -> JsStr {
        if let Some(g) = self.atoms.cell(a) {
            return JsStr(g);
        }
        // A base atom's text is read from the base, without making its string.
        let s = match self.atoms.units(a) {
            Some(units) => self.heap.alloc_str(units),
            None => self.heap.empty_str(),
        };
        self.atoms.set_cell(a, s.0);
        s
    }

    /// The string value of a compile-time string (interned once per runtime, see
    /// `ConstStr::cached_atom`).
    pub(crate) fn const_string(&mut self, c: &crate::string::ConstStr) -> JsStr {
        let a = c
            .cached_atom(self.id)
            .unwrap_or_else(|| self.const_atom_slow(c));
        self.atom_string(a)
    }

    /// [`Runtime::const_string`]'s atom when the string does not remember this runtime's:
    /// from the runtime's own cache when another runtime running the same code took the
    /// string's word, else interned (and remembered in both).
    #[cold]
    fn const_atom_slow(&mut self, c: &crate::string::ConstStr) -> Atom {
        let at = const_atom_place(c.addr());
        if let Some(Some((s, a))) = self.const_atoms.as_deref().map(|cache| &cache[at])
            && s.ptr_eq(c)
        {
            return *a;
        }
        // Kept here only once a string's word was another runtime's (a runtime running code
        // no other runtime runs never allocates the cache).
        let elsewhere = c.cached_runtime().is_some_and(|id| id != self.id);
        let a = self.atoms.intern_const(c);
        c.cache_atom(self.id, a);
        if elsewhere || self.const_atoms.is_some() {
            let cache = self
                .const_atoms
                .get_or_insert_with(|| std::iter::repeat_with(|| None).take(CONST_ATOMS).collect());
            // The entry holds the string, so its address names it while there.
            cache[at] = Some((c.clone(), a));
        }
        a
    }

    /// Interns a string's text as a (collectable) atom, adopting the string as the atom's cell.
    pub(crate) fn intern_js(&mut self, s: JsStr) -> Atom {
        // The text is hashed once per string cell, which caches the hash.
        let atoms = &mut self.atoms;
        let heap = &self.heap;
        let cached = heap.str_hash_cell(s);
        let a = heap.with_units(s, |u| {
            let mut hash = cached.get();
            if hash == 0 {
                hash = crate::atoms::units_hash(u);
                cached.set(hash);
            }
            atoms.intern_collectable_hashed(u, hash)
        });
        if self.atoms.cell(a).is_none() {
            self.atoms.set_cell(a, s.0);
        }
        a
    }

    /// The property key for a string.
    pub(crate) fn key_js(&mut self, s: JsStr) -> PropertyKey {
        // Computed keys repeat (`bag[k]` with `k` from a small set of strings): the last key
        // made from each string cell, by cell, until the next collection (which may free
        // the cell or the atom).
        let at = s.0.raw() as usize % KEY_CACHE_SIZE;
        if let Some((cell, key)) = self.key_cache[at]
            && cell == s.0.raw()
        {
            return key;
        }
        let key = self.key_js_uncached(s);
        self.key_cache[at] = Some((s.0.raw(), key));
        key
    }

    fn key_js_uncached(&mut self, s: JsStr) -> PropertyKey {
        let index = match self.heap.str_units(s) {
            crate::heap::StrUnits::Latin1(b) if b.len() <= 10 => {
                let mut buf = [0_u16; 10];
                for (u, &c) in buf.iter_mut().zip(b) {
                    *u = u16::from(c);
                }
                crate::atoms::array_index(&buf[..b.len()])
            }
            crate::heap::StrUnits::Latin1(_) => None,
            crate::heap::StrUnits::Utf16(u) => crate::atoms::array_index(u),
        };
        index.map_or_else(|| PropertyKey::Atom(self.intern_js(s)), PropertyKey::Index)
    }

    /// Clears host temporaries (called at each top-level entry point).
    pub(crate) fn enter_host_call(&mut self) {
        if self.frames.is_empty() && self.native_depth == 0 {
            self.scratch.clear();
            self.heap.pins.clear();
            self.pin_base = 0;
        }
    }
}

/// Executed instructions by variant while the script profile runs.
#[cfg(feature = "script-profile")]
pub(crate) struct OpProfile {
    counts: Vec<u64>,
    pairs: Vec<u64>,
    prev: u8,
}

#[cfg(feature = "script-profile")]
impl OpProfile {
    /// Counts the instruction at `pc` of `bytes`.
    pub(crate) fn record(&mut self, bytes: &[u8], pc: usize) {
        let v = crate::bytecode::variant_index(bytes, pc);
        self.counts[usize::from(v)] += 1;
        self.pairs[usize::from(self.prev) * 256 + usize::from(v)] += 1;
        self.prev = v;
    }

    /// The counts as script-profile rows (`op\t<variant>` and `pair\t<a> <b>`), reset.
    fn take(&mut self) -> Vec<(String, u64)> {
        let name = |v: usize| crate::bytecode::variant_name(v);
        let mut rows = Vec::new();
        for (v, n) in self.counts.iter_mut().enumerate() {
            if *n > 0 {
                rows.push((format!("op\t{}", name(v)), std::mem::take(n)));
            }
        }
        for (i, n) in self.pairs.iter_mut().enumerate() {
            if *n > 0 {
                rows.push((
                    format!("pair\t{} {}", name(i / 256), name(i % 256)),
                    std::mem::take(n),
                ));
            }
        }
        self.prev = 0xFF;
        rows
    }
}

#[cfg(test)]
mod const_atom_tests {
    use super::{Runtime, RuntimeOptions};
    use crate::string::ConstStr;

    #[test]
    fn runtimes_sharing_a_string_constant_keep_its_atom_each() {
        let mut a = Runtime::new(RuntimeOptions::default());
        let mut b = Runtime::new(RuntimeOptions::default());
        let shared = ConstStr::from_text("a string constant two runtimes load");
        let own = ConstStr::from_text("a string constant one runtime loads");
        b.atoms.intern_str("another atom first");
        let text = |rt: &mut Runtime, c: &ConstStr| {
            let s = rt.const_string(c);
            s.to_rust_string(&rt.heap)
        };
        for _ in 0..3 {
            text(&mut a, &shared);
            text(&mut a, &own);
        }
        // Alone it needs no cache of its own.
        assert!(a.const_atoms.is_none());
        text(&mut b, &shared);
        assert!(b.const_atoms.is_some());
        text(&mut a, &shared);
        // From now on the string's word stays as it is, and each reads its own atom.
        let word = shared.cached_runtime();
        for _ in 0..3 {
            assert_eq!(text(&mut a, &shared), "a string constant two runtimes load");
            assert_eq!(text(&mut b, &shared), "a string constant two runtimes load");
            assert_eq!(shared.cached_runtime(), word);
        }
        assert_ne!(a.const_atom_slow(&shared), b.const_atom_slow(&shared));
    }
}
