//! Code offered while a runtime lives (`Runtime::offer_compiled_code`), and bodies a runtime
//! picks up from later offers of a script it loaded (`ModuleCodeCache::latest`) instead of
//! compiling them from source.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use bmux_js::{ModuleCodeCache, Runtime, RuntimeOptions};

/// A cache of one script that hands out its own copy of the source and answers `latest` by
/// that copy's address.
#[derive(Default)]
struct Cache {
    kept: RefCell<Option<Kept>>,
    stores: Cell<usize>,
    /// Whether it answers `latest` (as `bmux_web_api`'s cache does).
    tracks: bool,
}

/// The kept bytes and the cache's copy of the source.
type Kept = (Arc<[u8]>, Arc<str>);

impl ModuleCodeCache for Cache {
    fn accepts(&self, source: &str) -> bool {
        source == LIBRARY
    }
    fn lookup(&self, source: &str) -> Option<Arc<[u8]>> {
        self.lookup_shared(source).map(|(b, _)| b)
    }
    fn lookup_shared(&self, source: &str) -> Option<(Arc<[u8]>, Arc<str>)> {
        self.kept.borrow().clone().filter(|_| source == LIBRARY)
    }
    fn store(&self, source: &str, bytes: Vec<u8>) {
        self.store_blob(&Arc::from(source), bytes.into());
    }
    fn store_blob(&self, source: &Arc<str>, bytes: Arc<[u8]>) {
        self.stores.set(self.stores.get() + 1);
        let shared = self
            .kept
            .borrow()
            .as_ref()
            .map_or_else(|| Arc::clone(source), |(_, s)| Arc::clone(s));
        *self.kept.borrow_mut() = Some((bytes, shared));
    }
    fn latest(&self, source: &Arc<str>) -> Option<Arc<[u8]>> {
        let kept = self.kept.borrow();
        let (bytes, shared) = kept.as_ref().filter(|_| self.tracks)?;
        Arc::ptr_eq(shared, source).then(|| Arc::clone(bytes))
    }
}

/// A library whose functions compile lazily, each calling one nested in it.
const LIBRARY: &str = "
function a(n) { function inner(x) { return x * 2; } return inner(n) + 1; }
function b(n) { const twice = (x) => x + x; return twice(n) - 1; }
function c(n) { return [n, n + 1].map((x) => x * 3).join(); }
var ready = true;
";

thread_local! {
    /// Functions compiled from source on this thread.
    static COMPILES: Cell<usize> = const { Cell::new(0) };
}

fn count(phase: bmux_js::probe::Phase, start: bool) {
    if start && phase == bmux_js::probe::Phase::LazyCompile {
        COMPILES.with(|c| c.set(c.get() + 1));
    }
}

fn compiles() -> usize {
    COMPILES.with(Cell::get)
}

fn runtime(cache: &Rc<Cache>) -> Runtime {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_script_code_cache(Some(Rc::clone(cache) as Rc<dyn ModuleCodeCache>));
    rt.eval_script(LIBRARY, "lib.js").expect("library");
    rt
}

fn eval(rt: &mut Runtime, src: &str) -> String {
    let v = rt.eval_script(src, "t.js").expect("eval");
    rt.display_value(&v)
}

#[test]
fn live_runtimes_offer_what_they_compiled_and_others_pick_it_up() {
    bmux_js::probe::install(count);
    let cache = Rc::new(Cache {
        tracks: true,
        ..Cache::default()
    });
    // The first runtime compiles the library and writes it (its top level: no bodies).
    let mut first = runtime(&cache);
    // The second loads those bytes and lives on beside it.
    let mut second = runtime(&cache);
    // The first compiles `a` (and `inner`) from source. Below the pacing threshold nothing
    // is offered; at it, the library is written again with their bodies.
    let before = compiles();
    assert_eq!(eval(&mut first, "a(4)"), "9");
    assert_eq!(compiles() - before, 2);
    let stores = cache.stores.get();
    assert!(!first.offer_compiled_code(1 << 20));
    assert_eq!(cache.stores.get(), stores);
    assert!(first.offer_compiled_code(1));
    assert_eq!(cache.stores.get(), stores + 1);
    // Nothing new compiled: offering again, or dropping, writes nothing.
    assert!(!first.offer_compiled_code(1));
    drop(first);
    assert_eq!(cache.stores.get(), stores + 1);
    // The second picks `a` up from the later bytes (its own lack it), `inner` with it.
    let before = compiles();
    assert_eq!(eval(&mut second, "a(5) + a(6)"), "24");
    assert_eq!(compiles() - before, 0);
    // What no one offered compiles from source.
    let before = compiles();
    assert_eq!(eval(&mut second, "b(3) + '|' + c(1)"), "5|3,6");
    assert_eq!(compiles() - before, 4);
    // Collections keep what it picked up.
    second.collect_garbage();
    assert_eq!(eval(&mut second, "a(1)"), "3");
    // It offers what it compiled itself (b, c and theirs) when it drops, as before.
    let stores = cache.stores.get();
    drop(second);
    assert_eq!(cache.stores.get(), stores + 1);
    // A third runtime loads all of it: nothing to compile.
    let mut third = runtime(&cache);
    let before = compiles();
    assert_eq!(
        eval(&mut third, "a(2) + '|' + b(2) + '|' + c(2)"),
        "5|3|6,9"
    );
    assert_eq!(compiles() - before, 0);
}

#[test]
fn without_latest_bytes_a_runtime_compiles() {
    bmux_js::probe::install(count);
    let cache = Rc::new(Cache::default());
    let mut first = runtime(&cache);
    let mut second = runtime(&cache);
    assert_eq!(eval(&mut first, "a(4)"), "9");
    assert!(first.offer_compiled_code(1));
    // The cache does not say what is latest: the second compiles as it always did.
    let before = compiles();
    assert_eq!(eval(&mut second, "a(4)"), "9");
    assert_eq!(compiles() - before, 2);
}
