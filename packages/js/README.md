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
| Builtins | `builtins` | Object, Function, Array, String, Number, Boolean, Symbol, BigInt (owned arbitrary precision), Error types, Math, JSON, Map / Set / WeakMap / WeakSet, Promise (all combinators), iterators, generators, Reflect, Proxy, Date (injectable clock and time zone offset), RegExp, `eval`, URI functions. |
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
