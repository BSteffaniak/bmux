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
