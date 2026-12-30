//! Realm images (track J5): a fresh realm captured once per process and atom base, then
//! copied into later runtimes on that base instead of being built again.
//!
//! The first runtime on a frozen atom base ([`RuntimeOptions::atom_base`]) builds its realm
//! and offers it: after a full collection, its heap ([`crate::heap::HeapImage`]) and the
//! runtime state describing the realm (shapes, intrinsics, global lexical bindings, lazy
//! builtins, the atoms' string cells, the `RegExp` fast-path state) are kept for the
//! process. Later runtimes on the same base copy them in. The image names atoms by id: the
//! base's, then the realm's own (kept with it and given the same ids in each copy). Caches
//! (lookups, `instanceof`, number strings, compiled patterns) start empty in each copy, as
//! they do in a built realm.
//!
//! [`Runtime::capture_realm_image`] captures a realm after its scripts ran, when their code
//! came from code-cache bytes: closures and environment layouts are named by their place in
//! the tree the bytes load to ([`super::code_paths`]), and each copy loads the same bytes and
//! points them at its own functions.
//!
//! [`RuntimeOptions::atom_base`]: super::RuntimeOptions::atom_base

use std::sync::{Arc, Mutex, PoisonError};

use std::collections::BTreeMap;

use std::rc::Rc;

use super::code_paths::{Decoded, body_at, closure_at, layout_at, script_names};
use super::{
    GlobalLexTable, Intrinsics, LazyAccessor, LazyBuiltin, LazyTable, Runtime, RuntimeOptions,
};
use crate::atoms::{AtomBase, Atoms};
use crate::heap::{Declined, HeapImage};
use crate::shape::Shapes;
use crate::value::Atom;

/// A script's source and the code-cache bytes it was loaded from.
type ScriptBytes = (Arc<str>, Arc<[u8]>);

/// A template object by the path of the code that made it (the script's index first) and
/// the instruction's constant index.
type Template = (Box<[u32]>, u32, crate::value::Gc);

/// What a closure's code was where the capture found it: a copy checks that the function at
/// its path is the same (its place in the source and its kind) before running it, as bytes
/// other than the image's (a cache's later ones) are trusted only to load to the same tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    span: (u32, u32),
    kind: crate::ast::FunctionKind,
    flags: [bool; 3],
    length: u32,
}

impl Mark {
    const fn of(code: &crate::bytecode::Code) -> Self {
        Self {
            span: code.span,
            kind: code.kind,
            flags: [code.is_async, code.is_generator, code.is_class_constructor],
            length: code.length,
        }
    }
}

/// A realm as the process keeps it for copying into later runtimes (see the module docs).
pub struct RealmImage {
    /// The atom base the image's atom ids are from.
    base: Arc<AtomBase>,
    heap: HeapImage,
    /// The scripts whose functions the image's closures run: each one's source and the
    /// code-cache bytes it was loaded from (each copy loads them again).
    scripts: Box<[ScriptBytes]>,
    /// The template objects the scripts made, by the code that made them (its path, the
    /// script's index first) and the instruction's constant index: each copy caches them for
    /// its own code at those paths.
    templates: Box<[Template]>,
    /// What each closure's code is (in the order of the heap image's closure codes).
    marks: Box<[Mark]>,
    /// Runtime state, cloned into each copy (behind a lock: shapes keep lookup counters).
    state: Mutex<State>,
    /// The scripts' code as the latest copy loaded it: kept, so the next copy (often made
    /// after the last one closed) runs the same decoded code instead of decoding it again
    /// (copies' atoms for the bytes are the same ids, see [`crate::code_cache`]).
    kept: Mutex<Vec<Arc<crate::bytecode::Code>>>,
}

/// The runtime state describing an image's realm.
struct State {
    shapes: Shapes,
    intrinsics: Intrinsics,
    global_lex: GlobalLexTable,
    global_lex_version: u32,
    global_lex_counter: u32,
    lazy_builtins: LazyTable<LazyBuiltin>,
    lazy_accessors: LazyTable<LazyAccessor>,
    closure_shapes: [u32; 2],
    typeof_atoms: [Atom; 8],
    atom_cells: Vec<u32>,
    /// The atoms the realm made after its base's (private names, new names), by id.
    own_atoms: Vec<crate::atoms::OwnAtom>,
    regexp_fast: crate::builtins::regexp::RegExpFastImage,
}

impl std::fmt::Debug for RealmImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealmImage")
            .field("copied_bytes", &self.heap.copied_bytes())
            .field("scripts", &self.scripts.len())
            .finish_non_exhaustive()
    }
}

impl RealmImage {
    /// The bytes of cells each copy of the image starts with.
    #[must_use]
    pub fn copied_bytes(&self) -> usize {
        self.heap.copied_bytes()
    }

    /// Gives `rt`, made over a heap copied from this image ([`crate::heap::Heap::from_image`])
    /// on the image's atom base, the realm's runtime state.
    fn apply(&self, rt: &mut Runtime) {
        debug_assert!(rt.atoms.base().is_some_and(|b| Arc::ptr_eq(b, &self.base)));
        let s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        rt.shapes = s.shapes.clone();
        *rt.intrinsics = s.intrinsics.clone();
        rt.global = rt.intrinsics.global;
        rt.global_lex = s.global_lex.clone();
        rt.global_lex_version = s.global_lex_version;
        rt.global_lex_counter = s.global_lex_counter;
        rt.lazy_builtins.clone_from(&s.lazy_builtins);
        rt.lazy_accessors.clone_from(&s.lazy_accessors);
        rt.closure_shapes = s.closure_shapes;
        rt.typeof_atoms = s.typeof_atoms;
        rt.atoms.set_cell_table(&s.atom_cells);
        rt.regexp_fast = crate::builtins::regexp::RegExpFast::from_image(&s.regexp_fast);
    }
}

