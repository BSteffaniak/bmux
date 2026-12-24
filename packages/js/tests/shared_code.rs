//! Runtimes that load the same shared code-cache bytes with the same atom ids for their names
//! run one tree of decoded code (J5 shared code trees): bodies decode once per process, each
//! runtime keeps its own inline caches, and a string constant's remembered atom is never read
//! back by a runtime that did not store it.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use bmux_js::code_cache::{KeptCode, shared_tree_loads};
use bmux_js::{ModuleCodeCache, Runtime, RuntimeOptions, Value};

/// The bytes every runtime's cache hands out (one buffer, as a process-wide cache keeps it),
/// and, when it keeps code, the tree a load of them made.
struct Store {
    source: Arc<str>,
    bytes: Mutex<Option<Kept>>,
    keeps: bool,
    code: Mutex<Option<KeptCode>>,
}

impl Store {
    fn new(source: &str, keeps: bool) -> Arc<Self> {
        Arc::new(Self {
            source: source.into(),
            bytes: Mutex::default(),
            keeps,
            code: Mutex::default(),
        })
    }

    /// The bytes the kept code takes now.
    fn kept_bytes(&self) -> usize {
        self.code
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, KeptCode::bytes)
    }

    /// The kept tree's top level.
    fn kept_top(&self) -> std::sync::Weak<bmux_js::bytecode::Code> {
        self.code
            .lock()
            .unwrap()
            .as_ref()
            .and_then(KeptCode::code)
            .map_or_else(std::sync::Weak::new, Arc::downgrade)
    }
}

/// Bytes and the source they are of.
type Kept = (Arc<[u8]>, Arc<str>);

/// A runtime's handle on the store.
struct Cache(Arc<Store>);

impl ModuleCodeCache for Cache {
    fn accepts(&self, source: &str) -> bool {
        *source == *self.0.source
    }

    fn lookup(&self, source: &str) -> Option<Arc<[u8]>> {
        self.lookup_shared(source).map(|(bytes, _)| bytes)
    }

    fn lookup_shared(&self, source: &str) -> Option<(Arc<[u8]>, Arc<str>)> {
        (*source == *self.0.source)
            .then(|| self.0.bytes.lock().unwrap().clone())
            .flatten()
    }

    fn keep_code(&self, _: &Arc<str>, _: &Arc<[u8]>, code: KeptCode) {
        assert!(code.code().is_some() && code.bytes() > 0);
        if self.0.keeps {
            *self.0.code.lock().unwrap() = Some(code);
        }
    }

    fn store(&self, source: &str, bytes: Vec<u8>) {
        self.store_blob(&Arc::from(source), bytes.into());
    }

