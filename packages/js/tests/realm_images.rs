//! Realm images captured after scripts ran (`Runtime::capture_realm_image`): copies behave
//! as the realm they were captured from, and as a realm that ran the scripts itself.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use bmux_js::{ModuleCodeCache, Runtime, RuntimeOptions};

/// A process's script code cache (every runtime sees the bytes the last offered).
#[derive(Default)]
struct Cache(RefCell<BTreeMap<String, Kept>>);

/// A cached script's bytes and source.
type Kept = (Arc<[u8]>, Arc<str>);

impl ModuleCodeCache for Cache {
    fn lookup(&self, source: &str) -> Option<Arc<[u8]>> {
        self.0.borrow().get(source).map(|(b, _)| Arc::clone(b))
    }
    fn lookup_shared(&self, source: &str) -> Option<(Arc<[u8]>, Arc<str>)> {
        self.0.borrow().get(source).cloned()
    }
    fn store(&self, source: &str, bytes: Vec<u8>) {
        self.store_blob(&Arc::from(source), bytes.into());
    }
    fn store_blob(&self, source: &Arc<str>, bytes: Arc<[u8]>) {
        self.0
            .borrow_mut()
            .insert(source.to_string(), (bytes, Arc::clone(source)));
    }
}

/// Definitions a platform would run in every document: closures over shared state, classes
/// with fields and accessors, arrays, prototype chains, a frozen API object, collections, a
/// bound function, promises (one pending with a reaction), a regular expression and a tagged
/// template site.
const DEFINITIONS: &str = r#"
var platform = (function (G) {
  "use strict";
  let counter = 0;
  const log = [];
  const tags = ["div", "span", "p"];
  class Base { constructor(n) { this.n = n; } get twice() { return this.n * 2; } describe() { return "base " + this.n; } }
  class Derived extends Base { #secret = 7; extra = "x"; describe() { return "derived " + super.describe() + " " + this.#secret; } }
  function next() { counter += 1; log.push(counter); return counter; }
  function make(tag) { return { tag, id: next(), children: [] }; }
  const registry = new Map([["a", 1], [tags, 2]]);
  const seen = new Set(["x", 3]);
  const bound = function (a, b, c) { return a + b + c + this.k; }.bind({ k: 1 }, 10, 20);
  let settled = "no";
  let resolveIt;
  const pending = new Promise((r) => { resolveIt = r; });
  pending.then((v) => { settled = v; });
  const resolved = Promise.resolve(5);
  const word = /([a-z]+)-(\d+)/gi;
  const site = (s, ...v) => s;
  function t() { return site`q${0}r`; }
  const firstTemplate = t();
  const notes = new WeakMap([[tags, "tags"]]);
  const marked = new WeakSet([Base]);
  const ref = new WeakRef(tags);
  let cleaned = 0;
  const finals = new FinalizationRegistry((n) => { cleaned += n; });
  finals.register(Base, 100);
  const api = Object.freeze({
    next, make, tags, Base, Derived, history: () => log.slice(),
    registry, seen, bound, resolveIt: (v) => resolveIt(v), settled: () => settled, resolved,
    word, t, firstTemplate, notes, marked, ref, finals, cleaned: () => cleaned,
  });
  G.platform = api;
  G.helper = (x) => api.make(tags[x % tags.length]);
  return api;
})(globalThis);
"#;

/// What a document's scripts do with the platform.
const PROBE: &str = r#"{
  const out = [];
  out.push(platform.next(), platform.next(), helper(4).tag, platform.history().join());
  const d = new platform.Derived(3);
  out.push(d.describe(), d.twice, d.extra, d instanceof platform.Base, Object.isFrozen(platform));
  platform.tags.push("a");
  out.push(platform.tags.join(), typeof platform.make, platform.make("b").children.length);
  out.push(platform.registry.get("a"), platform.registry.get(platform.tags), platform.seen.has(3), [...platform.seen].join());
  platform.registry.set("b", 2); platform.seen.delete("x");
  out.push(platform.registry.size, platform.seen.size, platform.bound(3));
  out.push(platform.word.exec("Abc-12")[2], platform.word.lastIndex, "x-1 yy-22".replace(platform.word, "$2"));
  out.push(platform.t() === platform.firstTemplate, platform.firstTemplate.raw.join("_"), Object.isFrozen(platform.firstTemplate));
  out.push(platform.notes.get(platform.tags), platform.marked.has(platform.Base), platform.marked.has(platform.Derived));
  out.push(platform.ref.deref() === platform.tags, platform.cleaned());
  platform.resolveIt("done");
  out.join("|");
}"#;

/// Weak collections of the definitions with keys made later: a value lives while its key
/// does (ephemerons through a map that is an image cell), and dead keys go.
const WEAK: &str = r#"{
  for (let i = 0; i < 2000; i++) platform.notes.set({}, { i });
  for (let i = 0; i < 10; i++) platform.finals.register({}, 1);
  globalThis.kept = {};
  platform.notes.set(kept, { v: 7 });
  platform.marked.add(kept);
}"#;