/// The process's realm images, by atom base (a process's documents share one base; a few
/// more for hosts and tests that make others).
static IMAGES: Mutex<Vec<Arc<RealmImage>>> = Mutex::new(Vec::new());

/// The most bases a process keeps images for (each image keeps its base alive).
const MAX_IMAGES: usize = 4;

fn images() -> std::sync::MutexGuard<'static, Vec<Arc<RealmImage>>> {
    IMAGES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The process's realm image for `base`, if one was captured.
pub fn process_image(base: &Arc<AtomBase>) -> Option<Arc<RealmImage>> {
    images()
        .iter()
        .find(|image| Arc::ptr_eq(&image.base, base))
        .cloned()
}

/// A runtime with its realm copied from `image` (on `image`'s base, which `options` must
/// name); the options back when the image's scripts do not load again.
///
/// With a script code cache, each script loads from the cache's latest bytes for its source
/// when they differ from the image's (the same compile, so the same paths, with the bodies
/// documents compiled since: a copy does not compile them again), falling back to the
/// image's; and the copy offers its scripts to the cache again when it drops, as a runtime
/// that ran them does.
fn copied(
    mut options: RuntimeOptions,
    image: &RealmImage,
    cache: Option<&Rc<dyn super::ModuleCodeCache>>,
) -> Result<Runtime, RuntimeOptions> {
    if let Some(cache) = cache {
        let mut fresher = false;
        let scripts: Vec<ScriptBytes> = image
            .scripts
            .iter()
            .map(|(source, bytes)| {
                match cache
                    .lookup_shared(source)
                    .filter(|(latest, _)| cache.accepts(source) && !Arc::ptr_eq(latest, bytes))
                {
                    Some((latest, shared)) => {
                        fresher = true;
                        (shared, latest)
                    }
                    None => (Arc::clone(source), Arc::clone(bytes)),
                }
            })
            .collect();
        if fresher {
            match load(options, image, &scripts, Some(cache)) {
                Ok(rt) => return Ok(rt),
                Err(back) => options = back,
            }
        }
    }
    load(options, image, &image.scripts, cache)
}

/// [`copied`] with its scripts loaded from `scripts` (the image's, in order).
fn load(
    options: RuntimeOptions,
    image: &RealmImage,
    scripts: &[ScriptBytes],
    cache: Option<&Rc<dyn super::ModuleCodeCache>>,
) -> Result<Runtime, RuntimeOptions> {
    let mut atoms = Atoms::with_base(Arc::clone(&image.base));
    // The realm's own atoms first, with the ids its cells name them by (the scripts' names
    // among them).
    atoms.push_own_image(
        &image
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .own_atoms,
    );
    let mut tops = Vec::with_capacity(scripts.len());
    for (source, bytes) in scripts {
        match crate::code_cache::deserialize_shared(bytes, &mut atoms, source) {
            Some(top) => tops.push(top),
            None => return Err(options),
        }
    }
    let mut decoded = Decoded::new();
    let codes = image
        .heap
        .closure_codes()
        .iter()
        .map(|path| {
            let (script, path) = path.split_first()?;
            closure_at(tops.get(*script as usize)?, path, &mut decoded)
        })
        .collect::<Option<Vec<_>>>();
    let layouts = image
        .heap
        .env_layouts()
        .iter()
        .map(|at| {
            let (script, at) = at.split_first()?;
            layout_at(tops.get(*script as usize)?, at, &mut decoded)
        })
        .collect::<Option<Vec<_>>>();
    let templates = image
        .templates
        .iter()
        .map(|(path, idx, g)| {
            let (script, path) = path.split_first()?;
            let body = body_at(tops.get(*script as usize)?, path, &mut decoded)?;
            let template = super::TemplateObject {
                code: Rc::downgrade(&body),
                object: *g,
                realm: 0,
            };
            Some(((Runtime::code_key(&body), *idx), template))
        })
        .collect::<Option<BTreeMap<_, _>>>();
    let (Some(codes), Some(layouts), Some(templates)) = (codes, layouts, templates) else {
        return Err(options);
    };
    // Each path leads to the function the capture found there.
    let same = codes.len() == image.marks.len()
        && codes
            .iter()
            .zip(&image.marks)
            .all(|(code, mark)| Mark::of(code.named()) == *mark);
    if !same {
        return Err(options);
    }
    let space = crate::heap::SpaceOptions {
        protect_uncommitted: options.protect_uncommitted_heap,
        ..crate::heap::SpaceOptions::default()
    };
    let heap = crate::heap::Heap::from_image(space, &image.heap, &codes, &layouts);
    // A closure whose placeholder's body a path decoded finds it compiled when first called,
    // and checks nothing then: its environment is checked against what the body needs here,
    // as that call would have (a closure without its instance finds the instance a path made
    // through it, if one did).
    for (g, code) in image.heap.closure_cells().zip(&codes) {
        let Some(checked) = code
            .made()
            .and_then(|made| decoded.get(&Rc::as_ptr(made).addr()))
        else {
            continue;
        };
        let env = match &heap.obj(g).kind {
            crate::object::ObjectKind::Function(c) => c.env,
            _ => None,
        };
        #[cfg(test)]
        tests::NEEDS_CHECKED.with(|n| n.set(n.get() + 1));
        #[cfg(test)]
        let met = !tests::FAIL_NEEDS.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let met = true;
        if !met || !super::call::env_meets_needs(&heap, checked.needs(), env) {
            return Err(options);
        }
    }
    *image.kept.lock().unwrap_or_else(PoisonError::into_inner) =
        tops.iter().map(|top| top.shared()).collect();
    let mut rt = Runtime::with_heap(options, heap, atoms);
    image.apply(&mut rt);
    rt.template_cache = templates;
    if let Some(cache) = cache {
        rt.cached_code
            .extend(tops.iter().map(|top| super::CachedCode {
                cache: Rc::clone(cache),
                code: Some(Rc::clone(top)),
                module: 0,
            }));
    }
    rt.image_code = tops;
    Ok(rt)
}

