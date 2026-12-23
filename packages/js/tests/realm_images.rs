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
/// with fields and accessors, arrays, prototype chains, a frozen API object.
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
  const api = Object.freeze({ next, make, tags, Base, Derived, history: () => log.slice() });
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
  out.join("|");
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
        copy.collect_garbage();
        assert_eq!(
            run(
                &mut copy,
                "platform.history().length + '|' + platform.tags.length"
            ),
            "4|4"
        );
    }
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
    // Not on the image's base: no copy.
    assert!(Runtime::from_realm_image(RuntimeOptions::default(), &image).is_none());
}

#[test]
fn capture_declines_what_it_does_not_copy() {
    let cache = Rc::new(Cache::default());
    let src = "var m = new Map([[1, 2]]);";
    let mut first = runtime(&cache, None);
    run(&mut first, src);
    let base = Arc::new(first.freeze_atoms());
    drop(first);
    let mut later = runtime(&cache, Some(&base));
    run(&mut later, src);
    assert!(later.capture_realm_image().is_err());
    // Nothing changed for the runtime that declined.
    assert_eq!(run(&mut later, "m.get(1)"), "2");
    // Code from `eval` is not in any script's tree.
    let mut evaluated = runtime(&cache, Some(&base));
    run(
        &mut evaluated,
        "var f = eval('(function () { return 1; })');",
    );
    assert!(evaluated.capture_realm_image().is_err());
}