fn run(rt: &mut Runtime, src: &str) -> String {
    match rt.eval_script(src, "t.js") {
        Ok(v) => rt.display_value(&v),
        Err(e) => format!("<error {}>", e.error_name()),
    }
}

/// A runtime with the shared cache.
fn runtime(cache: &Rc<Cache>, base: Option<&Arc<bmux_js::atoms::AtomBase>>) -> Runtime {
    let mut rt = Runtime::new(RuntimeOptions {
        atom_base: base.cloned(),
        ..RuntimeOptions::default()
    });
    rt.set_script_code_cache(Some(Rc::clone(cache) as Rc<dyn ModuleCodeCache>));
    rt
}

#[test]
fn copies_of_a_realm_after_its_scripts_behave_as_it_does() {
    let cache = Rc::new(Cache::default());
    // The first document compiles the definitions (and offers what it compiled); its atom
    // table becomes the process's base.
    let mut first = runtime(&cache, None);
    assert!(!run(&mut first, DEFINITIONS).starts_with("<error"));
    let expected = run(&mut first, PROBE);
    assert!(!expected.starts_with("<error"), "{expected}");
    let base = Arc::new(first.freeze_atoms());
    drop(first);
    // A later document runs them from the cache and is captured after.
    let mut captured = runtime(&cache, Some(&base));
    run(&mut captured, DEFINITIONS);
    let image = captured.capture_realm_image().expect("captured");
    assert_eq!(run(&mut captured, PROBE), expected);
    // Copies start where the captured realm was, each with its own state.
    for _ in 0..3 {
        let options = RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            ..RuntimeOptions::default()
        };
        let mut copy = Runtime::from_realm_image(options, &image).expect("on the image's base");
        assert_eq!(run(&mut copy, PROBE), expected);
        // The pending promise's reaction runs once the probe resolved it.
        copy.run_jobs().expect("jobs");
        assert_eq!(run(&mut copy, "platform.settled()"), "done");
        copy.collect_garbage();
        assert_eq!(
            run(
                &mut copy,
                "platform.history().length + '|' + platform.tags.length"
            ),
            "4|4"
        );
        let live_cells = |rt: &mut Runtime| {
            rt.collect_garbage();
            rt.heap_stats().0
        };
        let before = live_cells(&mut copy);
        run(&mut copy, WEAK);
        // The 2000 dead keys' entries went (their keys and values with them).
        let after = live_cells(&mut copy);
        assert!(after < before + 100, "{before} -> {after}");
        // The live key's value survived (cells freed by mistake would be reused here).
        run(
            &mut copy,
            "for (let i = 0; i < 20000; i++) globalThis['x' + (i % 64)] = { v: 9, i };",
        );
        assert_eq!(
            run(
                &mut copy,
                "platform.notes.get(kept).v + '|' + platform.marked.has(kept) + '|' + platform.notes.get(platform.tags)"
            ),
            "7|true|tags"
        );
        // The registry finalized the copy's own dead targets (not the image's).
        copy.run_jobs().expect("jobs");
        assert_eq!(run(&mut copy, "platform.cleaned()"), "10");
    }
    // A copy is captured as any realm: copies of that image start where it was.
    let on_base = || RuntimeOptions {
        atom_base: Some(Arc::clone(&base)),
        ..RuntimeOptions::default()
    };
    let mut copy = Runtime::from_realm_image(on_base(), &image).unwrap();
    assert_eq!(run(&mut copy, "platform.next()"), "1");
    let again = copy.capture_realm_image().expect("a copy is captured");
    let mut second = Runtime::from_realm_image(on_base(), &again).unwrap();
    assert_eq!(
        run(&mut second, "platform.next() + '|' + platform.history()"),
        "2|1,2"
    );
    assert_eq!(run(&mut copy, "platform.next()"), "2");
    // A copy collecting every few bytes keeps everything it reaches.
    let mut stressed = Runtime::from_realm_image(
        RuntimeOptions {
            atom_base: Some(Arc::clone(&base)),
            ..RuntimeOptions::default()
        },
        &image,
    )
    .unwrap();
    stressed.set_gc_interval(Some(4096));
    assert_eq!(run(&mut stressed, PROBE), expected);
    run(&mut stressed, WEAK);
    assert_eq!(run(&mut stressed, "platform.notes.get(kept).v"), "7");
    // Not on the image's base: no copy.
    assert!(Runtime::from_realm_image(RuntimeOptions::default(), &image).is_none());
}