/// A runtime with its realm copied from `image`, else (its scripts' bytes do not load again,
/// or their functions do not fit the image's environments, which only damaged bytes do)
/// built as without an image.
pub fn copy(options: RuntimeOptions, image: &RealmImage) -> Runtime {
    copied(options, image, None).unwrap_or_else(|options| {
        Runtime::new(RuntimeOptions {
            realm_image: false,
            ..options
        })
    })
}

impl Runtime {
    /// Captures this runtime's realm, after its scripts ran, as an image later runtimes on the
    /// same atom base copy instead of building their realm and running the scripts again
    /// ([`Runtime::from_realm_image`]).
    ///
    /// The runtime must be at rest (no running code, jobs or persistent handles), on a frozen
    /// atom base, its scripts loaded from code-cache bytes.
    ///
    /// What the host keeps is its own: values it roots (cell handles mean the same cells in
    /// every copy, so a host roots them again there) and its realm data
    /// ([`Runtime::set_realm_host_data`]), which a copy starts without.
    ///
    /// What the host put in the realm's cells is copied verbatim into every copy, on any
    /// thread: host functions' identities ([`crate::object::HostId`]: entry points, keys and
    /// data) and host objects' classes and internal slots must mean the same in every runtime
    /// of the process (function pointers, ids into tables every runtime has alike), never an
    /// address of one runtime's or one thread's data.
    ///
    /// The runtime's state is checked first, without cost. Capture then collects (a full
    /// collection, which a capture that declines over its cells has still done: what such
    /// cells are is only known once garbage is gone).
    ///
    /// # Errors
    ///
    /// * Declined: the runtime holds something an image does not copy (named for
    ///   diagnostics), and nothing was captured.
    pub fn capture_realm_image(&mut self) -> Result<Arc<RealmImage>, Declined> {
        let base = self
            .atoms
            .base()
            .cloned()
            .ok_or(Declined::State("no atom base"))?;
        capture(self, &base).map(Arc::new)
    }

    /// The free checks [`Runtime::capture_realm_image`] makes before its collection: on a
    /// frozen atom base and at rest.
    ///
    /// # Errors
    ///
    /// * Declined: the runtime's state, named for diagnostics.
    pub fn realm_image_state(&self) -> Result<(), Declined> {
        let base = self.atoms.base().ok_or(Declined::State("no atom base"))?;
        check_state(self, base)
    }

    /// A runtime whose realm is a copy of `image` ([`Runtime::capture_realm_image`]): its
    /// cells, its state, and its scripts' functions (loaded from the same code-cache bytes,
    /// their bodies decoded on first call). `None` unless `options` names the image's atom
    /// base, or when the scripts' bytes do not load to functions that fit the image (which
    /// only damaged bytes do): the caller then builds its realm and runs its scripts itself.
    #[must_use]
    pub fn from_realm_image(options: RuntimeOptions, image: &Arc<RealmImage>) -> Option<Self> {
        let same = options
            .atom_base
            .as_ref()
            .is_some_and(|b| Arc::ptr_eq(b, &image.base));
        same.then(|| copied(options, image, None).ok()).flatten()
    }

    /// [`Runtime::from_realm_image`] for a runtime with the script code cache `cache` (also
    /// set as its [`Runtime::set_script_code_cache`]): the image's scripts load from the
    /// cache's latest bytes for their sources when those fit (bodies compiled since the image
    /// was captured come compiled), and the copy offers them again when it drops, as a
    /// runtime that ran the scripts does.
    #[must_use]
    pub fn from_realm_image_with_cache(
        options: RuntimeOptions,
        image: &Arc<RealmImage>,
        cache: Rc<dyn super::ModuleCodeCache>,
    ) -> Option<Self> {
        let same = options
            .atom_base
            .as_ref()
            .is_some_and(|b| Arc::ptr_eq(b, &image.base));
        let mut rt = same
            .then(|| copied(options, image, Some(&cache)).ok())
            .flatten()?;
        rt.set_script_code_cache(Some(cache));
        Some(rt)
    }
}

/// Offers `rt`'s freshly built realm on `base` as the process's image for it, unless the
/// process has one (or keeps as many as it will).
pub fn offer(rt: &mut Runtime, base: &Arc<AtomBase>) {
    let has = |images: &mut Vec<Arc<RealmImage>>| {
        // An image whose base only it holds can never be looked up again (a lookup names
        // the base): its place goes to this one.
        images.retain(|i| Arc::strong_count(&i.base) > 1);
        images.len() >= MAX_IMAGES || images.iter().any(|i| Arc::ptr_eq(&i.base, base))
    };
    // A test forcing a decline gets its capture whether or not the process has room.
    #[cfg(test)]
    let forced = tests::FORCE_DECLINE.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let forced = false;
    if (!forced && has(&mut images())) || declined(base) {
        return;
    }
    match capture(rt, base) {
        Ok(image) => {
            let mut images = images();
            if !has(&mut images) {
                images.push(Arc::new(image));
            }
        }
        // Every runtime on the base builds the same realm: none tries again.
        Err(_) => DECLINED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::downgrade(base)),
    }
}

/// Bases whose realm a capture declined (weak: a base that is gone frees its entry, and its
/// address cannot be reused while the entry exists).
static DECLINED: Mutex<Vec<std::sync::Weak<AtomBase>>> = Mutex::new(Vec::new());

/// Whether a capture of the realm on `base` declined before.
fn declined(base: &Arc<AtomBase>) -> bool {
    let mut declined = DECLINED.lock().unwrap_or_else(PoisonError::into_inner);
    declined.retain(|b| b.strong_count() > 0);
    declined
        .iter()
        .any(|b| std::ptr::eq(b.as_ptr(), Arc::as_ptr(base)))
}

