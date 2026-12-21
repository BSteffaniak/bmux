# bmux_js

An owned ECMAScript engine for BMUX, written from the ECMA-262 specification with no
third-party engine crates. It is being built to replace QuickJS behind `bmux_html`'s
`ScriptEngine` seam (Track C of the owned-engine plan). `bmux_web_api` implements its
`JsEngine` on it and `bmux_html`'s `bmux_js` feature runs page scripts on it; QuickJS stays the
default until the switch gate below passes.

## Architecture

| Stage | Module | Notes |
| --- | --- | --- |
| Lexer | `lexer` | Full ES2024 lexical grammar; Unicode identifiers from generated tables; numeric separators, BigInt, legacy octal; template raw/cooked values; regular expression goal chosen by the parser. |
| Parser | `parser`, `ast` | Recursive descent with precedence climbing and a cover grammar for arrow parameters and destructuring; scripts and modules; early errors and strict mode. |
| Compiler | `compiler` | AST to register bytecode. Capture analysis puts bindings that closures (or `eval` / `with`) can see into heap environments and everything else into registers. TDZ checks are elided where a binding is provably initialized. |
| VM | `runtime::interp` | Register machine with an explicit frame stack (JS-to-JS calls do not recurse on the Rust stack), exception tables with `finally` routing, generators and async functions as suspended frames, a microtask job queue, inline caches keyed on hidden-class shapes. |
| Heap | `heap`, `object`, `shape` | Precise mark-sweep arena with explicit roots; collection only at interpreter safe points so native code may hold handles; ephemeron handling for `WeakMap`. Objects use shared shapes (hidden classes) and switch to dictionary mode after deletes or many properties; dense / sparse element storage. |
| Strings | `string` | Immutable UTF-16 with lazy rope concatenation (flattened on first read; iterative flatten and drop). |
| Builtins | `builtins` | Object, Function, Array, String, Number, Boolean, Symbol, BigInt (owned arbitrary precision), Error types, Math, JSON, Map / Set / WeakMap / WeakSet, Promise (all combinators), iterators, generators, Reflect, Proxy, Date (injectable clock and time zone offset), RegExp, `eval`, URI functions, `ArrayBuffer` (resizable, `transfer`), `SharedArrayBuffer` (growable, single-threaded), the eleven typed arrays as integer-indexed exotic objects, `DataView`, `Atomics`, `WeakRef` and `FinalizationRegistry` (weakly traced; cleanup callbacks run as jobs after a collection). |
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

`Runtime::call_function`, `construct`, `get` / `set` / `define_own_property`, `persist`,
`set_module_loader` + `eval_module`, `enqueue_callback` (host jobs) and `collect_garbage` are
the basic host surface. The `host` module adds what an embedding layer such as
`bmux_web_api`'s `BmuxJsEngine` needs: a `RootTable` whose `Rooted` handles keep values alive
while Rust holds them (closures, host data structures), host constructors that see
`new.target`, property definition from flags, promise capabilities and states, typed array
bytes, a turn deadline (`set_deadline` / `deadline_handle`), and `set_gc_interval` for GC
stress runs. Values returned to the host otherwise stay rooted only until the next top-level
entry point.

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
`BMUX_JS_TEST262_ALL=1`) for the full suite, ideally with `--release` (about 8 minutes). `BMUX_JS_GC_STRESS=16384` collects after every
16 KiB allocated, which turns a missing GC root into a failing test (the full suite passes
under it).

## Conformance