#[test]
fn capture_declines_what_it_does_not_copy() {
    let cache = Rc::new(Cache::default());
    // A suspended generator (twice) and a buffer: the census names them all.
    let src = "var m = new Map([[1, 2]]); var w = new Uint8Array([3]);
        function* gen() { yield 1; yield 2; } var g = gen(), h = gen(); g.next(); h.next();";
    let mut first = runtime(&cache, None);
    run(&mut first, src);
    let base = Arc::new(first.freeze_atoms());
    drop(first);
    let mut later = runtime(&cache, Some(&base));
    run(&mut later, src);
    let declines = later.realm_image_declines();
    assert_eq!(declines.get("generator"), Some(&2), "{declines:?}");
    // The typed array and its buffer.
    assert_eq!(declines.get("buffer"), Some(&2), "{declines:?}");
    assert!(later.capture_realm_image().is_err());
    // Nothing changed for the runtime that declined.
    assert_eq!(run(&mut later, "m.get(1) + g.next().value + w[0]"), "7");
    // Code from `eval` is not in any script's tree.
    let mut evaluated = runtime(&cache, Some(&base));
    run(
        &mut evaluated,
        "var f = eval('(function () { return 1; })');",
    );
    let declines = evaluated.realm_image_declines();
    assert_eq!(
        declines.get("code outside the scripts"),
        Some(&1),
        "{declines:?}"
    );
    assert!(evaluated.capture_realm_image().is_err());
    // A realm of only what images copy has nothing to decline.
    let mut plain = runtime(&cache, Some(&base));
    run(&mut plain, "var p = Promise.resolve(1), s = new Set([1]);");
    assert!(plain.realm_image_declines().is_empty());
}

#[test]
fn bodies_compiled_from_source_are_captured() {
    // The first runtime stays alive, so the cache keeps the bytes it wrote when it compiled
    // the definitions (their top level only): the captured runtime compiles the bodies the
    // definitions run from source. The capture writes its scripts' bytes again, with them.
    let cache = Rc::new(Cache::default());
    let mut first = runtime(&cache, None);
    run(&mut first, DEFINITIONS);
    let expected = run(&mut first, PROBE);
    let base = Arc::new(first.freeze_atoms());
    let mut captured = runtime(&cache, Some(&base));
    run(&mut captured, DEFINITIONS);
    let loaded = cache.lookup_shared(DEFINITIONS).unwrap().0;
    let image = captured.capture_realm_image().expect("captured");
    // The cache now holds the bytes the image does.
    assert!(!Arc::ptr_eq(
        &cache.lookup_shared(DEFINITIONS).unwrap().0,
        &loaded
    ));
    let options = RuntimeOptions {
        atom_base: Some(Arc::clone(&base)),
        ..RuntimeOptions::default()
    };
    let mut copy = Runtime::from_realm_image_with_cache(
        options,
        &image,
        Rc::clone(&cache) as Rc<dyn ModuleCodeCache>,
    )
    .expect("a copy");
    assert_eq!(run(&mut copy, PROBE), expected);
    drop(first);
}

thread_local! {
    /// Functions compiled from source on this thread (`bmux_js::probe`).
    static LAZY_COMPILES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn count_lazy_compiles(phase: bmux_js::probe::Phase, start: bool) {
    if start && phase == bmux_js::probe::Phase::LazyCompile {
        LAZY_COMPILES.with(|c| c.set(c.get() + 1));
    }
}

#[test]
fn copies_with_the_cache_load_what_documents_compiled_since() {
    bmux_js::probe::install(count_lazy_compiles);
    let compiles = || LAZY_COMPILES.with(std::cell::Cell::get);
    let cache = Rc::new(Cache::default());
    // The cache's bytes hold what the definitions ran, not what the probe calls.
    let mut first = runtime(&cache, None);
    run(&mut first, DEFINITIONS);
    let base = Arc::new(first.freeze_atoms());
    drop(first);
    let mut captured = runtime(&cache, Some(&base));
    run(&mut captured, DEFINITIONS);
    let image = captured.capture_realm_image().expect("captured");
    let expected = run(&mut captured, PROBE);
    let options = || RuntimeOptions {
        atom_base: Some(Arc::clone(&base)),
        ..RuntimeOptions::default()
    };
    let copy = |cache: &Rc<Cache>| {
        Runtime::from_realm_image_with_cache(
            options(),
            &image,
            Rc::clone(cache) as Rc<dyn ModuleCodeCache>,
        )
        .expect("a copy")
    };
    // The first copy compiles what the probe calls, and offers it when it drops.
    let before = compiles();
    let mut one = copy(&cache);
    assert_eq!(run(&mut one, PROBE), expected);
    let compiled = compiles() - before;
    assert!(compiled > 0);
    let offered = cache.lookup_shared(DEFINITIONS).unwrap().0;
    drop(one);
    assert!(!Arc::ptr_eq(
        &cache.lookup_shared(DEFINITIONS).unwrap().0,
        &offered
    ));
    // The next copy loads those bytes: nothing to compile again.
    let before = compiles();
    let mut two = copy(&cache);
    assert_eq!(run(&mut two, PROBE), expected);
    assert_eq!(compiles() - before, 0);
    // A copy from the image's own bytes compiles them again.
    let before = compiles();
    let mut own = Runtime::from_realm_image(options(), &image).unwrap();
    assert_eq!(run(&mut own, PROBE), expected);
    assert_eq!(compiles() - before, compiled);
}
