//! Realm images (track J5): a fresh realm captured once per process and atom base, then
//! copied into later runtimes on that base instead of being built again.
//!
//! The first runtime on a frozen atom base ([`RuntimeOptions::atom_base`]) builds its realm
//! and offers it: after a full collection, its heap ([`crate::heap::HeapImage`]) and the
//! runtime state describing the realm (shapes, intrinsics, global lexical bindings, lazy
//! builtins, the atoms' string cells, the `RegExp` fast-path state) are kept for the
//! process. Later runtimes on the same base copy them in. The image names atoms by id, so it
//! needs the base's ids: a runtime with atoms of its own after building its realm does not
//! offer one. Caches (lookups, `instanceof`, number strings, compiled patterns) start empty
//! in each copy, as they do in a built realm.
//!
//! [`RuntimeOptions::atom_base`]: super::RuntimeOptions::atom_base

use std::sync::{Arc, Mutex, PoisonError};

use super::{GlobalLexTable, Intrinsics, LazyAccessor, LazyBuiltin, Runtime};
use crate::atoms::AtomBase;
use crate::heap::{Declined, HeapImage};
use crate::shape::Shapes;
use crate::value::Atom;

/// A realm as the process keeps it for copying into later runtimes (see the module docs).
pub struct RealmImage {
    /// The atom base the image's atom ids are from.
    base: Arc<AtomBase>,
    heap: HeapImage,
    /// Runtime state, cloned into each copy (behind a lock: shapes keep lookup counters).
    state: Mutex<State>,
}

/// The runtime state describing an image's realm.
struct State {
    shapes: Shapes,
    intrinsics: Intrinsics,
    global_lex: GlobalLexTable,
    global_lex_version: u32,
    global_lex_counter: u32,
    lazy_builtins: Vec<LazyBuiltin>,
    lazy_accessors: Vec<LazyAccessor>,
    closure_shapes: [u32; 2],
    typeof_atoms: [Atom; 8],
    atom_cells: Vec<u32>,
    regexp_fast: crate::builtins::regexp::RegExpFastImage,
}

impl RealmImage {
    /// The image's heap.
    pub const fn heap(&self) -> &HeapImage {
        &self.heap
    }

    /// Gives `rt`, made over a heap copied from this image ([`crate::heap::Heap::from_image`])
    /// on the image's atom base, the realm's runtime state.
    pub fn apply(&self, rt: &mut Runtime) {
        debug_assert!(rt.atoms.base().is_some_and(|b| Arc::ptr_eq(b, &self.base)));
        let s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        rt.shapes = s.shapes.clone();
        rt.intrinsics = s.intrinsics.clone();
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

/// Offers `rt`'s freshly built realm on `base` as the process's image for it, unless the
/// process has one (or keeps as many as it will).
pub fn offer(rt: &mut Runtime, base: &Arc<AtomBase>) {
    let has = |images: &[Arc<RealmImage>]| {
        images.len() >= MAX_IMAGES || images.iter().any(|i| Arc::ptr_eq(&i.base, base))
    };
    if has(&images()) {
        return;
    }
    if let Ok(image) = capture(rt, base) {
        let mut images = images();
        if !has(&images) {
            images.push(Arc::new(image));
        }
    }
}

/// Captures `rt`'s realm (right after it was built); declines, saying why (diagnostics),
/// when it holds anything an image does not copy.
fn capture(rt: &mut Runtime, base: &Arc<AtomBase>) -> Result<RealmImage, Declined> {
    let on_base = rt.atoms.base().is_some_and(|b| Arc::ptr_eq(b, base));
    let quiet = rt.realms.len() == 1
        && rt.realms[0].is_none()
        && rt.frames.is_empty()
        && rt.stack.is_empty()
        && rt.jobs.is_empty()
        && rt.persistent.is_empty()
        && rt.realm_host_data.is_empty()
        && rt.template_cache.is_empty()
        && rt.host_defined.is_empty()
        && rt.cached_code.is_empty();
    if !on_base {
        return Err(Declined::State("not on the base"));
    }
    if rt.atoms.has_own_atoms() {
        return Err(Declined::State("atoms of its own"));
    }
    if !quiet {
        return Err(Declined::State("runtime state"));
    }
    let regexp_fast = rt
        .regexp_fast
        .image()
        .ok_or(Declined::State("compiled patterns"))?;
    // Built and at rest: cells pinned while the realm was made are reachable or garbage now.
    rt.heap.pins.clear();
    rt.collect_garbage();
    rt.heap.finish_sweep();
    let heap = rt.heap.export_image()?;
    let state = State {
        shapes: rt.shapes.clone(),
        intrinsics: rt.intrinsics.clone(),
        global_lex: rt.global_lex.clone(),
        global_lex_version: rt.global_lex_version,
        global_lex_counter: rt.global_lex_counter,
        lazy_builtins: rt.lazy_builtins.clone(),
        lazy_accessors: rt.lazy_accessors.clone(),
        closure_shapes: rt.closure_shapes,
        typeof_atoms: rt.typeof_atoms,
        atom_cells: rt.atoms.cell_table().to_vec(),
        regexp_fast,
    };
    Ok(RealmImage {
        base: Arc::clone(base),
        heap,
        state: Mutex::new(state),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::RuntimeOptions;

    /// A frozen base, the runtime that captured the image on it, and a runtime copied from it.
    fn runtimes() -> (Arc<AtomBase>, Runtime, Runtime) {
        let base = Arc::new(Runtime::new(RuntimeOptions::default()).freeze_atoms());
        let on_base = || RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            ..RuntimeOptions::default()
        };
        let built = Runtime::new(on_base());
        if process_image(&base).is_none() {
            let mut again = Runtime::new(on_base());
            panic!("no image: {:?}", capture(&mut again, &base).err());
        }
        let copied = Runtime::new(on_base());
        (base, built, copied)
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
        let (_base, mut built, mut copied) = runtimes();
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
    fn copied_realms_dump_as_built_ones() {
        const DUMP: &str = include_str!("../../tests/realm_dump.js");
        let (_base, mut built, mut copied) = runtimes();
        let mut own = Runtime::new(RuntimeOptions::default());
        let expected = run(&mut own, DUMP);
        assert!(expected.lines().count() > 1000, "{expected}");
        assert_eq!(run(&mut built, DUMP), expected);
        assert_eq!(run(&mut copied, DUMP), expected);
    }

    #[test]
    fn a_failed_restore_leaks_instead_of_freeing() {
        let (base, mut built, _copied) = runtimes();
        crate::heap::FAIL_MID_RESTORE.with(|f| f.set(true));
        let failed = std::panic::catch_unwind(|| {
            Runtime::new(RuntimeOptions {
                atom_base: Some(Arc::clone(&base)),
                ..RuntimeOptions::default()
            })
        });
        crate::heap::FAIL_MID_RESTORE.with(|f| f.set(false));
        assert!(failed.is_err());
        // Nothing the image or the built runtime owns was freed by the failed copy.
        assert_eq!(run(&mut built, "Object.keys({ a: 1, b: 2 }).join()"), "a,b");
        let mut again = Runtime::new(RuntimeOptions {
            atom_base: Some(base),
            ..RuntimeOptions::default()
        });
        assert_eq!(run(&mut again, "[1, 2].map((x) => x * 2).join()"), "2,4");
    }
}
