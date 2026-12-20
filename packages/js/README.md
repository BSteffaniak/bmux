# bmux_js

An owned ECMAScript engine for BMUX, written from the ECMA-262 specification with no
third-party engine crates. It is being built to replace QuickJS behind `bmux_html`'s
`ScriptEngine` seam (Track C of the owned-engine plan). It is not wired into `bmux_html` yet.

## Architecture

| Stage | Module | Notes |
| --- | --- | --- |
| Lexer | `lexer` | Full ES2024 lexical grammar; Unicode identifiers from generated tables; numeric separators, BigInt, legacy octal; template raw/cooked values; regular expression goal chosen by the parser. |
| Parser | `parser`, `ast` | Recursive descent with precedence climbing and a cover grammar for arrow parameters and destructuring; scripts and modules; early errors and strict mode. |
| Compiler | `compiler` | AST to register bytecode. Capture analysis puts bindings that closures (or `eval` / `with`) can see into heap environments and everything else into registers. TDZ checks are elided where a binding is provably initialized. |
| VM | `runtime::interp` | Register machine with an explicit frame stack (JS-to-JS calls do not recurse on the Rust stack), exception tables with `finally` routing, generators and async functions as suspended frames, a microtask job queue, inline caches keyed on hidden-class shapes. |
| Heap | `heap`, `object`, `shape` | Precise mark-sweep arena with explicit roots; collection only at interpreter safe points so native code may hold handles; ephemeron handling for `WeakMap`. Objects use shared shapes (hidden classes) and switch to dictionary mode after deletes or many properties; dense / sparse element storage. |
| Strings | `string` | Immutable UTF-16 with lazy rope concatenation (flattened on first read; iterative flatten and drop). |
| Builtins | `builtins` | Object, Function, Array, String, Number, Boolean, Symbol, BigInt (owned arbitrary precision), Error types, Math, JSON, Map / Set / WeakMap / WeakSet, Promise (all combinators), iterators, generators, Reflect, Proxy, Date (injectable clock and time zone offset), RegExp, `eval`, URI functions, `ArrayBuffer` (resizable, `transfer`), `SharedArrayBuffer` (growable, single-threaded), the eleven typed arrays as integer-indexed exotic objects, `DataView`, `Atomics`. |
| RegExp | `regexp` | Owned backtracking matcher following the spec's continuation semantics: flags `dgimsuyv`, named groups, lookbehind, back references, Unicode property escapes (general categories, scripts, script extensions, binary properties), `v`-mode set operations and `\q{}` strings, Annex B syntax in non-Unicode mode. |
| Modules | `runtime::module` | Host loader callback, linking with cycles, live bindings, namespace objects, `import.meta`, dynamic `import()`, top-level await (the host job queue is drained while a module body is pending). |

## Embedding API

```rust
use bmux_js::{Runtime, RuntimeOptions, Value};

let mut rt = Runtime::new(RuntimeOptions {
    max_steps: Some(50_000_000),          // interrupt counter (instructions)
    max_heap_bytes: Some(64 << 20),       // approximate heap limit
    clock: Some(Box::new(|| 0.0)),        // Date.now()
    ..RuntimeOptions::default()
});
let g = rt.global_object();
rt.define_function(g, "add", 2, |rt, _this, args| {
    let a = rt.to_number(&args[0])?;
    let b = rt.to_number(&args[1])?;
    Ok(Value::Number(a + b))
});
let v = rt.eval_script("add(1, 2)", "main.js")?;
rt.run_jobs()?;                            // drain promise jobs
```

`Runtime::call_function`, `construct`, `get` / `set` / `define_own_property`, `persist` (keep a
value alive across calls), `set_module_loader` + `eval_module`, `enqueue_callback` (host jobs),
`interrupt_handle` and `collect_garbage` cover what a `JsRuntime` trait for `bmux_web_api` needs.
Values returned to the host stay rooted until the next top-level entry point; use `persist` for
longer-lived references.

## Unicode data

`src/unicode/tables.rs` is generated from Unicode Character Database 17.0.0 by
`tools/generate_unicode.rs`. The raw files are not vendored; `tools/ucd-SHA256SUMS` pins
their digests. To regenerate:

```sh
mkdir ucd && cd ucd
for f in extracted/DerivedGeneralCategory.txt Scripts.txt ScriptExtensions.txt \
         PropertyValueAliases.txt PropertyAliases.txt PropList.txt CaseFolding.txt \
         UnicodeData.txt SpecialCasing.txt DerivedCoreProperties.txt emoji/emoji-data.txt; do
  curl -sfO "https://www.unicode.org/Public/17.0.0/ucd/$f"
done
sha256sum -c ../packages/js/tools/ucd-SHA256SUMS
cd .. && BMUX_JS_UCD_DIR=$PWD/ucd cargo test -p bmux_js --test generate_unicode -- --ignored
```

## test262

