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
| Compiler | `compiler` | AST to register bytecode. Nested functions are compiled lazily: the first parse checks a function and keeps only its offset, parser context and outward references, its placeholder code records how those names resolve outside, and the first call parses it again (skipping its own nested functions) and compiles it. Capture analysis puts bindings that closures (or `eval` / `with`) can see into heap environments and everything else into registers. TDZ checks are elided where a binding is provably initialized. |
| VM | `runtime::interp` | Register machine with an explicit frame stack (JS-to-JS calls do not recurse on the Rust stack), exception tables with `finally` routing, generators and async functions as suspended frames, a microtask job queue, inline caches keyed on hidden-class shapes. |
| Heap | `heap`, `object`, `shape` | Precise mark-sweep arena of 88-byte cells in fixed-size chunks with explicit roots; collection once as many bytes were allocated as survived (at least 1 MiB), trimming survivors' spare capacity; collection only at interpreter safe points so native code may hold handles; ephemeron handling for `WeakMap`. Function `prototype` objects are created on first access. Objects use shared shapes (hidden classes; lookup tables only for shapes looked up often) and switch to dictionary mode after deletes or many properties; dense / sparse element storage. |
| Strings | `string` | Immutable UTF-16: up to 11 code units inline in the reference-counted cell, flat strings in one buffer, lazy rope concatenation (flattened on first read; iterative flatten and drop). |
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
built-ins/Array                                 2975 / 2979     99.9%
built-ins/ArrayBuffer                            192 / 192     100.0%
built-ins/Atomics                                222 / 222     100.0%
built-ins/BigInt                                  76 / 76      100.0%
built-ins/Boolean                                 50 / 50      100.0%
built-ins/DataView                               503 / 503     100.0%
built-ins/Date                                   603 / 603     100.0%
built-ins/Error                                   45 / 45      100.0%
built-ins/Function                               495 / 496      99.8%
built-ins/JSON                                   143 / 143     100.0%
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
language/eval-code                               196 / 202      97.0%
language/export                                    3 / 3       100.0%
language/expressions                            4854 / 4869     99.7%
language/function-code                           217 / 217     100.0%
language/future-reserved-words                    55 / 55      100.0%
language/global-code                              39 / 39      100.0%
language/identifier-resolution                    13 / 14       92.9%
language/identifiers                             268 / 268     100.0%
language/import                                    4 / 4       100.0%
language/keywords                                 25 / 25      100.0%
language/line-terminators                         41 / 41      100.0%
language/literals                                449 / 453      99.1%
language/module-code                             422 / 427      98.8%
language/punctuators                              11 / 11      100.0%
language/reserved-words                           27 / 27      100.0%
language/rest-parameters                          21 / 21      100.0%
language/source-text                               1 / 1       100.0%
language/statementList                            20 / 20      100.0%
language/statements                             3725 / 3737     99.7%
language/types                                   111 / 111     100.0%
language/white-space                              48 / 48      100.0%
TOTAL                                          27279 / 27436    99.4%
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
- A few destructuring evaluation-order and iterator-closing corner cases (assignment patterns
  whose iterator `return` runs on a generator `return`), `super[k]` compound assignment
  evaluation order, a parenthesized assignment target that still infers a function name,
  `with` over a proxy environment, completion values of `try`, some
  `Function.prototype.toString` forms, and top-level-await ordering across sibling modules.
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

## Memory: lazy compilation and layout

Scripts, modules, eval code and `Function` bodies are parsed with `ParseOptions::lazy`: once a
nested function (not a class element and not one containing a direct `eval` or `with`) has
been parsed and checked, its parameters and body are dropped and an `ast::LazyFunction` keeps
the offset to parse it again, the parser context around it, its `length`, the names it and its
nested functions reference from outside (names it declares itself excluded) and the placeholders
of its own lazy children, so no more than the functions still open are ever held as syntax
trees. The compiler turns such a function into placeholder code (`bytecode::LazyCode`) that
records how each outward name resolves at that point (`OuterNames`: environment hops and slot,
global, dynamic or import); the first call parses the function again, reusing its children's
placeholders instead of parsing them, compiles it with those resolutions and keeps the result
for every closure of the same code. Mermaid's 2.9 MB bundle used to peak at about 120 MB of
syntax tree; checking it now peaks at 46 MB of resident memory in all.

Heap cells are 88 bytes (the shape id sits in the object header, sparse elements and rare
object kinds are boxed), live in 1024-cell chunks, and a collection runs once as many bytes
were allocated as survived the previous one (at least 1 MiB). Survivors' slot and element
vectors are shrunk to fit during the sweep.

## Code cache

`code_cache` serializes compiled scripts and modules (with their static module records) to
bytes any runtime can load without parsing or compiling: names travel as a string table that is
interned on load, instruction encodings come from the macro that defines `Instr`, inline caches
start empty, and bytes from another format version (`VERSION`) are rejected.
`Runtime::eval_script_keeping_bytes` / `eval_script_bytes` and the `ModuleCodeCache` hook expose
it; `Runtime::set_script_code_cache` and `set_module_code_cache` let the runtime look scripts and
modules up itself. Lazily compiled functions are written as their compiled code once compiled and
as placeholders before, and code offered to a cache is offered again when the runtime is dropped
if functions in it were compiled since, so a warm load starts with what the previous one ran
compiled. `bmux_web_api`'s `BmuxJsEngine` keeps a process-wide LRU (sources of 16 KiB and more,
192 MiB at most) shared in shape with its QuickJS bytecode cache.

## Switch gate status

Measured on the development machine (32 cores shared with other jobs, so absolute times vary by
tens of percent between runs; compare the ratios within one table). Every number below comes
from one session on the same tree (rebased on `master` of 2026-12-20).