/// Declines unless `rt` is on `base` and at rest (no running code, jobs, handles or realms
/// of its own; its scripts' code kept).
fn check_state(rt: &Runtime, base: &Arc<AtomBase>) -> Result<(), Declined> {
    match state_declines(rt, base).first() {
        Some(&why) => Err(Declined::State(why)),
        None => Ok(()),
    }
}

/// Every reason [`check_state`] declines for.
fn state_declines(rt: &Runtime, base: &Arc<AtomBase>) -> Vec<&'static str> {
    let checks = [
        (
            rt.atoms.base().is_some_and(|b| Arc::ptr_eq(b, base)),
            "not on the base",
        ),
        (
            rt.realms.len() == 1 && rt.realms[0].is_none(),
            "realms of its own",
        ),
        (rt.frames.is_empty() && rt.stack.is_empty(), "running code"),
        (rt.jobs.is_empty(), "pending jobs"),
        (!rt.has_waiting_imports(), "waiting imports"),
        (rt.async_context.is_none(), "an async context"),
        (rt.persistent.is_empty(), "persistent handles"),
        // The host's realm data (`Runtime::set_realm_host_data`) is not copied: a copy starts
        // without, and its host gives it its own.
        (rt.host_defined.is_empty(), "host-defined values"),
        (
            rt.cached_code.iter().all(|c| c.code.is_some()),
            "cached modules",
        ),
    ];
    checks
        .into_iter()
        .filter(|(ok, _)| !ok)
        .map(|(_, why)| why)
        .collect()
}

/// The scripts a capture's closures may run (those loaded from code-cache bytes), and their
/// functions and environment layouts named by path (see [`super::code_paths`]).
struct Named {
    scripts: Vec<ScriptBytes>,
    tops: Vec<Rc<crate::bytecode::FunctionCode>>,
    codes: BTreeMap<usize, Box<[u32]>>,
    /// The instances whose constants are a level of their tree (see `ScriptNames::bodies`).
    bodies: std::collections::BTreeSet<usize>,
    layouts: BTreeMap<usize, Box<[u32]>>,
}

impl Named {
    fn code(&self, f: &crate::bytecode::FunctionCode) -> Option<Box<[u32]>> {
        self.codes.get(&std::ptr::from_ref(f).addr()).cloned()
    }

    /// A closure's code: its function's instance, or the function's place in the instance
    /// its code is nested in.
    fn closure(&self, c: &crate::object::Closure) -> Option<Box<[u32]>> {
        if let Some(f) = c.instance() {
            return self.code(f);
        }
        let (parent, index) = c.nested()?;
        let addr = Rc::as_ptr(parent).addr();
        if !self.bodies.contains(&addr) {
            return None;
        }
        let step = super::code_paths::nested_step(parent, index)?;
        let path = self.codes.get(&addr)?;
        Some(path.iter().copied().chain(std::iter::once(step)).collect())
    }

    fn layout(&self, l: &crate::bytecode::EnvLayout) -> Option<Box<[u32]>> {
        self.layouts.get(&std::ptr::from_ref(l).addr()).cloned()
    }

    /// `rt`'s template objects by the path of the body that made them: that body must still
    /// be the one at its path (cache keys are addresses), holding a template at the index.
    fn templates(&self, rt: &Runtime) -> Result<Vec<Template>, Declined> {
        let outside = Declined::Cell("template of code outside the scripts");
        let mut templates = Vec::with_capacity(rt.template_cache.len());
        for (&(addr, idx), template) in &rt.template_cache {
            let path = self.codes.get(&addr).ok_or(outside)?;
            let (script, rest) = path.split_first().ok_or(outside)?;
            let body = self
                .tops
                .get(*script as usize)
                .and_then(|top| body_at(top, rest, &mut Decoded::new()))
                .filter(|b| Runtime::code_key(b) == addr)
                .filter(|b| {
                    matches!(
                        b.consts.get(idx as usize),
                        Some(crate::bytecode::Const::Template(_))
                    )
                });
            if body.is_none() {
                return Err(outside);
            }
            templates.push((path.clone(), idx, template.object));
        }
        Ok(templates)
    }
}

/// Collects `rt` fully (at rest: cells pinned while it ran are reachable or garbage now)
/// and names its scripts' functions.
fn collect_and_name(rt: &mut Runtime) -> Result<Named, Declined> {
    rt.heap.pins.clear();
    let jobs = rt.jobs.len();
    rt.collect_garbage();
    rt.heap.finish_sweep();
    // The collection found registered targets dead and queued their cleanups: they are this
    // runtime's to run, and a copy would never run them (its registries no longer hold the
    // cells). The runtime runs them as it would have; a later capture may then succeed.
    if rt.jobs.len() != jobs {
        return Err(Declined::State("finalizers due"));
    }
    let mut named = Named {
        scripts: Vec::new(),
        tops: Vec::new(),
        codes: BTreeMap::new(),
        bodies: std::collections::BTreeSet::new(),
        layouts: BTreeMap::new(),
    };
    // The scripts it loaded, and (a copy of an image) those its realm came with, once each.
    let loaded: Vec<&Rc<crate::bytecode::FunctionCode>> = rt
        .cached_code
        .iter()
        .filter_map(|c| c.code.as_ref())
        .collect();
    let came_with = rt
        .image_code
        .iter()
        .filter(|top| !loaded.iter().any(|l| Rc::ptr_eq(l, top)));
    for code in loaded.iter().copied().chain(came_with) {
        let Some(source) = code.source() else {
            continue;
        };
        // Bytes written from the tree now hold every body compiled so far, from source too
        // (as a runtime's offer when it drops): paths go through all of them. Else the bytes
        // it loaded, through the bodies decoded from them.
        let (bytes, every_body) = match crate::code_cache::serialize_shared(code, &rt.atoms) {
            Some(bytes) => (bytes, true),
            None => match crate::code_cache::bytes_of(code) {
                Some(bytes) => (bytes, false),
                None => continue,
            },
        };
        let index = u32::try_from(named.scripts.len()).map_err(|_| Declined::State("scripts"))?;
        let tree = script_names(code, every_body);
        let in_script = |path: &[u32]| std::iter::once(index).chain(path.iter().copied()).collect();
        for (addr, path) in tree.codes {
            named.codes.entry(addr).or_insert_with(|| in_script(&path));
        }
        named.bodies.extend(tree.bodies);
        for (addr, at) in tree.layouts {
            named.layouts.entry(addr).or_insert_with(|| in_script(&at));
        }
        named.scripts.push((Arc::clone(source), bytes));
        named.tops.push(Rc::clone(code));
    }
    Ok(named)
}