    fn store_blob(&self, source: &Arc<str>, bytes: Arc<[u8]>) {
        if **source == *self.0.source {
            *self.0.bytes.lock().unwrap() = Some((bytes, Arc::clone(source)));
            // What was kept goes with the bytes it was made from.
            *self.0.code.lock().unwrap() = None;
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
    rt.eval_script(&store.source, "shared.js").unwrap();
    rt
}

fn truthy(rt: &mut Runtime, src: &str) -> bool {
    matches!(rt.eval_script(src, "check.js"), Ok(Value::Bool(true)))
}

/// Bytes with the script's functions compiled: a first runtime compiles and runs them, and
/// offers its code when it drops.
fn store(keeps: bool) -> Arc<Store> {
    let store = Store::new(SCRIPT, keeps);
    let mut first = runtime(&store);
    assert!(truthy(
        &mut first,
        "pick(1) === 'a string constant longer than any atom string: odd' && made({ k: 2 }) === 3"
    ));
    drop(first);
    assert!(store.bytes.lock().unwrap().is_some());
    store
}

/// The tests read the process-wide count of shared loads: one at a time.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn a_kept_tree_serves_runtimes_after_every_runtime_that_ran_it_closed() {
    let _serial = serial();
    let kept = store(true);
    // Each runtime loads the bytes after the last one closed: the kept tree serves it.
    let mut first = runtime(&kept);
    let (tree, loaded) = (kept.kept_top(), kept.kept_bytes());
    assert!(tree.upgrade().is_some());
    assert!(truthy(&mut first, "made({ k: 1 }) === 2"));
    // A body was decoded: the tree grew.
    let grown = kept.kept_bytes();
    assert!(grown > loaded, "{grown} after {loaded}");
    drop(first);
    for i in 0..3 {
        let before = shared_tree_loads();
        let mut next = runtime(&kept);
        assert_eq!(shared_tree_loads(), before + 1);
        assert!(kept.kept_top().ptr_eq(&tree));
        assert!(truthy(
            &mut next,
            &format!("made({{ k: {i} }}) === {i} + 1")
        ));
        // Nothing decoded twice.
        assert_eq!(kept.kept_bytes(), grown);
    }
    // Other bytes for the source: the old tree is freed with the old ones.
    let source = Arc::clone(&kept.source);
    let bytes: Arc<[u8]> = Arc::from(&*kept.bytes.lock().unwrap().as_ref().unwrap().0);
    Cache(Arc::clone(&kept)).store_blob(&source, bytes);
    assert!(tree.upgrade().is_none());
    // Without a keeper the tree goes with the last runtime that ran it.
    let unkept = store(false);
    drop(runtime(&unkept));
    let before = shared_tree_loads();
    drop(runtime(&unkept));
    assert_eq!(shared_tree_loads(), before);
}

#[test]
fn a_kept_tree_of_other_atoms_does_not_keep_later_loads_from_sharing() {
    let _serial = serial();
    let store = store(true);
    // Names of its own first: the script's names get other ids than in every other runtime.
    let shifted = || {
        let mut rt = Runtime::new(RuntimeOptions::default());
        rt.eval_script("var shifts_every_later_name = 1", "own.js")
            .unwrap();
        rt.set_script_code_cache(Some(
            Rc::new(Cache(Arc::clone(&store))) as Rc<dyn ModuleCodeCache>
        ));
        rt.eval_script(&store.source, "shared.js").unwrap();
        rt
    };
    let odd = shifted();
    let odd_tree = store.kept_top();
    let before = shared_tree_loads();
    // The first of the others decodes a tree, which the cache keeps instead.
    let first = runtime(&store);
    assert_eq!(shared_tree_loads(), before);
    assert!(!store.kept_top().ptr_eq(&odd_tree));
    drop(first);
    drop(runtime(&store));
    assert_eq!(shared_tree_loads(), before + 1);
    // The odd one's tree still serves its like while it lives, then it is gone.
    drop(shifted());
    assert_eq!(shared_tree_loads(), before + 2);
    drop((odd, runtime(&store)));
    assert!(odd_tree.upgrade().is_none());
}

/// More string constants than a runtime remembers the atoms of when another runtime running
/// the same code took the strings' words (so entries share places and replace each other).
const CONSTANTS: usize = 400;

#[test]
fn runtimes_on_threads_read_their_own_atoms_of_string_constants() {
    use std::fmt::Write as _;
    let _serial = serial();
    let mut source = String::from("function pick(i) { switch (i) {");
    for i in 0..CONSTANTS {
        let _ = write!(
            source,
            " case {i}: return 'a string constant longer than any atom string: {i}';"
        );
    }
    source.push_str(" } }");
    // Every constant, as a value (its atom's string cell), twice in a row for some.
    let check = format!(
        "var bad = 0; \
         for (let i = 0; i < {CONSTANTS}; i++) \
           for (let n = 0; n <= i % 2; n++) \
             if (pick(i) !== 'a string constant longer than any atom string: ' + i) bad++; \
         bad === 0"
    );
    let store = Store::new(&source, true);
    assert!(truthy(&mut runtime(&store), &check));
    // One tree, held here, run by both.
    let _first = runtime(&store);
    let before = shared_tree_loads();
    let turns = std::sync::Barrier::new(2);
    // (Asserted once the threads are done: one that stopped would leave the other waiting.)
    let wrong = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for t in 0..2 {
            let (store, check, turns, wrong) = (&store, &check, &turns, &wrong);
            scope.spawn(move || {
                let mut rt = runtime(store);
                let mut run = |round: u32, js: &str| {
                    if !truthy(&mut rt, js) {
                        wrong.lock().unwrap().push((t, round));
                    }
                };
                for round in 0..20 {
                    // Texts of its own, more in one than the other, so the constants' atoms
                    // differ between the two and each one's ids mean other texts there.
                    run(
                        round,
                        &format!(
                            "var o = {{}}; \
                             for (let i = 0; i <= {t} * 7; i++) o['own-{t}-{round}-' + i] = i; \
                             true"
                        ),
                    );
                    if round < 10 {
                        // One after the other: each finds the words as the other left them.
                        for turn in 0..2 {
                            turns.wait();
                            if turn == t {
                                run(round, check);
                            }
                        }
                    } else {
                        // Both at once.
                        turns.wait();
                        run(round, check);
                    }
                }
            });
        }
    });
    assert_eq!(*wrong.lock().unwrap(), [], "(thread, round)");
    assert_eq!(shared_tree_loads(), before + 2);
}

#[test]
fn runtimes_with_the_same_atoms_share_code_and_never_read_each_others_atoms() {
    let _serial = serial();
    let store = store(false);
    let before = shared_tree_loads();
    // Two fresh runtimes intern the bytes' names in the same order: the same ids, one tree.
    let mut a = runtime(&store);
    let mut b = runtime(&store);
    assert_eq!(shared_tree_loads(), before + 1);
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
    let _serial = serial();
    let store = store(false);
    // A first load's tree, alive while the threads load theirs: each runs it (its bodies
    // decoded by whichever thread calls them first).
    let first = runtime(&store);
    let before = shared_tree_loads();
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
    assert!(shared_tree_loads() >= before + 4);
    drop(first);
}