`tests/test262.bundle.gz` holds a curated subset of [test262](https://github.com/tc39/test262)
(BSD license in `tests/test262-LICENSE`) at commit `3bdf15a6e251c469fea90cc613486b84272785a7`:
the harness, `test/language`, and the built-ins directories listed in
`tools/bundle_test262.rs`. Tests that need features beyond ES2024 (or host hooks such as
`$262.createRealm`) are dropped by feature, and procedurally generated tests are sampled one in
four by sorted path (in groups, so adding directories later never reshuffles the existing
sample). Shared-memory tests that need other agents are left out. The bundle is one
gzip-compressed length-prefixed archive (27 763 files, 3.7 MB) so the repository stays small. To rebuild it:

```sh
git clone https://github.com/tc39/test262 /tmp/test262
git -C /tmp/test262 checkout 3bdf15a6e251c469fea90cc613486b84272785a7
BMUX_JS_TEST262_DIR=/tmp/test262 cargo test -p bmux_js --release --test bundle_test262 -- --ignored
```

The runner handles `includes`, `flags` (`onlyStrict`, `noStrict`, `raw`, `module`, `async`)
and `negative` metadata, and fails when a test listed in the committed baseline stops
passing. `--update-baseline` rewrites the baseline and summary from a full run. A plain
`cargo test` runs a deterministic 1-in-16 sample against the baseline; pass `--all` (or set
`BMUX_JS_TEST262_ALL=1`) for the full suite, ideally with `--release` (about 8 minutes).

## Conformance

Full run of the vendored subset (release build, `--all`), 27 436 tests after excluding
post-ES2024 features. Strict and sloppy modes must both pass where a test allows both.

```text
built-ins/Array                                 2973 / 2979     99.8%
built-ins/ArrayBuffer                            192 / 192     100.0%
built-ins/Atomics                                222 / 222     100.0%
built-ins/BigInt                                  76 / 76      100.0%
built-ins/Boolean                                 50 / 50      100.0%
built-ins/DataView                               503 / 503     100.0%
built-ins/Date                                   591 / 603      98.0%
built-ins/Error                                   45 / 45      100.0%
built-ins/Function                               473 / 496      95.4%
built-ins/JSON                                   142 / 143      99.3%
built-ins/Map                                    172 / 173      99.4%
built-ins/Math                                   312 / 312     100.0%
built-ins/NativeErrors                            88 / 88      100.0%
built-ins/Number                                 338 / 339      99.7%
built-ins/Object                                3407 / 3410     99.9%
built-ins/Promise                                631 / 631     100.0%
built-ins/Proxy                                  274 / 274     100.0%
built-ins/Reflect                                153 / 153     100.0%
built-ins/RegExp                                1633 / 1706     95.7%
built-ins/Set                                    196 / 197      99.5%
built-ins/SharedArrayBuffer                      104 / 104     100.0%
built-ins/String                                1205 / 1233     97.7%
built-ins/Symbol                                  77 / 77      100.0%
built-ins/TypedArray                            1445 / 1445    100.0%
built-ins/TypedArrayConstructors                 712 / 714      99.7%
built-ins/WeakMap                                101 / 101     100.0%
built-ins/WeakSet                                 84 / 84      100.0%
language/arguments-object                        134 / 136      98.5%
language/asi                                     102 / 102     100.0%
language/block-scope                              74 / 74      100.0%
language/comments                                 52 / 52      100.0%
language/computed-property-names                  48 / 48      100.0%
language/destructuring                            18 / 19       94.7%
language/directive-prologue                       62 / 62      100.0%
language/eval-code                               160 / 202      79.2%
language/export                                    3 / 3       100.0%
language/expressions                            4724 / 4869     97.0%
language/function-code                           217 / 217     100.0%
language/future-reserved-words                    55 / 55      100.0%
language/global-code                              39 / 39      100.0%
language/identifier-resolution                    13 / 14       92.9%
language/identifiers                             268 / 268     100.0%
language/import                                    4 / 4       100.0%
language/keywords                                 25 / 25      100.0%
language/line-terminators                         41 / 41      100.0%
language/literals                                449 / 453      99.1%
language/module-code                             396 / 427      92.7%
language/punctuators                              11 / 11      100.0%
language/reserved-words                           27 / 27      100.0%
language/rest-parameters                          21 / 21      100.0%
language/source-text                               1 / 1       100.0%
language/statementList                            20 / 20      100.0%
language/statements                             3701 / 3737     99.0%
language/types                                   111 / 111     100.0%
language/white-space                              48 / 48      100.0%
TOTAL                                          27023 / 27436    98.5%
```

Known gaps (failing categories):

- Typed arrays: the two `TypedArrayConstructors` failures need `$262.createRealm`.
  `Float16Array` is not implemented (its tests are excluded). Shared memory is
  single-threaded: `Atomics.wait` returns `"timed-out"` for finite timeouts (and throws for an
  unbounded wait, which could never be woken), `Atomics.notify` wakes no one, and tests that
  start other agents (`$262.agent`) are not vendored.
- RegExp: `v`-mode properties of strings (`\p{RGI_Emoji}` and friends), case-insensitive
  class string disjunctions, and `Changes_When_NFKC_Casefolded` (normalization data is not
  bundled). `String.prototype.normalize` returns its input unchanged.
- `eval`: declaring `arguments` from parameter-expression `eval`, and source strings with lone
  surrogates (source text is handled as UTF-8, so lone surrogates become U+FFFD).
- A few destructuring evaluation-order and iterator-closing corner cases, some
  `Function.prototype.toString` forms, Date parsing edge cases, and module cycle /
  top-level-await ordering cases.
- Atoms (interned property names) and hidden-class shapes are never freed; dictionary mode
  keeps hash-map-like objects from growing the shape tree.

## Performance smoke benchmark

`cargo test -p bmux_js --release --test perf_smoke -- --ignored --nocapture` (one run on the
development machine, release build, wall time including compilation of the script):

```text
fib(27)                      81.8 ms
object property loop        201.7 ms
string building              23.5 ms
array push + reduce          96.3 ms
closures + calls            118.3 ms
regexp + json                 9.3 ms
```

Math functions (`sin`, `exp`, `pow`, ...) currently delegate to the Rust standard library
behind `src/math.rs`, so results may differ in the last bit across platforms; an owned
fdlibm-style implementation can replace that module without touching callers.

