//! Runtimes that load the same shared code-cache bytes with the same atom ids for their names
//! run one tree of decoded code (J5 shared code trees): bodies decode once per process, each
//! runtime keeps its own inline caches, and a string constant's remembered atom is never read
//! back by a runtime that did not store it.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use bmux_js::{ModuleCodeCache, Runtime, RuntimeOptions, Value};

/// The bytes every runtime's cache hands out (one buffer, as a process-wide cache keeps it).
#[derive(Default)]
struct Store(Mutex<Option<Kept>>);

/// Bytes and the source they are of.
type Kept = (Arc<[u8]>, Arc<str>);

/// A runtime's handle on the store.
struct Cache(Arc<Store>);

impl ModuleCodeCache for Cache {
    fn accepts(&self, source: &str) -> bool {
        source == SCRIPT
    }

    fn lookup(&self, source: &str) -> Option<Arc<[u8]>> {
        self.lookup_shared(source).map(|(bytes, _)| bytes)
    }

    fn lookup_shared(&self, source: &str) -> Option<(Arc<[u8]>, Arc<str>)> {
        (source == SCRIPT)
            .then(|| self.0.0.lock().unwrap().clone())
            .flatten()
    }

    fn store(&self, source: &str, bytes: Vec<u8>) {
        self.store_blob(&Arc::from(source), bytes.into());
    }

    fn store_blob(&self, source: &Arc<str>, bytes: Arc<[u8]>) {
        if **source == *SCRIPT {
            *self.0.0.lock().unwrap() = Some((bytes, Arc::clone(source)));
        }
    }
}

/// `pick` returns string constants as values (interned as atoms when first used, in each
/// runtime: they are longer than the compiler's atom strings).
const SCRIPT: &str = "function pick(n) { return n % 2 ? \
    'a string constant longer than any atom string: odd' : \
    'a string constant longer than any atom string: even'; } \
    function make(k) { return function inner(x) { return x.k + k; }; } \
    var made = make(1);";

fn runtime(store: &Arc<Store>) -> Runtime {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_script_code_cache(Some(
        Rc::new(Cache(Arc::clone(store))) as Rc<dyn ModuleCodeCache>
    ));
    rt.eval_script(SCRIPT, "shared.js").unwrap();
    rt
}

fn truthy(rt: &mut Runtime, src: &str) -> bool {
    matches!(rt.eval_script(src, "check.js"), Ok(Value::Bool(true)))
}

/// Bytes with the script's functions compiled: a first runtime compiles and runs them, and
/// offers its code when it drops.
fn store() -> Arc<Store> {
    let store = Arc::new(Store::default());
    let mut first = runtime(&store);
    assert!(truthy(
        &mut first,
        "pick(1) === 'a string constant longer than any atom string: odd' && made({ k: 2 }) === 3"
    ));
    drop(first);
    assert!(store.0.lock().unwrap().is_some());
    store
}

#[test]
fn runtimes_with_the_same_atoms_share_code_and_never_read_each_others_atoms() {
    let store = store();
    let before = bmux_js::code_cache::shared_tree_loads();
    // Two fresh runtimes intern the bytes' names in the same order: the same ids, one tree.
    let mut a = runtime(&store);
    let mut b = runtime(&store);
    assert!(bmux_js::code_cache::shared_tree_loads() > before);
    for i in 0..50 {
        // Each runtime interns texts of its own between calls, so the next atom ids mean
        // different texts in the two: a string constant's atom one of them remembered must be
        // a miss for the other.
        assert!(truthy(
            &mut a,
            &format!(
                "var o = {{}}; o['a-{i}'] = 1; pick({i}) === 'a string constant longer than any atom string: ' + ['even', 'odd'][{i} % 2]"
            )
        ));
        assert!(truthy(
            &mut b,
            &format!(
                "var p = {{}}; p['b-{i}-x'] = 1; p['b-{i}-y'] = 2; pick({}) === 'a string constant longer than any atom string: ' + ['even', 'odd'][{} % 2]",
                i + 1,
                i + 1
            )
        ));
        // Inline caches are each runtime's own: different shapes at the same site.
        assert!(truthy(&mut a, &format!("made({{ k: {i} }}) === {i} + 1")));
        assert!(truthy(
            &mut b,
            &format!("made({{ z: 0, k: {i} }}) === {i} + 1")
        ));
    }
}

#[test]
fn runtimes_on_threads_share_code() {
    let store = store();
    // A first load's tree, alive while the threads load theirs: each runs it (its bodies
    // decoded by whichever thread calls them first).
    let first = runtime(&store);
    let before = bmux_js::code_cache::shared_tree_loads();
    std::thread::scope(|scope| {
        for t in 0..4 {
            let store = Arc::clone(&store);
            scope.spawn(move || {
                let mut rt = runtime(&store);
                for i in 0..200 {
                    assert!(truthy(
                        &mut rt,
                        &format!(
                            "var q = {{}}; q['t{t}-{i}'] = 1; \
                             pick({i}) === 'a string constant longer than any atom string: ' + ['even', 'odd'][{i} % 2] && \
                             made({{ k: {i} }}) === {i} + 1"
                        )
                    ));
                }
            });
        }
    });
    assert!(bmux_js::code_cache::shared_tree_loads() >= before + 4);
    drop(first);
}