impl Runtime {
    /// Every reason [`Runtime::capture_realm_image`] would decline for now, with how many
    /// cells give it (diagnostics: what an image of this realm still needs to copy). Empty
    /// when it would capture. Collects, as a capture does.
    pub fn realm_image_declines(&mut self) -> BTreeMap<&'static str, usize> {
        let mut out = BTreeMap::new();
        let Some(base) = self.atoms.base().cloned() else {
            out.insert("no atom base", 1);
            return out;
        };
        for why in state_declines(self, &base) {
            out.insert(why, 1);
        }
        let named = match collect_and_name(self) {
            Ok(named) => named,
            Err(d) => {
                out.insert(d.reason(), 1);
                return out;
            }
        };
        if let Err(d) = named.templates(self) {
            out.insert(d.reason(), 1);
        }
        let code = |c: &crate::object::Closure| named.closure(c);
        let layout = |l: &crate::bytecode::EnvLayout| named.layout(l);
        for (reason, n) in self.heap.image_declines(&crate::heap::Names {
            code: &code,
            layout: &layout,
        }) {
            *out.entry(reason).or_default() += n;
        }
        out
    }
}

/// Captures `rt`'s realm (right after it was built); declines, saying why (diagnostics),
/// when it holds anything an image does not copy.
fn capture(rt: &mut Runtime, base: &Arc<AtomBase>) -> Result<RealmImage, Declined> {
    #[cfg(test)]
    {
        tests::CAPTURES.with(|c| c.set(c.get() + 1));
        if tests::FORCE_DECLINE.with(std::cell::Cell::get) {
            return Err(Declined::State("forced by a test"));
        }
    }
    check_state(rt, base)?;
    let regexp_fast = rt.regexp_fast.image();
    let named = collect_and_name(rt)?;
    let templates = named.templates(rt)?;
    let code = |c: &crate::object::Closure| named.closure(c);
    let layout = |l: &crate::bytecode::EnvLayout| named.layout(l);
    let heap = rt.heap.export_image(&crate::heap::Names {
        code: &code,
        layout: &layout,
    })?;
    // What each closure's path leads to here (the same function a copy's load must find).
    let marks = heap
        .closure_codes()
        .iter()
        .map(|path| {
            let (script, rest) = path.split_first()?;
            let found = closure_at(named.tops.get(*script as usize)?, rest, &mut Decoded::new())?;
            Some(Mark::of(found.named()))
        })
        .collect::<Option<Box<[Mark]>>>()
        .ok_or(Declined::Cell("code outside the scripts"))?;
    let scripts = named.scripts;
    let state = State {
        shapes: rt.shapes.clone(),
        intrinsics: (*rt.intrinsics).clone(),
        global_lex: rt.global_lex.clone(),
        global_lex_version: rt.global_lex_version,
        global_lex_counter: rt.global_lex_counter,
        lazy_builtins: rt.lazy_builtins.clone(),
        lazy_accessors: rt.lazy_accessors.clone(),
        closure_shapes: rt.closure_shapes,
        typeof_atoms: rt.typeof_atoms,
        atom_cells: rt.atoms.cell_table().to_vec(),
        own_atoms: rt.atoms.own_image(),
        regexp_fast,
    };
    // The bytes the image holds go to the scripts' caches too: later runtimes (copies among
    // them) load the same, with every body compiled so far.
    for c in &rt.cached_code {
        let at = c
            .code
            .as_ref()
            .and_then(|code| named.tops.iter().position(|t| Rc::ptr_eq(t, code)));
        if let Some((source, bytes)) = at.and_then(|i| scripts.get(i)) {
            c.cache.store_blob(source, Arc::clone(bytes));
        }
    }
    Ok(RealmImage {
        base: Arc::clone(base),
        heap,
        scripts: scripts.into_boxed_slice(),
        templates: templates.into_boxed_slice(),
        marks,
        state: Mutex::new(state),
        kept: Mutex::new(Vec::new()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::RuntimeOptions;
    use std::cell::Cell;

    thread_local! {
        /// Captures attempted on this thread.
        pub(super) static CAPTURES: Cell<usize> = const { Cell::new(0) };
        /// Makes every capture on this thread decline.
        pub(super) static FORCE_DECLINE: Cell<bool> = const { Cell::new(false) };
        /// Closures a copy on this thread checked against what their decoded bodies need.
        pub(super) static NEEDS_CHECKED: Cell<usize> = const { Cell::new(0) };
        /// Makes every such check on this thread fail (as damaged bytes would).
        pub(super) static FAIL_NEEDS: Cell<bool> = const { Cell::new(false) };
    }

    /// A script code cache keeping the last offer.
    #[derive(Default)]
    struct Cache(std::cell::RefCell<Option<Kept>>);

    /// The kept bytes and source.
    type Kept = (Arc<[u8]>, Arc<str>);

    impl crate::runtime::ModuleCodeCache for Cache {
        fn lookup(&self, _: &str) -> Option<Arc<[u8]>> {
            self.0.borrow().as_ref().map(|(b, _)| Arc::clone(b))
        }
        fn lookup_shared(&self, _: &str) -> Option<(Arc<[u8]>, Arc<str>)> {
            self.0.borrow().clone()
        }
        fn store(&self, source: &str, bytes: Vec<u8>) {
            self.store_blob(&Arc::from(source), bytes.into());
        }
        fn store_blob(&self, source: &Arc<str>, bytes: Arc<[u8]>) {
            *self.0.borrow_mut() = Some((bytes, Arc::clone(source)));
        }
    }

    #[test]
    fn copies_refuse_paths_that_lead_to_other_functions() {
        const SRC: &str = "var f = function (a, b) { return a + b; };
            var g = async function () { return 1; }; void 0;";
        let cache = Rc::new(Cache::default());
        let runtime = |base: Option<&Arc<AtomBase>>| {
            let mut rt = Runtime::new(RuntimeOptions {
                atom_base: base.cloned(),
                realm_image: false,
                ..RuntimeOptions::default()
            });
            rt.set_script_code_cache(Some(
                Rc::clone(&cache) as Rc<dyn crate::runtime::ModuleCodeCache>
            ));
            rt
        };
        let mut first = runtime(None);
        run(&mut first, SRC);
        let base = Arc::new(first.freeze_atoms());
        drop(first);
        let mut captured = runtime(Some(&base));
        run(&mut captured, SRC);
        let mut image = capture(&mut captured, &base).expect("captured");
        assert_eq!(image.marks.len(), 2);
        let options = || RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            ..RuntimeOptions::default()
        };
        let mut copy = copied(options(), &image, None).ok().expect("a copy");
        assert_eq!(run(&mut copy, "f(1, 2) + typeof g"), "3function");
        // Bytes whose tree has another function at a closure's path (as damaged or foreign
        // bytes could): no copy.
        image.marks[0].span.0 += 1;
        assert!(copied(options(), &image, None).is_err());
        image.marks[0].span.0 -= 1;
        image.marks[1].flags[0] = !image.marks[1].flags[0];
        assert!(copied(options(), &image, None).is_err());
    }

    #[test]
    fn copies_check_closures_whose_bodies_a_path_decoded() {
        // `b` shares `a`'s function, whose body ran (and holds `leaf`'s closure): a copy
        // reaches `leaf` through that body, decoding it, so `b`'s first call finds it
        // compiled and the copy checks `b`'s environment up front.
        const SRC: &str = "var mk = function () { let k = 10;
            return function inner(n) { return function leaf() { return n + k; }; }; };
            var a = mk(), b = mk(); var leaf = a(1);
            var list = []; for (let i = 0; i < 100; i++) list.push(i); void 0;";
        let cache = Rc::new(Cache::default());
        let runtime = |base: Option<&Arc<AtomBase>>| {
            let mut rt = Runtime::new(RuntimeOptions {
                atom_base: base.cloned(),
                realm_image: false,
                ..RuntimeOptions::default()
            });
            rt.set_script_code_cache(Some(
                Rc::clone(&cache) as Rc<dyn crate::runtime::ModuleCodeCache>
            ));
            rt
        };
        let mut first = runtime(None);
        assert_eq!(run(&mut first, SRC), "undefined");
        let base = Arc::new(first.freeze_atoms());
        drop(first);
        let mut captured = runtime(Some(&base));
        run(&mut captured, SRC);
        captured.collect_garbage();
        // The image's copies of element buffers (and a copy's) are no heap's growth: the
        // collected heaps count them already.
        let pending = crate::heap::external::pending();
        let image = captured.capture_realm_image().expect("captured");
        assert_eq!(crate::heap::external::pending(), pending);
        let options = || RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            ..RuntimeOptions::default()
        };
        let before = NEEDS_CHECKED.with(Cell::get);
        let mut copy = Runtime::from_realm_image(options(), &image).expect("a copy");
        assert!(NEEDS_CHECKED.with(Cell::get) > before);
        assert_eq!(crate::heap::external::pending(), pending);
        assert_eq!(
            run(&mut copy, "leaf() + b(2)() + a(3)() + list.length"),
            "136"
        );
        // A check that fails (damaged bytes would) makes no copy: the explicit API says so
        // instead of handing back a realm without the scripts' definitions, and a copy on
        // the runtime's own path builds its realm.
        FAIL_NEEDS.with(|f| f.set(true));
        let none = Runtime::from_realm_image(options(), &image);
        let mut built = super::copy(options(), &image);
        FAIL_NEEDS.with(|f| f.set(false));
        assert!(none.is_none());
        assert_eq!(
            run(&mut built, "typeof leaf + typeof Math"),
            "undefinedobject"
        );
    }

    #[test]
    fn copies_share_their_scripts_code() {
        const SRC: &str = "var mk = function () { let k = 10;
            return function inner(n) { return function leaf() { return n + k; }; }; };
            var a = mk(); var leaf = a(1); void 0;";
        let cache = Rc::new(Cache::default());
        let runtime = |base: Option<&Arc<AtomBase>>| {
            let mut rt = Runtime::new(RuntimeOptions {
                atom_base: base.cloned(),
                realm_image: false,
                ..RuntimeOptions::default()
            });
            rt.set_script_code_cache(Some(
                Rc::clone(&cache) as Rc<dyn crate::runtime::ModuleCodeCache>
            ));
            rt
        };
        let mut first = runtime(None);
        run(&mut first, SRC);
        let base = Arc::new(first.freeze_atoms());
        drop(first);
        let mut captured = runtime(Some(&base));
        run(&mut captured, SRC);
        let image = captured.capture_realm_image().expect("captured");
        drop(captured);
        let options = || RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            ..RuntimeOptions::default()
        };
        let shared = |rt: &Runtime| rt.image_code[0].shared();
        let mut one = Runtime::from_realm_image(options(), &image).expect("a copy");
        let mut two = Runtime::from_realm_image(options(), &image).expect("a copy");
        // One tree, each copy with its own instances of it.
        assert!(Arc::ptr_eq(&shared(&one), &shared(&two)));
        assert!(!Rc::ptr_eq(&one.image_code[0], &two.image_code[0]));
        assert_eq!(run(&mut one, "leaf() + a(2)()"), "23");
        assert_eq!(run(&mut two, "a(5)() + leaf()"), "26");
        // The image keeps the code for the next copy once every copy closed.
        let code = shared(&one);
        drop((one, two));
        let mut later = Runtime::from_realm_image(options(), &image).expect("a copy");
        assert!(Arc::ptr_eq(&code, &shared(&later)));
        assert_eq!(run(&mut later, "leaf()"), "11");
    }

    #[test]
    fn a_declined_capture_is_remembered_for_its_base() {
        let base = Arc::new(Runtime::new(RuntimeOptions::default()).freeze_atoms());
        let on_base = || RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            ..RuntimeOptions::default()
        };
        FORCE_DECLINE.with(|f| f.set(true));
        let start = CAPTURES.with(Cell::get);
        let mut first = Runtime::new(on_base());
        FORCE_DECLINE.with(|f| f.set(false));
        assert_eq!(
            CAPTURES.with(Cell::get),
            start + 1,
            "the first runtime offers"
        );
        assert!(process_image(&base).is_none());
        // Later runtimes on the base build their realm without trying again.
        let mut later: Vec<Runtime> = (0..3).map(|_| Runtime::new(on_base())).collect();
        assert_eq!(CAPTURES.with(Cell::get), start + 1, "no retry");
        assert!(process_image(&base).is_none());
        assert!(declined(&base));
        assert_eq!(run(&mut first, "[1, 2].map((x) => x + 1).join()"), "2,3");
        assert_eq!(
            run(&mut later[2], "typeof Intl + Math.max(1, 2)"),
            "object2"
        );
        // A base that is gone frees its entry (the weak handle here keeps its address from
        // being reused until then).
        let weak = Arc::downgrade(&base);
        drop((first, later, base));
        assert_eq!(weak.strong_count(), 0);
        let other = Arc::new(Runtime::new(RuntimeOptions::default()).freeze_atoms());
        assert!(!declined(&other));
        assert!(
            !DECLINED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|b| b.ptr_eq(&weak))
        );
    }

    #[test]
    fn an_image_nothing_can_look_up_makes_room() {
        let base = Arc::new(Runtime::new(RuntimeOptions::default()).freeze_atoms());
        drop(Runtime::new(RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            ..RuntimeOptions::default()
        }));
        let weak = Arc::downgrade(&base);
        drop(base);
        // The next offer drops the image (only it held the base).
        let other = Arc::new(Runtime::new(RuntimeOptions::default()).freeze_atoms());
        let _rt = Runtime::new(RuntimeOptions {
            atom_base: Some(Arc::clone(&other)),
            ..RuntimeOptions::default()
        });
        assert_eq!(weak.strong_count(), 0);
    }

    /// A frozen base, the runtime that captured the image on it, the image, and a runtime
    /// copied from it. (Tests running at once may hold more bases than the process keeps
    /// images for: the image is then this one's own.)
    fn runtimes() -> (Arc<AtomBase>, Runtime, Runtime, Arc<RealmImage>) {
        let base = Arc::new(Runtime::new(RuntimeOptions::default()).freeze_atoms());
        let on_base = || RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            ..RuntimeOptions::default()
        };
        let mut built = Runtime::new(on_base());
        let image = process_image(&base).unwrap_or_else(|| {
            Arc::new(capture(&mut built, &base).expect("a bare realm is captured"))
        });
        let copied = copy(on_base(), &image);
        (base, built, copied, image)
    }

    fn run(rt: &mut Runtime, src: &str) -> String {
        match rt.eval_script(src, "t.js") {
            Ok(v) => rt.display_value(&v),
            Err(e) => format!("<error {}>", e.error_name()),
        }
    }

    // A block, so it runs again in the same realm.
    const PROGRAM: &str = r#"{
        const out = [];
        out.push(Object.getOwnPropertyNames(globalThis).length, typeof Intl, [3, 1, 2].sort().join());
        out.push(JSON.stringify({ a: [1, { b: "c" }] }), Math.max(1, 5, 3), "abc".toUpperCase());
        const m = new Map([[1, "x"]]); m.set(2, "y"); out.push([...m.keys()].join(), new Set("aab").size);
        out.push(/(\d+)-(\d+)/.exec("12-34")[2], String(Symbol.iterator), 10n ** 20n);
        class A { #x = 1; get x() { return this.#x; } } out.push(new A().x, Reflect.ownKeys(A.prototype).length);
        out.push(Object.getOwnPropertyDescriptor(Array.prototype, "map").writable, Array.prototype.map.name);
        let p; Promise.resolve(7).then((v) => { p = v; });
        out.push(new Date(0).toISOString(), typeof globalThis.eval, [1, 2, 3].at(-1));
        out.join("|");
    }"#;

    #[test]
    fn copied_realms_behave_as_built_ones() {
        let (_base, mut built, mut copied, _image) = runtimes();
        let expected = run(&mut built, PROGRAM);
        assert!(!expected.starts_with("<error"), "{expected}");
        assert_eq!(run(&mut copied, PROGRAM), expected);
        // Collections (minor and major) keep the copied cells and everything they reach.
        for _ in 0..3 {
            copied.collect_garbage();
            assert_eq!(run(&mut copied, PROGRAM), expected);
        }
        // Writes to copied cells are the copy's own.
        assert_eq!(
            run(
                &mut copied,
                "Array.prototype.extra = 1; Math.PI2 = 6; [].extra + Math.PI2"
            ),
            "7"
        );
        assert_eq!(
            run(
                &mut built,
                "[].extra === undefined && Math.PI2 === undefined"
            ),
            "true"
        );
    }

    #[test]
    fn finalizers_a_capture_makes_due_stay_with_the_runtime() {
        let base = Arc::new(Runtime::new(RuntimeOptions::default()).freeze_atoms());
        let options = |realm_image| RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            realm_image,
            ..RuntimeOptions::default()
        };
        let mut rt = Runtime::new(options(false));
        run(
            &mut rt,
            "var log = []; var r = new FinalizationRegistry(Array.prototype.push.bind(log));
             r.register({}, 1); r.register({}, 2); 0",
        );
        // The capture's collection makes both cleanups due: it declines, and the runtime
        // runs them.
        assert_eq!(
            capture(&mut rt, &base).err(),
            Some(Declined::State("finalizers due"))
        );
        rt.run_jobs().expect("jobs");
        assert_eq!(run(&mut rt, "log.join()"), "1,2");
        // Nothing due now: the realm is captured, and copies see what ran.
        let image = capture(&mut rt, &base).expect("captured");
        let mut copied = copy(options(true), &image);
        copied.collect_garbage();
        copied.run_jobs().expect("jobs");
        assert_eq!(run(&mut copied, "log.join()"), "1,2");
    }

    #[test]
    fn copies_collect_as_often_as_the_realm_they_copy() {
        let base = Arc::new(Runtime::new(RuntimeOptions::default()).freeze_atoms());
        let mut rt = Runtime::new(RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            realm_image: false,
            ..RuntimeOptions::default()
        });
        // Young generations that mostly survive scale it up.
        run(
            &mut rt,
            "globalThis.kept = []; for (let i = 0; i < 200000; i++) kept.push({ i, s: 'x' + i }); 0",
        );
        let image = capture(&mut rt, &base).expect("captured");
        assert!(rt.heap.young_scale() > 1, "{}", rt.heap.young_scale());
        let copied = copy(
            RuntimeOptions {
                atom_base: Some(base),
                ..RuntimeOptions::default()
            },
            &image,
        );
        assert_eq!(copied.heap.young_scale(), rt.heap.young_scale());
        assert_eq!(copied.heap.gc_threshold, rt.heap.gc_threshold);
    }

    #[test]
    fn copied_prototypes_are_never_freed() {
        let (_base, _built, mut copied, _image) = runtimes();
        // Image cells that were prototypes, and one first made a prototype in the copy
        // (`Math`), through cached reads and collections of both kinds.
        let src = "{ const o = Object.create(Math); let s = 0;
            for (let i = 0; i < 50; i++) { s += o.PI > 3 ? 1 : 0; s += [i].map((x) => x).length; }
            s; }";
        let math = copied
            .eval_script("Math", "t.js")
            .ok()
            .and_then(|v| v.as_cell())
            .expect("Math");
        assert_eq!(copied.heap.immortal_and_listed(math), (true, false));
        let epoch = copied.shapes.epoch();
        for _ in 0..3 {
            assert_eq!(run(&mut copied, src), "100");
            copied.collect_garbage();
        }
        assert_eq!(copied.heap.immortal_and_listed(math), (true, true));
        // No collection freed a prototype, so none started a new epoch.
        assert_eq!(copied.shapes.epoch(), epoch);
    }

    #[test]
    fn copied_realms_dump_as_built_ones() {
        const DUMP: &str = include_str!("../../tests/realm_dump.js");
        let (_base, mut built, mut copied, _image) = runtimes();
        let mut own = Runtime::new(RuntimeOptions::default());
        let expected = run(&mut own, DUMP);
        assert!(expected.lines().count() > 1000, "{expected}");
        assert_eq!(run(&mut built, DUMP), expected);
        assert_eq!(run(&mut copied, DUMP), expected);
    }

    #[test]
    fn copied_realms_count_what_realm_objects_hold() {
        let (base, _built, mut copied, image) = runtimes();
        let options = |realm_image: bool| RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            max_heap_bytes: Some(16 << 20),
            realm_image,
            ..RuntimeOptions::default()
        };
        // Live bytes after a major collection count the copied cells as a built realm's.
        copied.collect_garbage();
        let mut built = Runtime::new(options(false));
        built.collect_garbage();
        assert!(
            copied.heap.bytes * 2 > built.heap.bytes,
            "{} / {}",
            copied.heap.bytes,
            built.heap.bytes
        );
        // Growing a realm object (the global object's properties) hits the heap bound in a
        // copy as in a built realm.
        let grow = "for (let i = 0; i < 3e6; i++) globalThis['p' + i] = i; 'grew'";
        let mut copy = super::copy(options(true), &image);
        let in_copy = run(&mut copy, grow);
        assert_eq!(in_copy, run(&mut built, grow));
        assert!(in_copy.starts_with("<error"), "{in_copy}");
    }

    #[test]
    fn a_failed_restore_leaks_instead_of_freeing() {
        let (base, mut built, _copied, image) = runtimes();
        crate::heap::FAIL_MID_RESTORE.with(|f| f.set(true));
        let failed = std::panic::catch_unwind(|| {
            copy(
                RuntimeOptions {
                    atom_base: Some(Arc::clone(&base)),
                    ..RuntimeOptions::default()
                },
                &image,
            )
        });
        crate::heap::FAIL_MID_RESTORE.with(|f| f.set(false));
        assert!(failed.is_err());
        // Nothing the image or the built runtime owns was freed by the failed copy.
        assert_eq!(run(&mut built, "Object.keys({ a: 1, b: 2 }).join()"), "a,b");
        let mut again = copy(
            RuntimeOptions {
                atom_base: Some(base),
                ..RuntimeOptions::default()
            },
            &image,
        );
        assert_eq!(run(&mut again, "[1, 2].map((x) => x * 2).join()"), "2,4");
    }
}