**test262** on the same vendored bundle and harness rules (`cargo test --release -p
bmux_web_api --features quickjs --test test262_quickjs -- --all` for QuickJS):

```text
QuickJS (rquickjs 0.15)        27 250 / 27 436   99.3%
bmux_js before the heap work   27 164 / 27 436   99.0%
bmux_js now                    27 279 / 27 436   99.4%  (also under BMUX_JS_GC_STRESS=16384)
```

**Page gates** (`cargo test --release -p bmux_html --features native,quickjs|native,bmux_js
--test bench_engines -- --bench --runs 4`: the TodoMVC, router and library gate drivers; cold is
the first run in a fresh process, warm the best later run, peak the growth of the peak resident
set over the whole process):

| workload | QuickJS cold / warm ms | bmux_js cold / warm ms | turn ratio (cold / warm) | QuickJS peak KiB | bmux_js peak KiB | heap ratio |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| react-todomvc | 43.7 / 18.6 | 90.0 / 33.5 | 2.06x / 1.80x | 15796 | 23736 | 1.50x |
| preact-todomvc | 29.3 / 12.0 | 59.1 / 24.1 | 2.02x / 2.01x | 12608 | 18044 | 1.43x |
| vue-todomvc | 42.5 / 15.2 | 98.7 / 26.0 | 2.32x / 1.71x | 17320 | 25060 | 1.45x |
| router | 34.8 / 10.9 | 79.5 / 20.7 | 2.28x / 1.90x | 15512 | 22572 | 1.46x |
| chart.js | 151.3 / 90.9 | 321.1 / 203.2 | 2.12x / 2.24x | 27300 | 35988 | 1.32x |
| d3 | 81.9 / 9.1 | 127.9 / 12.6 | 1.56x / 1.38x | 28256 | 30432 | 1.08x |
| mermaid | 666.5 / 91.0 | 1085.0 / 180.7 | 1.63x / 1.99x | 127672 | 150948 | 1.18x |

The same tree before rebasing measured QuickJS at 74 / 22 ms and 23.9 MB for react (bmux_js
127 / 39 ms, 26.1 MB): the newer page drivers spend much less outside the engine, which moves
every ratio towards the engine-only cost. Heaptrack puts the whole process's peak heap for the
four react runs at 8.9 MB on bmux_js against 5.5 MB on QuickJS; the rest of each resident set is
code and allocator overhead.

**JavaScript workloads** (`cargo test --release -p bmux_web_api --features quickjs,bmux_js --test
bench_engines -- --bench`; best of three runs, each workload in a fresh process; peak is the
growth of the peak resident set):

| workload | QuickJS ms | bmux_js ms | ratio | QuickJS peak KiB | bmux_js peak KiB | heap ratio |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| startup | 0.0 | 0.0 | 0.67x | 1380 | 2220 | 1.61x |
| richards | 218.3 | 643.3 | 2.95x | 1628 | 2764 | 1.70x |
| deltablue | 186.9 | 431.1 | 2.31x | 1688 | 3908 | 2.32x |
| crypto | 448.2 | 1718.9 | 3.83x | 2084 | 5320 | 2.55x |
| raytrace | 329.4 | 718.0 | 2.18x | 1652 | 3660 | 2.22x |
| navier-stokes | 731.1 | 2765.6 | 3.78x | 2720 | 3932 | 1.45x |
| splay | 828.2 | 2283.7 | 2.76x | 39072 | 110148 | 2.82x |
| regexp | 104.8 | 373.1 | 3.56x | 2212 | 7524 | 3.40x |
| json | 159.1 | 177.5 | 1.12x | 14320 | 21632 | 1.51x |
| string-ops | 55.7 | 158.4 | 2.84x | 3288 | 11364 | 3.46x |
| closures | 65.8 | 294.2 | 4.47x | 2696 | 5728 | 2.12x |
| property-access | 97.3 | 293.3 | 3.01x | 5732 | 6544 | 1.14x |
| arrays | 181.8 | 591.6 | 3.25x | 8376 | 9800 | 1.17x |
| compile-react-dom | 10.0 | 27.9 | 2.80x | 3332 | 3840 | 1.15x |
| compile-vue | 14.4 | 37.2 | 2.58x | 4004 | 5020 | 1.25x |
| compile-mermaid | 580.6 | 865.6 | 1.49x | 66680 | 46056 | 0.69x |
| geometric mean | | | 2.48x | | | 1.74x |

Before this round the workload heap geometric mean was 3.39x (deltablue 6.8x, crypto 7.3x,
regexp 11.9x, compile-mermaid 3.2x). The compile workloads now only check their bundle (nested
functions are compiled when called), as V8 does.

| criterion | status |
| --- | --- |
| test262 at or above QuickJS | **pass**: 27 279 against 27 250 |
| web-platform gate suite green | **pass**: `bmux_html` tests with `native,simulator,svg-raster,canvas,bmux_js` (and with `quickjs`) |
| turn time within 1.5x of QuickJS | **fail**: 1.6 to 2.3x cold and 1.4 to 2.2x warm; only d3 warm is within |
| heap at or below QuickJS | **fail**: 1.08 to 1.50x on the page gates, 1.74x geometric mean on the workloads |

What remains, in order of expected effect: interpreter speed (exec dominates every page
profile: a compact value representation instead of the 16-byte enum with reference-counted
strings, keeping `pc` and the register base in locals, call and element-access inline caches;
chart.js additionally spends a sixth of its time in Proxy traps and a tenth in collection),
a generational or incremental collector (the heap may still double between collections, so
retained garbage dominates splay and the page peaks), Latin-1 string storage, and smaller
objects (88 bytes today: element storage and private elements could move to a side table).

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
