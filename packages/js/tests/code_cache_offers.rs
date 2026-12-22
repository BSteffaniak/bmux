//! A runtime offers cached code to its code cache again on drop only when functions in that
//! code were compiled since it was loaded.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use bmux_js::{ModuleCodeCache, Runtime, RuntimeOptions};

#[derive(Default)]
struct Cache {
    entries: RefCell<BTreeMap<String, Arc<[u8]>>>,
    stores: RefCell<Vec<String>>,
}

impl ModuleCodeCache for Cache {
    fn lookup(&self, source: &str) -> Option<Arc<[u8]>> {
        self.entries.borrow().get(source).cloned()
    }

    fn store(&self, source: &str, bytes: Vec<u8>) {
        self.stores.borrow_mut().push(source.to_string());
        self.entries
            .borrow_mut()
            .insert(source.to_string(), bytes.into());
    }
}

const LIBRARY: &str = "function lib() { return 'lib'; } function unused() { return 0; }";
const PAGE: &str = "function page() { return 'page'; } page();";

fn run(cache: &Rc<Cache>, call_lib: bool) {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_script_code_cache(Some(Rc::clone(cache) as Rc<dyn ModuleCodeCache>));
    rt.eval_script(LIBRARY, "lib.js").unwrap();
    rt.eval_script(PAGE, "page.js").unwrap();
    if call_lib {
        rt.eval_script("lib()", "call.js").unwrap();
    }
}

#[test]
fn only_code_with_new_compiled_functions_is_offered_again() {
    let cache = Rc::new(Cache::default());
    // First runtime: both scripts are compiled and stored; the page's function then compiles
    // lazily, so its code is offered again on drop. The library's functions never ran.
    run(&cache, false);
    let stores = cache.stores.borrow().clone();
    assert_eq!(
        stores.iter().filter(|s| s.as_str() == LIBRARY).count(),
        1,
        "{stores:?}"
    );
    assert!(
        stores.iter().filter(|s| s.as_str() == PAGE).count() >= 2,
        "{stores:?}"
    );
    // Second runtime: both load from the cache. The page's function compiles again (it was
    // stored compiled, so it may not), and nothing in the library does: the library is not
    // serialized again.
    cache.stores.borrow_mut().clear();
    run(&cache, false);
    assert!(
        !cache.stores.borrow().iter().any(|s| s == LIBRARY),
        "{:?}",
        cache.stores.borrow()
    );
    // Third: calling into the library compiles `lib`, so the library is offered again.
    cache.stores.borrow_mut().clear();
    run(&cache, true);
    assert!(
        cache.stores.borrow().iter().any(|s| s == LIBRARY),
        "{:?}",
        cache.stores.borrow()
    );
}

const APP: &str = "function lib() { return 'lib:' + inner(); function inner() { return 1; } } \
    function lib2() { return 'lib2:' + (new (class { constructor() { this.v = 2; } })()).v; } \
    function other() { return 'other'; }";

fn run_app(cache: &Rc<Cache>, script: &str) -> String {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_script_code_cache(Some(Rc::clone(cache) as Rc<dyn ModuleCodeCache>));
    rt.eval_script(APP, "app.js").unwrap();
    let v = rt.eval_script(script, "call.js").unwrap();
    rt.display_value(&v)
}

#[test]
fn functions_loaded_from_the_cache_decode_on_their_first_call() {
    let cache = Rc::new(Cache::default());
    // Compiles `lib` (and `inner`) and `lib2`: the cache then holds their bodies.
    assert_eq!(run_app(&cache, "lib() + ',' + lib2()"), "lib:1,lib2:2");
    // `lib`'s body is decoded on its call; `other` compiles from source, so the code is
    // written again, with `lib2` (never called here) decoded to be written.
    assert_eq!(run_app(&cache, "lib() + ',' + other()"), "lib:1,other");
    // Every body survives being written again.
    assert_eq!(
        run_app(&cache, "lib2() + ',' + lib() + ',' + other()"),
        "lib2:2,lib:1,other"
    );
    // Function properties read before any call come from the placeholder's header.
    assert_eq!(
        run_app(
            &cache,
            "[lib.name, lib.length, String(lib2).length > 10, typeof other].join()"
        ),
        "lib,0,true,function"
    );
}