Full run of the vendored subset (release build, `--all`), 27 436 tests after excluding
post-ES2024 features. The tables are Unicode 18.0.0 while the vendored test262 commit generates
its RegExp property escape tests from Unicode 17 data (upstream has no Unicode 18 tests yet), so
89 of those fail on code points newly assigned in 18.0 (for example U+0558, U+208F) and are
not in the baseline. Strict and sloppy modes must both pass where a test allows both.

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
built-ins/Map                                    173 / 173     100.0%
built-ins/Math                                   312 / 312     100.0%
built-ins/NativeErrors                            88 / 88      100.0%
built-ins/Number                                 338 / 339      99.7%
built-ins/Object                                3409 / 3410    100.0%
built-ins/Promise                                631 / 631     100.0%
built-ins/Proxy                                  274 / 274     100.0%
built-ins/Reflect                                153 / 153     100.0%
built-ins/RegExp                                1606 / 1706     94.1%
built-ins/Set                                    197 / 197     100.0%
built-ins/SharedArrayBuffer                      104 / 104     100.0%
built-ins/String                                1231 / 1233     99.8%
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
language/eval-code                               195 / 202      96.5%
language/export                                    3 / 3       100.0%
language/expressions                            4824 / 4869     99.1%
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
language/statements                             3704 / 3737     99.1%
language/types                                   111 / 111     100.0%
language/white-space                              48 / 48      100.0%
TOTAL                                          27164 / 27436    99.0%
```

Known gaps (failing categories):

- Typed arrays: the two `TypedArrayConstructors` failures need `$262.createRealm`.
  `Float16Array` is not implemented (its tests are excluded). Shared memory is
  single-threaded: `Atomics.wait` returns `"timed-out"` for finite timeouts (and throws for an
  unbounded wait, which could never be woken), `Atomics.notify` wakes no one, and tests that
  start other agents (`$262.agent`) are not vendored.
- RegExp: case-insensitive class string disjunctions and simple case folding inside
  `v`-mode property escapes (two tests), the `\A` / `\z` buffer-boundary syntax, and the
  Unicode 17 versus 18 property escape skew described above.
- `eval`: arrow functions whose parameter-list `eval` declares `arguments`, deleting a
  function that sloppy `eval` declared in a function, and source strings with lone surrogates
  (source text is handled as UTF-8, so lone surrogates become U+FFFD).
- A few destructuring evaluation-order and iterator-closing corner cases, some
  `Function.prototype.toString` forms, Date parsing edge cases, and module cycle /
  top-level-await ordering cases.
- Symbols are never freed (`Symbol()` in a loop grows the atom table), and freed atoms and
  shapes keep a small tombstone because ids are never reused.

## Memory: names and shapes

String atoms first interned from runtime strings (computed member keys, `JSON.parse` keys,
`Object.defineProperty` with a built key) are collectable: every fourth collection frees those
that no live object has as a key, together with hidden-class shapes that no live object (or
descendant shape) uses. Atoms used by compiled code, the host and symbols are pinned. Freed ids
are never handed out again, so an inline cache that still names a freed shape just misses and a
stale atom id can never come to mean a different string. `Runtime::name_counts` reports the live
counts.

## Code cache

`code_cache` serializes compiled scripts and modules (with their static module records) to
bytes any runtime can load without parsing or compiling: names travel as a string table that is
interned on load, instruction encodings come from the macro that defines `Instr`, inline caches
start empty, and bytes from another format version (`VERSION`) are rejected.
`Runtime::eval_script_keeping_bytes` / `eval_script_bytes` and the `ModuleCodeCache` hook expose
it; `bmux_web_api`'s `BmuxJsEngine` keeps a process-wide LRU (sources of 16 KiB and more, 192 MiB
at most) shared in shape with its QuickJS bytecode cache.

## Switch gate status

Measured on the development machine (32 cores shared with other jobs, so absolute times vary by
tens of percent between runs; compare the ratios within one table).

**test262** on the same vendored bundle and harness rules (`cargo test --release -p
bmux_web_api --features quickjs --test test262_quickjs -- --all` for QuickJS):

```text
QuickJS (rquickjs 0.15)        27 250 / 27 436   99.3%
bmux_js before this work       27 027 / 27 436   98.5%
bmux_js now                    27 164 / 27 436   99.0%  (27 253 counting the 89 Unicode 17 tests)
```

**JavaScript workloads** (`cargo test --release -p bmux_web_api --features quickjs,bmux_js --test
bench_engines -- --bench`; best of three runs, each workload in a fresh process; peak is the
growth of the peak resident set). Before:

| workload | QuickJS ms | bmux_js ms | ratio | QuickJS peak KiB | bmux_js peak KiB | heap ratio |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| richards | 218.3 | 833.2 | 3.82x | 1708 | 2912 | 1.70x |
| deltablue | 183.8 | 565.8 | 3.08x | 1760 | 15048 | 8.55x |
| crypto | 416.7 | 3750.3 | 9.00x | 2100 | 16044 | 7.64x |
| raytrace | 339.9 | 1050.3 | 3.09x | 1676 | 16176 | 9.65x |
| navier-stokes | 763.5 | 4697.9 | 6.15x | 2780 | 3740 | 1.35x |
| splay | 760.6 | 2024.5 | 2.66x | 39936 | 235364 | 5.89x |
| regexp | 105.5 | 356.4 | 3.38x | 2528 | 27980 | 11.07x |
| json | 145.4 | 171.8 | 1.18x | 14508 | 34732 | 2.39x |
| string-ops | 53.0 | 202.8 | 3.83x | 3212 | 18184 | 5.66x |
| closures | 60.5 | 335.3 | 5.54x | 2812 | 8292 | 2.95x |
| property-access | 89.6 | 391.6 | 4.37x | 5856 | 10832 | 1.85x |
| arrays | 177.9 | 6745.0 | 37.92x | 8524 | 11728 | 1.38x |
| compile-react-dom | 12.5 | 43.5 | 3.49x | 3476 | 15008 | 4.32x |
| compile-vue | 17.2 | 49.3 | 2.86x | 4152 | 20240 | 4.87x |
| compile-mermaid | 591.8 | 991.0 | 1.67x | 66824 | 333508 | 4.99x |
| geometric mean | | | 4.04x | | | 3.98x |

After:

| workload | QuickJS ms | bmux_js ms | ratio | QuickJS peak KiB | bmux_js peak KiB | heap ratio |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| startup | 0.0 | 0.0 | 1.00x | 1324 | 2376 | 1.79x |
| richards | 307.1 | 807.0 | 2.63x | 1640 | 3244 | 1.98x |
| deltablue | 230.7 | 510.3 | 2.21x | 1756 | 11552 | 6.58x |
| crypto | 584.7 | 2149.7 | 3.68x | 2096 | 14732 | 7.03x |
| raytrace | 467.1 | 966.4 | 2.07x | 1712 | 10664 | 6.23x |
| navier-stokes | 998.9 | 3659.8 | 3.66x | 2732 | 4160 | 1.52x |
| splay | 1050.5 | 1843.2 | 1.75x | 40364 | 200772 | 4.97x |
| regexp | 147.0 | 450.6 | 3.07x | 2480 | 25684 | 10.36x |
| json | 202.6 | 231.2 | 1.14x | 15032 | 32916 | 2.19x |
| string-ops | 78.3 | 281.7 | 3.60x | 3208 | 18416 | 5.74x |
| closures | 84.6 | 352.1 | 4.16x | 2520 | 8236 | 3.27x |
| property-access | 114.3 | 361.7 | 3.16x | 5744 | 9836 | 1.71x |
| arrays | 211.2 | 695.6 | 3.29x | 8540 | 11836 | 1.39x |
| compile-react-dom | 11.4 | 36.4 | 3.18x | 3408 | 10412 | 3.06x |
| compile-vue | 17.1 | 51.9 | 3.04x | 4252 | 13904 | 3.27x |
| compile-mermaid | 590.9 | 1240.8 | 2.10x | 66756 | 212544 | 3.18x |
| geometric mean | | | 2.55x | | | 3.35x |

**Page gates** (`cargo test --release -p bmux_html --features native,quickjs|native,bmux_js
--test bench_engines -- --bench --runs 4`: the TodoMVC, router and library gate drivers; cold is
the first run in a fresh process, warm the best later run, peak over the whole process). Before
this work bmux_js measured react 76 / 74 ms, preact 46 / 42, vue 84 / 75, router 63 / 62,
chart.js 298 / 268, d3 99 / 81 and mermaid 1107 / 956 ms (cold / warm; QuickJS then: 60 / 29,
43 / 22, 68 / 28, 56 / 20, 285 / 207, 82 / 16, 1048 / 81). Now, in one session:

| workload (quickjs) | cold ms | warm ms | peak KiB |
| --- | ---: | ---: | ---: |
| react-todomvc | 112.2 | 28.2 | 24124 |
| preact-todomvc | 85.6 | 18.7 | 21356 |
| vue-todomvc | 96.0 | 25.0 | 25632 |
| router | 76.8 | 15.8 | 24720 |
| chart.js | 166.0 | 118.0 | 16084 |
| d3 | 76.6 | 12.3 | 18088 |
| mermaid | 1061.4 | 123.7 | 115248 |

| workload (bmux_js) | cold ms | warm ms | peak KiB |
| --- | ---: | ---: | ---: |
| react-todomvc | 141.9 | 37.9 | 32268 |
| preact-todomvc | 96.4 | 27.0 | 27480 |
| vue-todomvc | 144.0 | 30.9 | 35692 |
| router | 113.5 | 21.9 | 31416 |
| chart.js | 294.1 | 215.7 | 52948 |
| d3 | 113.6 | 13.3 | 40364 |
| mermaid | 1168.9 | 203.5 | 244364 |

| criterion | status |
| --- | --- |
| test262 at or above QuickJS | not yet: 86 short (3 above when the 89 Unicode-version tests are counted) |
| web-platform gate suite green | the framework and library gates pass on bmux_js (`native,bmux_js`, with `svg-raster,vello` for the library raster checks) |
| turn time within 1.5x of QuickJS | mostly: cold 1.1 to 1.5x and warm 1.1 to 1.4x for the framework pages, d3 and mermaid cold; chart.js (1.8x) and mermaid warm (1.6x) are over |
| heap at or below QuickJS | no: 1.3 to 2.9x on the page gates, 3.4x geometric mean on the workloads |

What moved the numbers: prototype / global / transition inline caches and inline own-slot hits,
compare-and-jump and register-direct compilation of loops and assignments, allocation-free
argument passing, number fast paths, plain-array fast paths in `Array.prototype`, the code
cache (warm page loads 2 to 5x faster), 16-byte property slots and 4-byte `Option<Gc>`, and
lazily allocated private elements. The heap gap is mostly the AST of large bundles (Mermaid's
2.9 MB source parses to about 120 MB of AST before compilation; QuickJS compiles in one pass) and
eager per-function prototype objects; lazy function compilation and lazy prototypes are the next
steps, along with a generational collector.

## Performance smoke benchmark

`cargo test -p bmux_js --release --test perf_smoke -- --ignored --nocapture` (one run on the
development machine, release build, wall time including compilation of the script):

```text
fib(27)                      91.3 ms
object property loop        215.9 ms
string building              24.7 ms
array push + reduce         120.7 ms
closures + calls            125.1 ms
regexp + json                12.5 ms
```

Math functions (`sin`, `exp`, `pow`, ...) currently delegate to the Rust standard library
behind `src/math.rs`, so results may differ in the last bit across platforms; an owned
fdlibm-style implementation can replace that module without touching callers.
