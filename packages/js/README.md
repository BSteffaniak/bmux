# bmux_js

An owned ECMAScript engine for BMUX, written from the ECMA-262 specification
with no
third-party engine crates. It is being built to replace QuickJS behind
`bmux_html`'s
`ScriptEngine` seam (Track C of the owned-engine plan). `bmux_web_api`
implements its
`JsEngine` on it and `bmux_html`'s `bmux_js` feature runs page scripts on it;
QuickJS stays the
default until the switch gate below passes.

## Architecture

| Stage    | Module                                   | Notes                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| -------- | ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Lexer    | `lexer`                                  | Full ES2024 lexical grammar; Unicode identifiers from generated tables; numeric separators, BigInt, legacy octal; template raw/cooked values; regular expression goal chosen by the parser. Source text is scanned by bytes: punctuators by a byte switch, whitespace, comments, ASCII identifiers (a byte class table), plain decimal integers and ASCII string runs without per-character decoding, and tokens carry slices: identifiers are slices of the source (escaped ones are decoded into the parse's arena), string and template values are decoded through a reused buffer into the arena.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| Parser   | `parser`, `ast`, `arena`                 | Recursive descent with precedence climbing and a cover grammar for arrow parameters and destructuring; scripts and modules; early errors and strict mode. The syntax tree is plain `Copy` data in a bump arena (`arena`) the runtime reuses from parse to parse: lists are built in pooled buffers and copied into it, closed scopes are reused, and a lazily compiled function's body is released from the arena as soon as the function is checked (its header data lives on in an owned `LazyFunction`), so a cold parse makes almost no allocator calls.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| Compiler | `compiler`, `bytecode::encode`           | AST to register bytecode, emitted as `Instr` values and encoded at the end of each function into the variable-length byte stream described under "Bytecode". Nested functions are compiled lazily: the first parse checks a function and keeps only its offset, parser context and outward references, its placeholder code records how those names resolve outside, and the first call parses it again (skipping its own nested functions) and compiles it. Capture analysis puts bindings that closures (or `eval` / `with`) can see into heap environments and everything else into registers. TDZ checks are elided where a binding is provably initialized.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| VM       | `runtime::interp`                        | Register machine over verified byte code (operands and registers are read without bounds checks) with an explicit frame stack (JS-to-JS calls and `new` on bytecode constructors do not recurse on the Rust stack), exception tables with `finally` routing, generators and async functions as suspended frames, a microtask job queue. The dispatch loop (`exec`) holds only fast paths: moves and loads, numeric arithmetic, comparisons and jumps, inline-cache hits for named gets (own and prototype data slots) and sets, dense element reads and writes (including appends and hole reads when no prototype has elements), array and string `length`, global inline caches, closure calls, calls of native functions in the current realm (their arguments come straight from the caller's registers, which root them, so the call roots and keeps nothing), `f.call(...)`, `f.apply(...)` and bound functions without bound arguments whose target is bytecode (the target's frame is pushed in place, so it runs in the same loop rather than a nested one), conversions to a string or property key of a value that already is one, plain returns, and the return of a frame entered from Rust (a callback or getter ends its activation without the slow path); everything else, and every fast path's miss, goes to the out-of-line `exec_slow`, which keeps the complete instruction set. The frame's `pc` is stored only before work that can call, throw or suspend. Inline caches are keyed on hidden-class shapes, with a direct-mapped (shape, name) lookup cache shared by all get sites for polymorphic sites; private element reads, writes and field additions use small direct-mapped caches by shape and private name; script-level `let` / `const` bindings sit at stable indexes so global caches can name them.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| Values   | `value`                                  | `Value` is the API enum (a word-sized discriminant). Registers, environment slots, property slots and dense elements store `Val`, an 8-byte NaN-boxed form: numbers as IEEE bits (NaNs canonical), immediates, objects, strings, symbols and `BigInt`s in the negative quiet-NaN space with a 32-bit payload (a cell handle or an atom). Every payload is plain data, so copying a value copies eight bytes: there is no reference counting anywhere in the value representation. Holes and TDZ bindings are the empty tag.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| Heap     | `heap`, `heap::space`, `object`, `shape` | Precise, generational (non-moving) mark-sweep over variable-size cells (minor collections mark only young cells, starting from the roots and the old cells the write barrier in `Heap::obj_mut` / `env_mut` remembered; the sweep is lazy: allocation sweeps a region of its size class before taking a fresh one, and the next collection finishes what is left first): an 8-byte header (kind word, mark / free-list word) and the payload, in segregated size classes over 256 KiB regions of a 32 GiB virtual-memory cage; `Gc` is the cell's 32-bit offset from the cage base in 8-byte units. Explicit roots; collection once as many bytes were allocated as survived (at least 1 MiB), trimming survivors' spare capacity; collection only at interpreter safe points; every cell allocated since the current activation's last safe point is pinned (Rust code may hold new objects, strings and `BigInt`s in locals while it runs more script: a getter, a `then` lookup, a callback), and a top-level activation that ends keeps only its result pinned; native code roots its new objects in the scratch list instead; ephemeron handling for `WeakMap`. Function `prototype` objects are created on first access. Objects use shared shapes (hidden classes; a shape's single transition is stored inline, lookup tables only for shapes looked up often) and switch to dictionary mode after deletes or many properties; dense / sparse element storage.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Strings  | `string`, `heap::strings`, `atoms`       | String and `BigInt` values are heap cells (`JsStr` / `JsBigInt` are 4-byte handles, read through the heap). A flat string cell holds its code units inline after an 8-byte head (length, cached hash): one byte each when every unit is below 256 (a one-byte, Latin-1 cell), UTF-16 otherwise; readers take the cell's own form (`Heap::str_units`, and one-byte haystacks go to the regexp engine as they are), and `units()` widens a one-byte string into a copy the heap keeps until the next collection; concatenations of 256 units or more build a rope cell, flattened on first read (iteratively, through the space's `&self` allocation, so readers need only `&Heap`). Compile-time strings (`ConstStr`, reference-counted, outside any heap) remember the atom they were interned as per runtime, so a literal costs one field read; an atom's string cell is made on first use and lives as long as the atom, and a runtime string interned as a property name becomes its atom's cell. Array-index keys never reach the atom table. Interned names are found through a hash map (an in-crate FNV hasher). Template literals and `+` chains that start with a string literal compile to one `Concat` instruction over a register block (each operand converted right after it is evaluated, as the specification orders it), so the pieces are copied once into one cell; slices, concatenations and padding copy straight into the new cell; the one-unit ASCII strings are shared cells; integers are spelled into their cell without a Rust `String`; substring search skips eight units at a time to the needle's first unit; named gets on string primitives cache `String.prototype`'s methods in the site's inline cache. `JSON.parse` scans one-byte text as bytes, allocates escape-free strings straight from the source and builds objects through the shape tree: after an object's first key (remembered from the previous object) the shape's single transition predicts the next key, matched by comparing its text rather than interning, and the object takes its slots and final shape at once. `JSON.stringify` takes a plain object's keys from its shape and reads its slots while the shape holds, reads dense array elements directly, and skips the `toJSON` lookup on plain objects whose prototype chain is known (per prototype epoch) to lack it. |
| Builtins | `builtins`                               | Iteration methods, reductions, sort comparators, `from` mappers and `Map` / `Set` `forEach` resolve a bytecode callback once and push its frame straight from the element values (`Runtime::callback`). Object, Function, Array, String, Number, Boolean, Symbol, BigInt (owned arbitrary precision), Error types, Math, JSON, Map / Set (with the ES2025 set methods) / WeakMap / WeakSet, Promise (all combinators, `try`), iterators and the ES2025 iterator helpers (`Iterator`, `Iterator.from`, `map` / `filter` / `take` / `drop` / `flatMap` and the eager methods), generators, `Array.fromAsync`, `Error.isError`, `Math.sumPrecise` (exact) and `Math.f16round`, `RegExp.escape`, Reflect, Proxy, Date (injectable clock, and a time zone offset or IANA zone), RegExp, `eval`, URI functions, `ArrayBuffer` (resizable, `transfer`), `SharedArrayBuffer` (growable; a host may give its memory to runtimes on other threads), the twelve typed arrays (with `Float16Array`) as integer-indexed exotic objects, `Uint8Array` base64 / hex, `DataView` (float16 access), `Atomics` (with `pause`), `WeakRef` and `FinalizationRegistry` (weakly traced; cleanup callbacks run as jobs after a collection), `DisposableStack`, `AsyncDisposableStack` and `SuppressedError` (see "Disposing of resources").                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| RegExp   | `regexp`, `builtins::regexp`             | `switchy_regex`'s ECMAScript front end (owned, in MoosicBox): flags `dgimsuyv`, modifiers (`(?ims-ims:...)`), named groups (duplicates in different alternatives), lookbehind, back references, Unicode property escapes (general categories, scripts, script extensions, binary properties, properties of strings), `v`-mode set operations and `\q{}` strings, Annex B syntax in non-Unicode mode. Patterns without back references or lookaround run in linear time (on its automata: lazy DFA, one-pass DFA, bounded backtracker, Pike VM), so no such pattern can backtrack catastrophically; the rest run on its backtracking matcher, under a step limit. `regexp::data` hands it this crate's Unicode tables. Compiled patterns are shared by source and flags (a literal in a function makes a new object per call but compiles once), a literal compiles when it is first searched with (the parser has checked it, and lexers evaluate tables of rules they mostly never run), and a pattern's first cheap matches run on the backtracking matcher before its automata are built (see `switchy_regex`). `test`, `@@match`, `@@replace` and `@@split` skip the observable protocol steps (`exec` / `flags` lookups, species, `lastIndex` conversions) on a RegExp whose only own property is `lastIndex` and whose prototype and constructor are untouched (the slots of the functions that make them so are remembered by shape and compared at each call), and `exec` builds match arrays in their final shape.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| Intl     | `intl`                                   | An owned ECMA-402 subset: `Collator`, `DateTimeFormat`, `ListFormat`, `NumberFormat`, `PluralRules`, `RelativeTimeFormat`, `Segmenter`, `getCanonicalLocales`, `supportedValuesOf`, and the `toLocaleString` family (see below).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| Modules  | `runtime::module`                        | Host loader callback, linking with cycles, live bindings, namespace objects, `import.meta`, dynamic `import()`, top-level await evaluated as the spec's cyclic module records do (async modules do not block their siblings; `eval_module` runs jobs until its module settles).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |

## Embedding API

```rust
use bmux_js::{Runtime, RuntimeOptions, Value};

let mut rt = Runtime::new(RuntimeOptions {
    max_steps: Some(50_000_000),          // step budget (about one step per instruction)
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

Step budget (`max_steps`, `set_step_budget`): the dispatch loop does not count
instructions one
by one. It charges steps at checkpoints, where it also checks the interrupt
flag, the deadline
and whether a collection is due (every 4096 steps, or at once when a collection
is due):

- a backward jump (a loop's next iteration, in any jump instruction or on the slow path)
  charges the loop body it closes, one step per two bytes of bytecode plus one;
- a call, a return, a throw caught in another frame and a generator resume charge one step,
  and a return charges its frame's run up to it (one step per two bytes of its position);
- long straight-line code has a `Checkpoint` instruction at a statement boundary every 256
  instructions, which charges 256 steps;
- native loops over script-controlled lengths charge their iterations (`native_tick`).

So every unbounded run passes checkpoints and the budget bounds execution, but a
step is about
an instruction rather than exactly one: a loop iteration costs its body's length
even when a
branch skips part of it, and straight-line code is charged when it reaches the
next checkpoint
(at most 256 instructions later, or one statement). The budget is taken in
chunks of up to
4096 steps, so a script stops within about that many steps after it runs out.

Strings are heap cells: create them with `Runtime::string_value` /
`string_from_units`, read
them with `string_text` / `string_units`, and root them like objects
(`host::RootTable`) to keep
them past the next top-level entry point.

`Runtime::call_function`, `construct`, `get` / `set` / `define_own_property`,
`persist`,
`set_module_loader` (or `set_module_host`, which reads each module once) +
`eval_module`,
`enqueue_callback` (host jobs) and `collect_garbage` are the basic host surface.
The `host` module adds what an embedding layer such as
`bmux_web_api`'s `BmuxJsEngine` needs: a `RootTable` whose `Rooted` handles keep
values alive
while Rust holds them (closures, host data structures) and whose handle scope
stack holds
short-lived ones (`RootTable::local` pushes a value and returns its slot,
`locals_mark` /
`release_locals` open and end a scope; a slot read after its scope ended is
detected by its
serial number; `BmuxJsEngine` opens a scope per `enter` and per native callback,
so a handle
costs one stack slot and no allocation, and the deepest stack on the page gates
is 89 slots), host constructors that see
`new.target`, property definition from flags, promise capabilities and states,
typed array
bytes, a turn deadline (`set_deadline` / `deadline_handle`), and
`set_gc_interval` for GC
stress runs. Values returned to the host otherwise stay rooted only until the
next top-level
entry point.

Host objects and the wrapper table: `Runtime::new_host_object(proto, class,
data)` makes an
ordinary object whose internal slot (`host_object` reads it) holds the
embedder's `u64` (a DOM
wrapper's node), inline in the object cell. `set_host_wrapper(key, object)` /
`host_wrapper(key)` keep an object weakly under a `u64` key: each collection
drops the entries
whose objects died (before the lazy sweep) and `take_freed_host_keys` reports
their keys, so
the embedder can release what they named without a `FinalizationRegistry` per
object.

Realms: `Runtime::create_realm` makes another realm (an iframe's browsing
context) with its own
intrinsics, global object and global lexical bindings, sharing the heap, atoms,
shapes, code
caches and job queue. `with_realm(realm, |rt| ...)` runs host code (installing
globals,
`eval_script`) with that realm current, and `realm_global` returns its global
object. Functions
remember their realm: calling another realm's function runs it there (its
errors, array
literals and sloppy `this` come from that realm), so objects pass between realms
directly.
Switching swaps the realm-scoped fields, the large ones by their pointers (a call into another
realm switches up to four times); a single-realm runtime
pays one
comparison per frame change. A host scope that calls back in can switch with
`enter_realm` (it
returns the realm to restore), and a host function can ask `caller_realm` which
realm called
it (HTML's incumbent realm; `bmux_web_api` uses it for `postMessage`'s source).

Contexts (`runtime/context.rs`): `Runtime::create_context(object)` makes a realm whose
globals are the properties of an object of the host, its sandbox, as Node's `vm` has them. The
global object of the realm is another object, which shows the sandbox: a name is looked up there
first and then among the globals of the realm, and what scripts declare or assign goes to the
sandbox (`let`, `const` and `class` stay in the realm). Inline caches of globals work in contexts
too; other realms check nothing more for it. `tests/contexts.js` holds the cases, and
`tests/contexts.out` what Node 24 prints for them. What differs from Node:

- An error that a getter of the sandbox throws reaches the script. Node says that the name is not
  defined.
- Assigning in strict mode to a global with only a getter is a `TypeError`. Node does nothing.
- `'name' in globalThis` is true for what a proxy as the sandbox has itself.
- An index that a script sets is gone when the sandbox loses it.
- What is deleted through a proxy is gone; Node may put it back.

A context lives as long as something can reach it: its sandbox, its global object, or a function
or suspended call of it. A major collection finds the others once everything else is marked, by
the realms that the live cells name, and their indexes are used again. That pass over the heap
is only made while there is a context that does not run. Realms of `create_realm` are never freed.

`Runtime::set_rejection_tracking(true)` turns on HTML's
`HostPromiseRejectionTracker`: the
runtime records promises rejected without a handler and handlers added to such
promises later,
and `Runtime::take_rejections` hands them to the host after its microtask
checkpoint
(`bmux_web_api` turns them into `unhandledrejection` / `rejectionhandled` events
and console
errors, as on the QuickJS path).

`Runtime::set_async_context` makes an object of the host's the current async
context. `await`, promise reactions, thenables, `import()` and
`enqueue_callback` take the one that is current when they are set up to what
they run later, so a host can follow what belongs together (`bmux_js_host`
builds Node's `AsyncLocalStorage` on it). Finalizers run in none, and tracked
rejections name theirs. A host that never sets one pays for a word in what was
padding.

## Error stacks

Every error object records, when it is created, a compact list of the active
bytecode frames
(code and instruction index, at most `Error.stackTraceLimit`, 10 by default).
The first read of
`stack` (an accessor on `Error.prototype`, so errors get no extra own property
unless the host asks for V8's with `set_stacks_replaced`)
maps the
instructions to source positions (statements, calls and `new` expressions are
recorded; line
tables are built per source on demand, with checkpoints inside long minified
lines) and formats
V8's format, which pages and error reporters parse:

```text
Error: boom
    at inner (https://example.com/app.js:2:3)
    at new Widget (https://example.com/app.js:10:5)
    at https://example.com/app.js:14:1
```

The header is `Error.prototype.toString` at that first read; the text then
replaces the frames.
Assigning `stack` makes an own data property: an enumerable one, and only of a string, as the
proposal for this accessor (and test262) asks for. For a host that calls
`Runtime::set_stacks_replaced`, as `bmux js` does, it replaces what was captured, with any value,
as in V8, and the error gets no property. `Error.captureStackTrace(target,
fn)` works as in
V8 (frames above and including the topmost call of `fn` are left out). Native
frames (builtins)
do not appear, and there are no async stack traces (`at async ...`).
A read or an assignment is reported where V8 does it: at the name of the property or its `[`, and
at the `=`. So are calls, `new`, loops, spreads and patterns that fail. Compound assignments,
operators and names that are not defined are reported at the start of the expression or statement.

Messages name what failed as V8 does (`o.g(...).x is not a function`,
`Cannot destructure property 'a' of 'u' as it is undefined.`). Nothing is kept for them: when the
error is thrown, the function is parsed again, and the expression is found by its position. A
runtime parses at most 64 MB for this; afterwards, and for an expression of more than 2 KB, the
message has the value instead (`undefined is not a function`). Texts of a program are cut after
2 KB, too. For a pattern in a loop, a `catch` or another pattern, where V8 names variables of its
own (`'.for'`) or nothing, the message has the value.

`Error.prepareStackTrace(error, callSites)` works as in V8
(`runtime::call_sites`): the first
read of `stack` calls it, and `stack` is what it returns. Errors created while a
script has set
one also keep each frame's `this` and function; without one they keep neither,
and where
`Error` has these settings is looked up only when its shape changes. A host can
offer a default
one that changes nothing (`Runtime::offer_prepare_stack_trace`, as Node has).
Differences:
arrow functions have no `this` of their own here, so none is told, and the
function of a
class's constructor starts where the class does;
`getEvalOrigin` of evaluated code is only `eval`, there is no `getScriptHash`,
errors
created before the function was set say nothing of `this`, and
`Error.captureStackTrace` on an
object that is no error calls it at once.

## Coverage

`Runtime::count_coverage` counts how often each part of the scripts runs that are compiled from
then on and that its caller wants; `Runtime::coverage` gives the ranges, as V8 has them. Such
scripts are compiled with one more instruction, `Count`, where a function or a branch starts and
where code goes on behind a statement that may have been left early (`coverage`). They come from no
code cache and go to none. All others are compiled as without it. What `eval` and the function
constructors compile is not counted: it would add counters without end. The counters are part of
what a script may hold.

## Disposing of resources

`using` and `await using` (ES2026) are declarations of blocks, function bodies,
static blocks, modules and the heads of `for`, `for-of` and `for-await`. As the
specification has it, they are syntax errors at the top level of a script or of
`eval` code, directly in a `case` clause, in `for-in` and with patterns.

The compiler treats a scope with such declarations as the protected part of a
`try` / `finally` whose `finally` block it writes itself (`open_resources`,
`close_resources`). `AddResource` puts each value and its method in a list the
scope keeps in a register, and `DisposeNext` calls the methods, last one first,
until there is something to wait for or nothing left. So break, continue, return
and a generator's `return` take the same routes as through `finally`, and a
function suspended while disposing saves what is left like any other register. A
scope without these declarations compiles to what it did before.

The list is the internal object of the stack classes, and
`Runtime::dispose_next` is also what `dispose` and `disposeAsync` run. What
stops a script (its budget, an interrupt, the heap bound) is not an exception:
no method runs after it.

## Intl

`intl` is an owned implementation of the ECMA-402 services pages use:

| Service                            | Notes                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| ---------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Locales                            | UTS #35 canonicalization with CLDR's language, script, region, variant and subdivision aliases and keyword value aliases; lookup matching (best fit is the same); default locale `en-US`.                                                                                                                                                                                                                                                                                         |
| `NumberFormat`                     | Exact decimal arithmetic on the double's, `BigInt`'s or numeric string's mathematical value: rounding modes and increments, rounding priority, significant / fraction digits, `trailingZeroDisplay`, compact / scientific / engineering notation, currencies (symbol, narrow symbol, code, name, accounting), the sanctioned units and their `-per-` compounds, sign display, grouping strategies, numbering systems with simple digits, `formatToParts`, `formatRange(ToParts)`. |
| `PluralRules`                      | CLDR's plural rule language evaluated on the formatted number's operands (cardinal and ordinal, compact exponents).                                                                                                                                                                                                                                                                                                                                                               |
| `DateTimeFormat`                   | The Gregorian calendar: components matched against CLDR skeletons, date / time styles, hour cycles, flexible day periods, fractional seconds, `formatToParts`, interval formats for `formatRange(ToParts)`, time zones (below).                                                                                                                                                                                                                                                   |
| `Collator`                         | An approximation of the CLDR root collation (primary: whitespace, punctuation, symbols, digits by value, letters by script and base letter after NFD; secondary: marks; tertiary: case), `numeric`, `caseFirst`, `sensitivity`, `ignorePunctuation`.                                                                                                                                                                                                                              |
| `Segmenter`                        | UAX #29 grapheme, word and sentence boundaries from Unicode 18.0 tables (`intl/segment_tables.rs`, generated by `tools/generate_segmentation.rs`; passes all of the UCD's GraphemeBreakTest, WordBreakTest and SentenceBreakTest), `isWordLike`.                                                                                                                                                                                                                                  |
| `RelativeTimeFormat`, `ListFormat` | CLDR patterns, `numeric: "auto"` phrases.                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| Case mapping                       | `toLocaleUpperCase` / `toLocaleLowerCase` with the Turkish, Azeri and Lithuanian special casing.                                                                                                                                                                                                                                                                                                                                                                                  |

**Locale data** comes from CLDR 49.0.0 (cldr-json) through a Rust generator,
`tools/generate_intl.rs` (`BMUX_JS_CLDR_DIR=... cargo test -p bmux_js --test
generate_intl --
--ignored`), into `intl/data`: `en` is always built in (about 110 KB of source),
the
`intl-locales` feature adds ar, de, es, fr, hi, it, ja, ko, nl, pl, pt, ru, sv,
tr and zh.
Each generated file keeps every string once in one text (`TEXT`) and its pair
lists in one
table (`PAIRS`); the locale tables hold 4-byte `Str` and `PairList` positions
into them, not
`&str`s or slices, so they need no load-time relocations (4.3 K fewer, 72 KiB
less of the
executable dirtied at load).

**Time zones** (`intl/tz.rs`): offset zones, `UTC` and `Etc/GMT±N` are built
in; the
`intl-tzdb` feature adds every IANA zone and link from the tz database (2026f),
compiled by
`tools/generate_tz.rs` (`BMUX_JS_TZDATA_DIR=<extracted tzdata> cargo test -p
bmux_js --test
generate_tz -- --ignored`) into per-zone transition tables up to the start of
each zone's final
rules plus those rules (zic's POSIX TZ footer), which give the transitions of
any later year.
`check_against_host` (ignored; `--features intl-tzdb`) compares every zone with
the host's
compiled zoneinfo at each transition from 1900 to 2037: all 339 zones agree when
the generator is
fed the host's tzdata release. `RuntimeOptions::time_zone` names the host's zone
(the embedder
hook, like the clock): `Date`'s local time and `DateTimeFormat`'s default then
follow it, with
the earlier instant in a fold and the offset before a gap. `bmux_web_api`
enables `intl-tzdb`.

## Fuzzing

`bmux_web_api`'s `fuzz_differential` test is an in-tree, dependency-free fuzzer:
a seeded
generator writes random programs over the deterministic parts of the language
(numbers and
their conversions, strings, BigInt, arrays and their methods, objects, getters,
spread and
destructuring, classes, generators, closures, loops and labels, `switch`, `try`,
JSON, RegExp,
Map / Set, typed arrays, `Date` in UTC, Proxy, Reflect, Symbol; never clocks,
randomness, error
message text, function source, locale data or the last bit of an
implementation-approximated
Number `**`), records every statement's value or thrown error constructor in a
canonical form,
and compares the text:

```sh
# bmux_js against QuickJS; node --jitless (when BMUX_BENCH_NODE is set) breaks ties
scripts/bench-js-engines.sh cargo test --release -p bmux_web_api --features quickjs,bmux_js \
    --test fuzz_differential -- --seconds 600 [--seed N]
# bmux_js normally against bmux_js collecting every 4 KiB allocated
cargo test --release -p bmux_web_api --features quickjs,bmux_js --test fuzz_differential -- \
    --seconds 600 --mode gc-stress
# a program and both outputs
cargo test --release -p bmux_web_api --features quickjs,bmux_js --test fuzz_differential -- --print SEED
```

Mismatches are written to `target/fuzz/<seed>.js`. A mismatch where node agrees
with `bmux_js`
is a QuickJS deviation and is only counted. Without arguments the test runs 300
programs. The
bugs it found have regression tests (`tests/engine.rs`, `fuzz_regressions`).

`--mode bytecode-mutation` compiles each program to code-cache bytes, damages
them a few bytes
at a time (64 variants a program) and loads them: the loader and the verifier
must reject them
or the engine must run them to some end, never crash or panic (`--strict` fails
on a panic;
five minutes of it, 771 200 damaged loads of which 182 073 were accepted and
run, had none):

```sh
cargo test --release -p bmux_web_api --features quickjs,bmux_js --test fuzz_differential -- \
    --mode bytecode-mutation --seconds 600 [--strict] [--trace]
```

`--mode two-document` runs each program as a process's first document would (a
fresh realm
on its own atom table, compiling the program) and as later documents do (on the
frozen atom
base, their realm copied from the process's realm image, the first offering its
code to a
shared code cache and the second running the cached code), after a fixed
definitions script
standing in for the web platform's prelude. All three results must agree, and
first a
canonical dump of everything reachable from the global object
(`tests/realm_dump.js`:
prototypes, extensibility, every own property's attributes and value, objects
named by the
first path that reaches them) must be the same for a first document's realm, the
realm the
image was captured from and a copied one.

```sh
cargo test --release -p bmux_web_api --features quickjs,bmux_js --test fuzz_differential -- \
    --mode two-document --seconds 600
```

## test262

`tests/test262.bundle.gz` holds a curated subset of [test262](https://github.com/tc39/test262)
(BSD license in `tests/test262-LICENSE`) at commit
`3bdf15a6e251c469fea90cc613486b84272785a7`:
the harness, `test/language`, and the built-ins directories listed in
`tools/bundle_test262.rs`. Tests that need features that are not implemented yet
(later
additions are grouped in `ADDED_LATER`: typed arrays and shared memory, the
error stack
accessor proposal, the ES2025-and-later features listed above, and
`test/intl402` for the
services `intl` implements, the `cross-realm` tests, and explicit resource
management) or host hooks the
runner lacks are
dropped by feature, and procedurally generated tests are sampled one in
four by sorted path (in groups, so adding directories later never reshuffles the
existing
sample). Shared-memory tests that need other agents are left out. The bundle is
one
gzip-compressed length-prefixed archive (30 540 files, 4.0 MB) so the repository
stays small. To rebuild it:

```sh
git clone https://github.com/tc39/test262 /tmp/test262
git -C /tmp/test262 checkout 3bdf15a6e251c469fea90cc613486b84272785a7
BMUX_JS_TEST262_DIR=/tmp/test262 cargo test -p bmux_js --release --test bundle_test262 -- --ignored
```

The runner handles `includes`, `flags` (`onlyStrict`, `noStrict`, `raw`,
`module`, `async`)
and `negative` metadata, and fails when a test listed in the committed baseline
stops
passing. `--update-baseline` rewrites the baseline and summary from a full run.
A plain
`cargo test` runs a deterministic 1-in-16 sample against the baseline; pass
`--all` (or set
`BMUX_JS_TEST262_ALL=1`) for the full suite, ideally with `--release` (about 8
minutes). `BMUX_JS_GC_STRESS=16384` collects after every
16 KiB allocated, which turns a missing GC root into a failing test (the full
suite passes
under it).

## Conformance

Full run of the vendored subset (release build, `--all`), 30 213 tests after
excluding
features that are not implemented. The tables are Unicode 18.0.0 while the
vendored test262 commit generates
its RegExp property escape tests from Unicode 17 data (upstream has no Unicode
18 tests yet), so
89 of those fail on code points newly assigned in 18.0 (for example U+0558,
U+208F) and are
not in the baseline. Strict and sloppy modes must both pass where a test allows
both.

```text
built-ins/Array                                 3094 / 3094    100.0%
built-ins/ArrayBuffer                            193 / 193     100.0%
built-ins/AsyncDisposableStack                   104 / 104     100.0%
built-ins/AsyncIteratorPrototype                  13 / 13      100.0%
built-ins/Atomics                                227 / 227     100.0%
built-ins/BigInt                                  77 / 77      100.0%
built-ins/Boolean                                 51 / 51      100.0%
built-ins/DataView                               549 / 549     100.0%
built-ins/Date                                   606 / 606     100.0%
built-ins/DisposableStack                         93 / 93      100.0%
built-ins/Error                                   93 / 93      100.0%
built-ins/Function                               509 / 509     100.0%
built-ins/Iterator                               457 / 457     100.0%
built-ins/JSON                                   145 / 145     100.0%
built-ins/Map                                    174 / 174     100.0%
built-ins/Math                                   327 / 327     100.0%
built-ins/NativeErrors                            94 / 94      100.0%
built-ins/Number                                 340 / 340     100.0%
built-ins/Object                                3415 / 3415    100.0%
built-ins/Promise                                647 / 647     100.0%
built-ins/Proxy                                  310 / 310     100.0%
built-ins/Reflect                                153 / 153     100.0%
built-ins/RegExp                                1807 / 1897     95.3%
built-ins/Set                                    384 / 384     100.0%
built-ins/SharedArrayBuffer                      105 / 105     100.0%
built-ins/String                                1238 / 1238    100.0%
built-ins/SuppressedError                         22 / 22      100.0%
built-ins/Symbol                                  98 / 98      100.0%
built-ins/TypedArray                            1445 / 1445    100.0%
built-ins/TypedArrayConstructors                 736 / 736     100.0%
built-ins/Uint8Array                              68 / 68      100.0%
built-ins/WeakMap                                102 / 102     100.0%
built-ins/WeakSet                                 85 / 85      100.0%
intl402/Array                                      2 / 2       100.0%
intl402/BigInt                                    10 / 11       90.9%
intl402/Collator                                  63 / 66       95.5%
intl402/Date                                      12 / 12      100.0%
intl402/DateTimeFormat                           159 / 173      91.9%
intl402/DurationFormat                             0 / 1         0.0%
intl402/FallbackSymbol                             2 / 2       100.0%
intl402/Intl                                      59 / 59      100.0%
intl402/ListFormat                                76 / 81       93.8%
intl402/Number                                     7 / 7       100.0%
intl402/NumberFormat                             212 / 253      83.8%
intl402/PluralRules                               56 / 58       96.6%
intl402/RelativeTimeFormat                        73 / 80       91.2%
intl402/Segmenter                                 79 / 79      100.0%
intl402/String                                    19 / 19      100.0%
intl402/TypedArray                                 1 / 1       100.0%
intl402/constructors-string-and-single-element-array.js      1 / 1       100.0%
intl402/constructors-taint-Object-prototype-2.js      1 / 1       100.0%
intl402/constructors-taint-Object-prototype.js      1 / 1       100.0%
intl402/default-locale-is-canonicalized.js         1 / 1       100.0%
intl402/default-locale-is-supported.js             1 / 1       100.0%
intl402/fallback-locales-are-supported.js          1 / 1       100.0%
intl402/language-tags-canonicalized.js             1 / 1       100.0%
intl402/language-tags-invalid.js                   1 / 1       100.0%
intl402/language-tags-valid.js                     1 / 1       100.0%
intl402/language-tags-with-underscore.js           1 / 1       100.0%
intl402/supportedLocalesOf-consistent-with-resolvedOptions.js      1 / 1       100.0%
intl402/supportedLocalesOf-default-locale-and-zxx-locale.js      1 / 1       100.0%
intl402/supportedLocalesOf-duplicate-elements-removed.js      1 / 1       100.0%
intl402/supportedLocalesOf-empty-and-undefined.js      1 / 1       100.0%
intl402/supportedLocalesOf-locales-arg-coered-to-object.js      1 / 1       100.0%
intl402/supportedLocalesOf-locales-arg-empty-array.js      1 / 1       100.0%
intl402/supportedLocalesOf-returned-array-elements-are-not-frozen.js      1 / 1       100.0%
intl402/supportedLocalesOf-taint-Array-2.js        1 / 1       100.0%
intl402/supportedLocalesOf-taint-Array.js          1 / 1       100.0%
intl402/supportedLocalesOf-test-option-localeMatcher.js      1 / 1       100.0%
intl402/supportedLocalesOf-throws-if-element-not-string-or-object.js      1 / 1       100.0%
intl402/supportedLocalesOf-unicode-extensions-ignored.js      1 / 1       100.0%
language/arguments-object                        134 / 136      98.5%
language/asi                                     102 / 102     100.0%
language/block-scope                              74 / 74      100.0%
language/comments                                 52 / 52      100.0%
language/computed-property-names                  48 / 48      100.0%
language/destructuring                            19 / 19      100.0%
language/directive-prologue                       62 / 62      100.0%
language/eval-code                               203 / 203     100.0%
language/export                                    3 / 3       100.0%
language/expressions                            4885 / 4885    100.0%
language/function-code                           217 / 217     100.0%
language/future-reserved-words                    55 / 55      100.0%
language/global-code                              39 / 39      100.0%
language/identifier-resolution                    13 / 14       92.9%
language/identifiers                             268 / 268     100.0%
language/import                                    4 / 4       100.0%
language/keywords                                 25 / 25      100.0%
language/line-terminators                         41 / 41      100.0%
language/literals                                532 / 536      99.3%
language/module-code                             427 / 427     100.0%
language/punctuators                              11 / 11      100.0%
language/reserved-words                           27 / 27      100.0%
language/rest-parameters                          21 / 21      100.0%
language/source-text                               1 / 1       100.0%
language/statementList                            20 / 20      100.0%
language/statements                             3932 / 3932    100.0%
language/types                                   113 / 113     100.0%
language/white-space                              48 / 48      100.0%
staging/explicit-resource-management              53 / 53      100.0%
TOTAL                                          30042 / 30213    99.4%
```

Known gaps (failing categories):

- Intl (intl402, 845 of 918 in the default build; 886 with `intl-locales` and `intl-tzdb`,
  where the locale-specific tests have their data): locale data only for the built-in locales
  (no `en-IN`, `zh-Hant`, `sr`, ... ; tests for those fall back to `en`); calendars other than
  Gregorian (`chinese`, `dangi`, `islamic-*`; `relatedYear` / `yearName` parts); collations
  other than root (`de-u-co-phonebk`, Thai punctuation defaults); time zone display names
  beyond `UTC` and the North American abbreviations (long names fall back to `GMT±hh:mm`);
  numbering-system-specific decimal separators in dates; `DurationFormat`, `DisplayNames` and
  `Intl.Locale` (not vendored).

- Without `RuntimeOptions::can_block`, `Atomics.wait` returns `"timed-out"` at once (and throws for an
  unbounded wait). Tests that start other agents (`$262.agent`) are not vendored, and there is no
  `Atomics.waitAsync`.
- RegExp: only the Unicode 17 versus 18 property escape skew described above.
- Regular expression literals and `eval` source strings with lone surrogates (source text is
  handled as UTF-8, so lone surrogates become U+FFFD; this needs UTF-16 sources in the
  scanner).
- `arguments.callee.caller` (the legacy `caller` extension is not implemented;
  `Function.prototype.caller` throws as the spec's restricted property does), and a strict
  assignment to an undeclared global whose right-hand side creates it (the reference is
  resolved when the value is stored, as in V8 and SpiderMonkey).
- Symbols are never freed (`Symbol()` in a loop grows the atom table), and freed atoms and
  shapes keep a small tombstone because ids are never reused.

## Memory: names and shapes

String atoms first interned from runtime strings (computed member keys,
`JSON.parse` keys,
`Object.defineProperty` with a built key) are collectable: every fourth
collection frees those
that no live object has as a key, together with hidden-class shapes that no live
object (or
descendant shape) uses. Atoms used by compiled code, the host and symbols are
pinned. Freed ids
are never handed out again, so an inline cache that still names a freed shape
just misses and a
stale atom id can never come to mean a different string. `Runtime::name_counts`
reports the live
counts.

## Memory: lazy compilation and layout

Scripts, modules, eval code and `Function` bodies are parsed with
`ParseOptions::lazy`: once a
nested function (not a class element and not one containing a direct `eval` or
`with`) has
been parsed and checked, its parameters and body are dropped and an
`ast::LazyFunction` keeps
the offset to parse it again, the parser context around it, its `length`, the
names it and its
nested functions reference from outside (names it declares itself excluded) and
where its
nested lazy functions' skip records are, so no more than the functions still
open are ever
held as syntax trees. Each lazy function writes a skip record (`parser::skip`:
its header and
references as LEB128 numbers plus a fixed trailer) into the arena's skip buffer
when it closes,
after those of the functions nested in it, so a function's skip data is the byte
range its
nested functions wrote. The compiler turns such a function into placeholder code
(`bytecode::LazyCode`) that records how each outward name resolves at that point
(`OuterNames`: environment hops and slot, global, dynamic or import) and keeps a
copy of its
skip data (`LazyCode::skip`, taken by the first call); the first call parses the
function
again, skipping each nested lazy function by its record (found by walking the
bytes backwards,
read only when the parse reaches it; damaged bytes parse it instead) rather than
parsing it,
compiles it with those resolutions and keeps the result
for every closure of the same code. Mermaid's 2.9 MB bundle used to peak at
about 120 MB of
syntax tree; checking it now peaks at 46 MB of resident memory in all.

Cells live in the cell space (`heap::space`, the only code that touches cell
memory, with its
safety invariants documented there). The space reserves one 32 GiB range of
address space per
runtime (a `bmux_vmem` cage; no memory is charged until committed) and commits
256 KiB regions
of it as the heap grows. A `Gc` is the cell's offset from the cage base in
8-byte units, so a
dereference is `base + gc * 8`, with no table lookup and no bounds check. Each
cell is an 8-byte
header (a kind word, which later becomes the shape, and a flags word with the
mark bit, or the
next free cell while the cell is free) followed by its payload, rounded to 8
bytes: an object
cell is 56 bytes before its inline slots (the hidden class and the extensible /
prototype /
private flags share one word, a slot vector is a pointer and two 32-bit counts
with no cell
handle, element storage is one tagged word, private elements are named
properties keyed by their
private names with a private attribute that key enumeration skips, rare object
kinds are boxed, common kind payloads follow the inline slots) and an
environment cell 56 before its bindings. Size classes run in steps
of 8 bytes to 128 and four steps per doubling to 2 KiB; each region holds one
class back to back,
and larger cells get a span of whole regions. Allocation pops the class's free
list (threaded
through free cells' headers) or bumps through the class's current region; a new
region comes
from the class's pool of empty committed regions, then from its decommitted
regions, then from
the never-used frontier. A region keeps its size class for the life of the heap
(and a large
span's first region stays a span start), so even a stale handle lands on a cell
boundary and
reads as free rather than into the middle of a cell.

The sweep drops and frees unmarked cells and rebuilds the free lists; regions it
leaves empty
join their class's pool, and only the pooled memory beyond a retention budget (a
quarter of the
live size, at least 4 MiB) is decommitted and returned to the system at once (a
lazy
`MADV_FREE` decommit was measured first: its pages stay in the resident set
until the kernel
needs them, so freed garbage counted against the peak). Dropping a runtime
unmaps its
whole cage. Debug builds and GC-stress runs
(`RuntimeOptions::protect_uncommitted_heap`, which
the test262 runner sets under `BMUX_JS_GC_STRESS`) keep uncommitted memory
inaccessible and
return every empty region at each collection, so a stale handle into a freed
region faults.
When the system refuses 32 GiB of address space (32-bit targets, address-space
limits) the cage
shrinks by fourths to as little as 64 MiB; without virtual memory (WebAssembly)
it is 256 MiB
allocated up front. A heap that comes within an eighth of its cage collects and,
if still that
full, stops the script with the heap-limit termination. Collections are paced by
the
generational rules below (a young generation of at least 256 KiB). Survivors'
slot and element
vectors are shrunk to fit during the sweep once they have survived a collection
before (a young
survivor is often still growing, or about to die; the header's second flag bit
records it).

## Code cache

`code_cache` serializes compiled scripts and modules (with their static module
records) to
bytes any runtime can load without parsing or compiling: names travel as a
string table that is
interned on load (and a function's name table is rebuilt from it), instruction
bytes are copied as
they are and checked by the bytecode verifier before anything runs, inline
caches start
unallocated, and bytes from another format version (`VERSION`) are rejected.
`Runtime::eval_script_keeping_bytes` / `eval_script_bytes` and the
`ModuleCodeCache` hook expose
it; `Runtime::set_script_code_cache` and `set_module_code_cache` let the runtime
look scripts and
modules up itself. Lazily compiled functions are written as their compiled code
once compiled and
as placeholders before, and code offered to a cache is offered again when the
runtime is dropped
if functions in it were compiled since, so a warm load starts with what the
previous one ran
compiled. `bmux_web_api`'s `BmuxJsEngine` keeps a process-wide LRU (sources of
16 KiB and more,
192 MiB at most) shared in shape with its QuickJS bytecode cache.

Bytes loaded from a cache's shared buffer (`deserialize_shared`, which
`eval_script` and module
loading use) are checked once per process, not once per runtime: a body's checks
depend on its
bytes alone, so the process keeps, per buffer (by address, held weakly so the
address cannot be
reused while the entry lives) and body offset, what each body was checked to be
(the verifier's
verdict, the environments its code reaches around its closures, its instruction
and position
bytes). Later loads in any runtime decode only what is theirs (names as their
own atoms,
constants, nested placeholders), compare the name table's length and every
constant's kind
with what was checked, and run the same instruction bytes (`Body.code` and
`Positions` are
`Arc<[u8]>`). Bytes that fail a check are never recorded, and the
bytecode-mutation fuzzer loads
every damaged buffer both on its own and as a cache's in two runtimes. The
runtime makes the
buffer it offers (`ModuleCodeCache::store_blob`; `bmux_web_api`'s cache keeps it
as given), and
bodies it writes again from checked shared bytes (copied as they were, or from
code decoded
from them) are recorded as checked for the new buffer, so a re-offer costs the
next runtime
only the checks of what was compiled since. The verifier's linear pass also
finds the
environment needs: until the first environment push each access is a need as it
stands, and
from there it follows the environment chain in code order (jumps and handlers
passed so far
lead to their targets), handing the function to the path-by-path scope analysis
only when a
backward jump reaches an instruction nothing led to before or the chains
disagree. Names stay
per runtime (only the prelude's would all be frozen-base atoms), so page scripts
share their
code too.

### Shared code trees

Compiled code is shared by every runtime of the process that can run it.
`bytecode::Code` is
immutable and `Send + Sync`: its constants (strings are `Arc`s whose remembered
atom is tagged
with the runtime that stored it, so another runtime's entry is a miss; ids are
never reused),
its nested functions and placeholders, and the bodies decoded for them. What a
runtime keeps of
its own is in `FunctionCode`, its instance of a `Code`, which closures and
frames hold through
`Rc` (calls never touch an atomic count): inline caches, slack tracking, and its
instances of
the functions nested in the code (made on first use, so every closure of one
function shares
its caches). The fields calls read (registers, flags, the instructions and
names) are copied
into the instance, one load from a frame's code. An instance is 80 bytes (a
96-byte allocation
with its counts): the caches and the nested slots are behind thin pointers.

Most functions a page defines never run, and those get no instance: a closure of
a function
no call ran names it by the instance of the function its code is nested in and
the constant's
index (in the closure's padding; `object::Closure`, `ClosureCode`). The first
call makes the
function's instance in that slot and keeps it in the closure; later closures of
the function
get the instance at once. A placeholder's instance takes the body the runtime
decoded or
compiled in place (`FunctionCode::take_body`): it then reads as the body, with
no second
instance. Realm images name such a closure by its parent's path and the index,
and copies
restore it the same way (`code_paths::closure_at`).

A placeholder's body in code-cache bytes is decoded once per process
(`LazyCode::decode`):
runtimes on any thread that race decode it each, the first stored is kept, and
no lock is held
while decoding, so a failed (or panicking) decode leaves the slot empty. Each
runtime still
checks its first closure's environments against what the body needs. A body
compiled from
source holds the compiling runtime's atoms and stays its own.

A load of shared bytes runs the tree an earlier load of the same buffer made,
while that tree
lives, when its names intern to the same atom ids: ids below the frozen atom
base mean the same
in every runtime, and ids after it match when the runtime interned the same
texts in the same
order, as copies of a realm image do and as documents of the same page usually
do
(`code_cache::shared_tree_loads` counts them). Other loads decode a tree of
their own (the
latest four that live serve later loads). Realm images keep the code their
latest copy loaded,
so a copy made after earlier documents closed skips decoding the prelude's
bodies.

Scripts' trees outlive their runtimes in the script code cache. On every load
the runtime hands
the cache the tree it runs (`ModuleCodeCache::keep_code`, a
`code_cache::KeptCode`), which the
cache keeps with the bytes, counts against its bound and drops with them;
`KeptCode::bytes` is
what the allocations take, allocator rounding included, with what the bytes'
bodies were checked
to be. A tree grows while runtimes decode more of it, so a closing runtime tells
the cache to
count again (`ModuleCodeCache::code_grew`). The process's table of a buffer's
checked bodies
goes with the last hold on it (`BlobTable`), so an evicted entry frees its
memory at once.

A string constant remembers the atom of one runtime. When documents run one tree
at once they
would take that word from each other and hash the string again on every load of
the constant, so
a runtime that finds another's keeps the atom in a small table of its own
(`Runtime::const_atoms`, 128 entries by the string's address, made when first
needed).

Measured (`bench_engines --phases --nth 5`, the second copy of the definitions
image, and
`--documents-child`, documents open at once): a steady-state blank document went
from 12.5 M
to 8.7 M instructions (react 36.8 to 32.9, preact 18.4 to 14.6, vue 51.0 to
47.4, router 34.7
to 30.8); 20 documents open at once grew the resident set by 31 MiB instead of
39 (blank), 46
instead of 63 (react) and 438 instead of 582 (mermaid, QuickJS 777). A cold page
(nothing to
share) costs 0.1–0.3% more instructions and up to 1.2% more allocator calls.
Before closures
of functions never run went without instances, it paid 2–5% more allocator
calls for them
(mermaid +5%: 16 K instances, 13.5 K of them placeholders never called).

### Realm images (Track J5)

The first runtime on a frozen atom base (`RuntimeOptions::atom_base`) builds its
realm and
captures it as the process's realm image for that base (`runtime/image.rs`):
after a full
collection with its sweep finished, the heap's regions are kept as they are, at
the same region
indices so cell handles need no rewriting (`heap/image.rs`,
`Space::export_regions`), with the
runtime state that describes the realm (shapes, intrinsics, global lexical
bindings, lazy
builtins, the atoms' string cells, the `RegExp` fast-path state). Later runtimes
on that base
copy the regions into a fresh cage (`Space::adopt_image`), rewrite the raw
addresses into the
old cage (slot vectors, accessor pairs, kind payloads, environment bindings) and
write every
field that owns memory outside the cage fresh (`OwnedField`: dictionary
properties, element
buffers, native functions' captured values, closures' class elements, `Map` /
`Set` /
`WeakMap` / `WeakSet` entries, `WeakRef` targets, finalization registries'
cells, bound
arguments, promise reactions, regular expressions compiled again from source and
flags),
never dropping the copied bits; a panic before the last one is written forgets
the copied
cells (a failed restore leaks instead of freeing what is not its own). Restored
cells are old
and immortal: never swept, traced as roots by major collections, their writes
recorded by the
barrier. A copy's weak containers from the image are its own, so what its own
objects key or
target is traced as ephemerons, cleared and finalized as anywhere (referents
that are image
cells never die). Capture declines a realm holding anything else that owns
memory outside
the cage (host closures, generators, buffers, `Intl` objects, iterator state,
errors with a
stack, `BigInt`s), a host weak table that is not empty or pending finalizers,
and its runtime
then simply builds its realm
as before; `Runtime::realm_image_declines` lists every reason with its count of
cells.
`RuntimeOptions::realm_image = false` turns copying off. A bare realm is some
500 cells (128
builtin functions, the rest made on first use). Image cells are never freed in a
copy: they
are roots of every major collection (their sizes, outside memory included, count
toward its
live bytes and the heap bound), a `WeakRef` to one never clears, and the image's
free cells
and empty regions stay as they were (their address space is not reused). A
capture that
declines is remembered for its base, so later runtimes on it build their realm
without
trying again. The runtime's state is checked before the capture's full
collection, its cells
after it (what they are is only known once garbage is gone) and before any
region bytes are
copied.

Script images. A realm can also be captured after scripts ran, when their code
came from
code-cache bytes (`Runtime::capture_realm_image`, then
`Runtime::from_realm_image`, which
returns `None` when the bytes do not load to functions that fit): the web
platform's prelude
definitions are the case it is for. A closure's code is named by its path in the
tree of
functions its script's bytes load to (the constant index at each level, through
compiled
bodies, `runtime/code_paths.rs`), not by address, so an image never holds code.
The capture
writes each script's bytes again from its tree (as a runtime's offer when it
drops), so they
hold every body compiled so far, from source too, and paths go through all of
them; the
bytes also go to the scripts' code caches. Each copy loads the bytes (the image
keeps them,
and the copy keeps the loaded trees for its life) and points its closures at the
placeholders at those paths, which decode on their first call as any loaded
function does.
With a script code cache (`Runtime::from_realm_image_with_cache`) a copy loads
the cache's
latest bytes for each source instead when they fit (bodies compiled since come
compiled) and
offers them again when it drops. Function bodies a path goes through (to an
environment's
layout, or to a closure made inside a body) are decoded when copying, and each
image closure
of such a placeholder is checked then against what the body needs from its
environment, as
its first call would have. Template objects (the per-site cache, keyed by code
address) are
kept by path and cached again for the copy's code. A copy can be captured again.
Capture
declines code that is not in the tree (`eval`, `Function`), host closures,
generators and
pending jobs; the host's rooted values and realm data are its own (cell handles
mean the same
cells in a copy, so it roots them again and sets its data; `bmux_web_api` does
both for the
prelude's definitions). What the host put in cells (host functions' identities,
host
objects' classes and slots) is copied verbatim into copies on any thread, so it
must mean the
same in every runtime of the process. The image records each closure's place in
the source
and kind, and a copy whose bytes lead a path to another function is refused. A
capture whose
own collection made finalization cleanups due declines (the runtime runs them; a
copy never
would). Not carried into copies: pending jobs (capture needs none), the
rejections tracked
for the host (a copy starts with none), and compiled regular expressions (each
copy compiles
its image's again, eagerly).

Offers while a runtime lives (`runtime/offers.rs`). A runtime offers a script's
code again
when it drops, if functions in it were compiled from source since it loaded.
`Runtime::offer_compiled_code(min_bytes)` does it while the runtime lives, once
that much source
was compiled since its last offer, and clears the marks, so the drop writes only
what is
compiled after (the bytes are written while the heap lives, so the peak can grow
by them). The
other side: before compiling from source a body its bytes lack, a runtime asks
the script's
cache for later bytes of the source (`ModuleCodeCache::latest`, answered by the
cache's shared
copy of the source; `None` by default, then it compiles) and decodes the body
from them: they
load to the same tree, so the function is found by its path; it must have the
placeholder's
span, and is verified and checked against the closure's environment as any
decoded body.

Paths keep the image independent of where a runtime's code lives. Copies share
their scripts'
code (see "Shared code trees"): a path resolves to the copy's instance of the
shared function,
and a body one copy decoded serves the next. Page scripts an image cannot hold
(they read their
document) are shared between documents open at once, and the code cache keeps
their trees for
documents opened later (see "Shared code trees").

## Bytecode (Track J2)

The compiler emits the in-memory `Instr` enum through `emit` / `here` / `patch`
/
`mark_position`, with jump targets and exception handler ranges as instruction
indices. At the
end of each function the encoder (`bytecode::encode`) turns that list into the
byte stream the
interpreter runs (`FunctionCode::code`):

- One opcode byte, then the operands. Operators and flags are folded into the opcode
  (`Bin { op: Add, .. }`, each `Un` operator and each `JmpCmp` operator and branch sense have
  opcodes of their own), so `a + b` is four bytes.
- Registers, counts, indices, immediates and jump offsets take one byte. A `Wide` prefix makes
  the next instruction's scaled operands two bytes, `ExtraWide` four. Environment slots take
  two bytes even in a narrow instruction (large scopes have hundreds of bindings). Jumps are
  relative to the instruction's first byte, and their widths are found by relaxation.
- Superinstructions, picked from executed instruction pairs on the JS workloads (the page
  gates run little bytecode: react-todomvc about 380 K instructions a cold run): `GetThisProp`
  (`this.name`, about 4% of executed pairs, 18% on deltablue) and `BinImm` (`a op 12` with an
  integer literal that fits two bytes, which stay two bytes in a narrow instruction; 16
  operators, about 4% of pairs). `JmpCmp` and `JmpStrictEq` already fuse compare-and-branch.
- Names are indices into a per-function name table (`FunctionCode::names`), inline cache sites
  are numbered per kind, and handler ranges and source positions are byte offsets (positions
  are delta-encoded bytes, `Positions`).

The instruction set and its encoding come from one macro (`define_instrs`): each
field's type
names its operand kind (`Reg`, `OptReg`, `RegBlock`, `Label`, `NameIx`,
`ConstIx`, `IcIx`,
`Slot16`, immediates, folded operators).

The verifier (`bytecode::verify`) checks code before it runs:

- every instruction decodes;
- register operands, and the register blocks an instruction uses (call arguments, `Concat`
  operands, the second register of a pair), lie below the frame's register count;
- names, constants and inline cache sites exist, and constants have the kind the instruction
  expects;
- jump and handler targets are instruction starts;
- the last instruction cannot fall through;
- every environment access names an existing environment and slot (`ScopeCheck` follows every
  path, tracking the environments the function pushes and pops, including at exception
  handlers; accesses past the function's own environments become needs that every
  `NewClosure` / `CreateClass` site must meet, up to the script, which has no environment
  around it, or the module, whose record sizes its environment). Code compiled later from a
  code cache's placeholders is checked against its closure's real environment chain.

It runs on everything the code cache loads and, in debug builds, on everything
the compiler
emits (in release builds it would cost about 1% of a cold react run). The
dispatch loop relies
on it: it decodes operands and reads and writes registers without bounds checks.
A frame's
`pc` is always an instruction start (the entry, the end of a decoded
instruction, or a
verified jump or handler target), and the stack holds the top frame's registers
while it runs.
`fuzz_differential --mode bytecode-mutation` (see "Fuzzing") damages code-cache
bytes to test
both: 316 352 damaged loads (88 127 accepted and run) crashed nothing.

The dispatch loop matches on the opcode byte. Each fast path decodes its
instruction from a
constant opcode, so decoding folds into a few byte loads, with arms per operator
for the
arithmetic, comparison and compare-and-branch opcodes. Wide forms of the common
instructions
(moves, constants, environment access, jumps) have fast paths too; every other
instruction,
wide or not, and every fast path's miss go to `exec_slow`, which gets the
decoded `Instr`.
An earlier version expanded every fast path for both operand widths; the doubled
loop made
the narrow paths slower (property-access +8%) through register pressure.

Inline caches (`Feedback`) are allocated when a function is warm, as one
exact-size array: a
property-site entry, then a global-site entry per site. Before that sites record
nothing, and
each would-be recording counts toward a budget of one more than the number of
sites: a
function's second run allocates them, and code that runs once never does.
Against allocating
them at once this costs 0.2% of a cold react run's instructions and saves a
quarter of their
memory.

`bytecode::stats` counts compiled code process-wide (functions, instructions,
bytes, wide
instructions, the tables, the inline caches, placeholders of functions not
compiled yet); the
benches' `--metrics` print them as `CODE` rows.

Registers are allocated in one pass, as a stack: temporaries take the lowest
free register and
are released when their expression is done, and an expression compiles into the
destination
its consumer names. Operands read a local's own register instead of a copy
whenever nothing
evaluated before the read can assign it (`stable_local`, conservatively through
`assigns`):
callees, call receivers, `new` targets, member-store objects and keys, returned
values,
object literal values and values stored to other bindings. `let` / `const`
initializers,
`for-in` keys of `var` targets and named destructuring targets write straight
into the
binding (a `var` only from an initializer that writes its register last, so a
`catch` still
sees the old value if it throws), object literals build in place, and `&&` /
`||` in
conditions jump on each operand (pending jumps are chained through their target
fields).
Call arguments stay one contiguous block above every live register. On a cold
react-todomvc
run this took executed bytecode instructions from 438 127 to 396 790 and `Mov`
from 15.8% to
10.5% of them; nearly all remaining moves copy arguments into the block. The
counts come from
`bench_engines --scripts <page>` built with `script-profile`, which prints
executed
instructions and instruction pairs.

### Track J2 progress

J0 against the baseline before the track (one cold run; pages, then workloads):

| step                                                                                                       | pages, instructions                                  | workloads, instructions                                                                                                                                                                         | react compiled code                                                                            |
| ---------------------------------------------------------------------------------------------------------- | ---------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| before                                                                                                     |                                                      |                                                                                                                                                                                                 | 50 136 instructions × 16 bytes, a 24-byte cache entry per site from the start                  |
| 1. encoding, verifier, lazy feedback                                                                       | -1.3% (virtual-list) to +1.0% (router); react +0.65% | navier-stokes -27%, crypto -19%, richards -9%, arrays -8%, string-ops -7.7%, deltablue -6.8%, closures -6.2%, raytrace -5.4%, property-access -3.6%, hooks -2.8%; classes +0.4%, markdown +0.2% | 185 KiB of instructions (3.78 bytes each, 8% wide), 357 KiB of tables, 63 KiB of inline caches |
| 2. (so far) DefineNamed, accessor and constructor frames in the loop, plain instanceof and array iteration | -6.4% (virtual-list) to -0.3% (d3); react -1.1%      | splay -17.6%, hooks -11.0%, property-access -10.8%, markdown -7.8%, array-functional -1.9%, json -1.8%, raytrace -1.7%, classes -0.7%                                                           |                                                                                                |

Allocator calls moved by under 0.7% everywhere. The pages' remaining cost is the
encoder (about
2% of a cold react run's instructions, against 0.1% for the old `finish_fn`),
which the faster
loop pays back on everything but the shortest pages.

What the compiled code is made of on react-todomvc: 1 191 compiled functions,
whose records
(about 190 bytes each, with their constants, names, handlers and positions) are
the 357 KiB of
tables, and 1 061 placeholders of functions never called (509 KiB: the record
plus the lazy
compilation data). String constants repeated across a script's functions on this
tree (react-dom 1 249 for 713
distinct texts, mermaid 34 175 for 16 465); the compiler's per-compilation
string pool (Track J2
front end) shares their storage.

Mermaid's instructions average 5.1 bytes, because half of them are wide:
functions with up to
1 005 registers, constant pools past 255 entries, and integers past ±127.

Milestone 2 so far (against the baselines after milestone 1): `DefineNamed`
defines an object
literal's named properties through a shape-transition cache (no key register, no
interning);
super constructors and cached bytecode getters and setters (`IcKind::Setter`,
`Ret::Discard`)
run their frames in the dispatch loop; `instanceof` reads a function's default
`@@hasInstance`
and `prototype` from their shapes; and `GetIterator` makes an array's iterator
directly while
`Array.prototype[@@iterator]`, the array iterators' `next` and the array itself
are unchanged
(checked by identity on each use rather than through invalidated protector
cells). Instructions
are not rewritten in place: the code bytes stay read-only and shareable between
runtimes, and
specialization lives in the feedback. Two experiments were dropped by
measurement: a dispatch
loop borrowing its code without a reference count (closures -1%, navier-stokes
+3.6% through
code layout) and, in milestone 1, fast paths expanded for both operand widths.

Not done yet from the track: quickening of calls and arithmetic, protectors
(milestone 2), further superinstructions and leaner frames (milestone 3).

The int32 tag (small integers as their own `Val` tag, as QuickJS and V8 have)
was measured
and not adopted for now. The instructions it could save are the
number-to-integer
conversions: `ToInt32` for bitwise operators and the `f64` to `u32` check of
element keys.
They are 5.9% of crypto (248 M of `to_int32`, 171 M of key checks in 7.1 G),
2.9% of
navier-stokes (key checks), 1.1% of arrays, 0.7% of richards and none of
raytrace
(callgrind, per source line). An integer tag still checks and extracts, so about
half of
that would go: about 3% on crypto and 1.5% on navier-stokes. Meanwhile every
numeric fast
path would gain an integer-or-double dispatch and overflow-checked integer
forms, which
costs the double-heavy workloads (navier-stokes, raytrace), and every
`Val::as_number`
user would change. Revisit if bitwise-heavy code becomes a target; compressed
integer
element storage gets most of the element-key benefit without a tag.

## Measurement (Track J0)

Wall time on the shared development machine moves by tens of percent between
runs, so the
performance plan's steps are judged on counts that barely move: user-space
instructions retired
(a `perf_event_open` counter, inherited by the document's worker thread) and
allocator calls (a
counting global allocator, `bmux_bench::allocations`), both for one cold run in
a fresh process,
plus the growth of the peak and private resident set and collection pauses (a
process-wide
observer, `heap::set_collection_observer`). Wall time is reported, never gated
on.

```sh
# JavaScript workloads (bmux_web_api): metrics, baseline check, baseline update
cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --metrics [--engine quickjs]
cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --check-baseline
cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --update-baseline
# page gates (bmux_html): the same three modes
cargo test --release -p bmux_html --features native,bmux_js --test bench_engines -- --check-baseline
# the whole comparison set: wall time and peak on every available engine
scripts/bench-js-engines.sh cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --compare
# a cold page profile grouped by subsystem (perf; symbols need the `profiling` profile)
scripts/bench-js-engines.sh cargo test --profile profiling -p bmux_html --features native,bmux_js --test bench_engines -- --profile react-todomvc
# who owns each page's peak memory (not a gate; without `peak-sites`, or with `--no-stacks`,
# the resident set alone)
cargo test --profile profiling -p bmux_html --features native,bmux_js,peak-sites --test bench_engines -- --peak-sites [--filter mermaid]
```

`--peak-sites` runs each page cold in a fresh process and prints the resident
set at its
sampled peak by mapping (the cell heap's cage, `malloc`'s memory, stacks, the
executable's
pages), the executable's mapped pages by section, crate and module
(`/proc/self/pagemap` against its
symbol table), and the live Rust heap at its own peak by owner: every allocation
records its
call stack (`bmux_bench::allocation_sites`, glibc `backtrace`, through the
bench's
`SiteAllocator`, installed only with the `peak-sites` feature so the gates'
counting allocator
stays as it was), and each
site is folded to its first frame outside the allocator, the standard library
and collection
crates. Run it with `--features native,quickjs` for QuickJS's numbers in the
same shape (its C
heap shows up as `malloc` slack, since only Rust allocations are tracked).

`--check-baseline` fails when a workload's instructions or allocator calls
exceed the committed
baseline (`bmux_web_api/tests/bench/baseline-bmux_js.txt`,
`bmux_html/tests/bench/baseline-bmux_js.txt`)
by more than 3%; both counts repeat to within 0.01% between runs. A step that
improves them
rewrites the baseline with `--update-baseline` in the same commit. Allocator
calls count Rust
allocations only, so they are meaningful for `bmux_js` (QuickJS allocates
through C `malloc`;
its page numbers below are the DOM and layout share alone). Wall-time and
profile runs turn the
counting off (`bmux_bench::allocations::set_counting`), since it taxes the
engine that allocates
more.

`scripts/bench-js-engines.sh` runs a command with the comparison engines pinned
through the
flake's nixpkgs: `node --jitless` (V8's Ignition), QuickJS-ng and Boa, plus
`perf`. Hermes and
JavaScriptCore are not packaged; build them locally and set `BMUX_BENCH_HERMES`
/
`BMUX_BENCH_JSC` (`jsc` runs with `--useJIT=false`). External engines run each
workload from a
generated script that times the evaluation itself; their peak is the maximum
resident set minus
that of an empty script. The profile records twenty cold runs in fresh processes
and adds up
their samples (this kernel caps sampling at 1 kHz, about a hundred samples per
cold react run).

The workloads cover the shapes the plan lists: JSON-heavy (`json`),
string-building
(`string-ops`), closure-heavy (`closures`, and `hooks`: React-hooks style
renders), class-heavy
(`classes`), array-functional (`array-functional`), regexp-heavy (`regexp`, and
`markdown`: a
regexp-driven markdown renderer), and DOM-heavy pages (the TodoMVC apps and
`virtual-list`, a
20 000-record scroller with a recycled row pool).

### Baseline (2026-12-21, before Track J1)

Page gates, one cold run (`bmux_html` `--metrics`):

| workload       | bmux_js instructions (M) | QuickJS instructions (M) | ratio | bmux_js allocator calls | bmux_js peak KiB | QuickJS peak KiB | collections | GC median / max ms |
| -------------- | -----------------------: | -----------------------: | ----: | ----------------------: | ---------------: | ---------------: | ----------: | -----------------: |
| react-todomvc  |                    834.4 |                    358.2 | 2.33x |                 642 301 |           14 744 |           12 256 |           2 |      0.8–1.3 / 1.3 |
| preact-todomvc |                    464.1 |                    203.9 | 2.28x |                 367 702 |           12 632 |            9 820 |           1 |            0.5–0.8 |
| vue-todomvc    |                    816.9 |                    338.9 | 2.41x |                 650 855 |           15 180 |           13 480 |           1 |            0.8–1.9 |
| router         |                    725.7 |                    294.1 | 2.47x |                 574 675 |           14 640 |           12 244 |           1 |            0.7–1.4 |
| virtual-list   |                  3 331.3 |                  1 852.8 | 1.80x |               1 932 463 |           24 152 |           20 928 |          10 |  3.3–4.8 / 4.8–6.3 |
| chart.js       |                  2 753.3 |                  1 373.3 | 2.00x |               1 664 076 |           30 296 |           27 552 |          20 |  0.7–1.9 / 1.0–2.6 |
| d3             |                    996.7 |                    475.3 | 2.10x |                 843 381 |           28 436 |           27 488 |           1 |            0.5–1.0 |
| mermaid        |                 10 703.5 |                  5 567.5 | 1.92x |               5 657 885 |           77 164 |          100 284 |           6 | 1.6–2.7 / 8.8–10.8 |

(QuickJS's Rust-side allocator calls for comparison: react 66 989, mermaid 121
639. Pause
ranges are over three runs on the loaded machine.)

JavaScript workloads, engine creation plus one cold evaluation (`bmux_web_api`
`--metrics`):

| workload          | instructions (M) | allocator calls | allocated MiB | peak KiB | collections | GC median / max ms |
| ----------------- | ---------------: | --------------: | ------------: | -------: | ----------: | -----------------: |
| startup           |              2.3 |           4 870 |           0.5 |    1 680 |           0 |                    |
| richards          |          5 490.1 |          18 246 |           1.6 |    2 364 |           0 |                    |
| deltablue         |          3 810.2 |         173 677 |           9.4 |    3 280 |          13 |        0.28 / 0.53 |
| crypto            |         12 965.5 |         534 911 |         106.2 |    3 508 |          61 |        0.28 / 0.59 |
| raytrace          |          7 690.4 |       1 744 632 |          88.5 |    3 052 |         174 |        0.21 / 0.52 |
| navier-stokes     |         19 292.4 |          13 871 |           2.6 |    2 596 |           0 |                    |
| splay             |         18 219.3 |      10 769 633 |         559.2 |   94 140 |          15 |           66 / 103 |
| regexp            |          5 883.8 |       6 813 336 |         277.7 |    6 392 |          12 |        0.79 / 1.55 |
| json              |          2 447.4 |       3 321 011 |         158.7 |   20 908 |           4 |          5.6 / 8.0 |
| string-ops        |          2 286.0 |       1 178 816 |         102.0 |   10 240 |           1 |                1.3 |
| closures          |          2 947.0 |          18 145 |          17.5 |    3 176 |           5 |        0.18 / 0.24 |
| hooks             |          5 026.0 |       2 451 822 |          94.2 |    4 084 |         185 |        0.47 / 1.41 |
| classes           |          3 690.1 |       1 448 315 |          51.1 |    4 236 |          31 |        0.48 / 0.96 |
| array-functional  |          3 736.3 |       1 256 767 |         131.3 |    7 808 |          11 |        1.04 / 1.40 |
| markdown          |         11 594.6 |      15 560 673 |         708.5 |   12 036 |          25 |          2.1 / 2.5 |
| property-access   |          3 141.6 |         124 506 |           7.6 |    6 904 |           2 |               0.65 |
| arrays            |          6 474.3 |       3 342 300 |          43.5 |    6 380 |           4 |        0.27 / 0.33 |
| compile-react-dom |            289.5 |         255 861 |          14.5 |    3 136 |           0 |                    |
| compile-vue       |            383.1 |         353 425 |          20.5 |    4 136 |           0 |                    |
| compile-mermaid   |          8 880.2 |       6 683 074 |         384.2 |   43 880 |           0 |                    |

The comparison set (`--compare`, best of three, each cell best ms / peak KiB
growth; node 22.23,
QuickJS-ng 0.17, Boa 0.22; one session on the loaded machine):

| workload          | bmux_js        | QuickJS (rquickjs) | node --jitless | QuickJS-ng    | Boa              |
| ----------------- | -------------- | ------------------ | -------------- | ------------- | ---------------- |
| richards          | 384 / 2 628    | 254 / 1 668        | 112 / 780      | 280 / 280     | 1 560 / 3 736    |
| deltablue         | 280 / 3 584    | 194 / 1 728        | 88 / 2 264     | 225 / 536     | 1 291 / 4 488    |
| crypto            | 930 / 4 004    | 441 / 2 056        | 292 / 3 704    | 773 / 796     | 4 268 / 5 040    |
| raytrace          | 580 / 3 336    | 396 / 1 720        | 188 / 2 428    | 378 / 284     | 2 452 / 4 032    |
| navier-stokes     | 1 139 / 2 784  | 836 / 2 236        | 753 / 5 496    | 1 256 / 1 564 | 6 641 / 3 292    |
| splay             | 2 190 / 96 672 | 832 / 40 316       | 404 / 118 912  | 924 / 37 916  | 6 254 / 62 092   |
| regexp            | 413 / 7 284    | 109 / 2 432        | 43 / 5 196     | 120 / 1 316   | 637 / 5 896      |
| json              | 190 / 21 860   | 173 / 14 436       | 116 / 28 148   | 161 / 12 292  | 1 046 / 69 104   |
| string-ops        | 179 / 10 352   | 63 / 2 968         | 39 / 14 760    | 74 / 1 768    | 2 238 / 12 756   |
| closures          | 209 / 3 776    | 71 / 2 620         | 40 / 3 044     | 120 / 1 632   | 787 / 4 336      |
| hooks             | 407 / 4 364    | 209 / 1 996        | 80 / 4 824     | 281 / 744     | 1 550 / 4 132    |
| classes           | 364 / 4 484    | 147 / 1 920        | 71 / 4 708     | 183 / 744     | 1 166 / 8 500    |
| array-functional  | 345 / 8 376    | 157 / 4 736        | 58 / 10 336    | 172 / 4 072   | 1 253 / 9 248    |
| markdown          | 1 082 / 12 916 | 259 / 3 704        | 51 / 9 148     | 304 / 2 552   | 6 362 / 9 612    |
| property-access   | 294 / 7 376    | 130 / 6 016        | 88 / 7 296     | 187 / 4 328   | 858 / 6 336      |
| arrays            | 610 / 7 320    | 239 / 8 564        | 172 / 25 240   | 447 / 7 476   | 1 723 / 7 104    |
| compile-react-dom | 44 / 3 704     | 12 / 3 560         | 3 / 1 348      | 13 / 2 128    | 94 / 21 228      |
| compile-vue       | 48 / 4 720     | 19 / 4 220         | 6 / 1 508      | 19 / 2 792    | 121 / 24 696     |
| compile-mermaid   | 1 192 / 45 936 | 728 / 66 772       | 120 / 53 560   | 763 / 67 296  | 10 993 / 377 900 |

The external engines' peaks subtract an empty script's resident set, so their
small-workload
peaks are near zero and not comparable with the in-process growth of bmux_js and
QuickJS. Node's compile numbers reflect V8's lazy preparsing.

J1's exit criteria against this baseline: allocator calls per cold react run 642
K → under
20 K; splay at or below QuickJS in time (2.6x today) and peak (2.4x); page peak
at or below
QuickJS (react 1.20x, mermaid already 0.77x); mermaid collection pauses median
under 1 ms
(1.6–2.7 ms today) and longest under 5 ms (8.8–10.8 ms).

### Track J1 progress

Each step's J0 numbers (one cold run; the page row is react-todomvc, pauses are
mermaid's):

| step                                                                                                                                                                                               | react instructions (M) | react allocator calls | react peak KiB | splay ms / peak KiB (QuickJS ratio) | mermaid GC median / max ms |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------: | --------------------: | -------------: | ----------------------------------- | -------------------------- |
| baseline                                                                                                                                                                                           |                  834.4 |               642 301 |         14 744 | 2 083 / 96 608 (2.7x / 2.4x)        | 1.6–2.7 / 8.8–10.8         |
| 1. variable-size cells                                                                                                                                                                             |                  842.5 |               642 769 |         14 256 | 2 450 / 100 216 (2.8x / 2.5x)       | 2.8–3.5 / 10.5–11.7        |
| 1b. cage (master moved: react 869.7 M before this step)                                                                                                                                            |                  856.4 |               642 369 |         14 908 | 2 238 / 97 144 (2.5x / 2.5x)        | 2.9 / 13.4                 |
| 2. strings and `BigInt`s as cells (master moved: react 826.1 M before this step)                                                                                                                   |                  795.3 |               642 841 |         15 188 | 1 847 / 95 228 (2.3x / 2.4x)        | 3.0–4.2 / 10.1–13.6        |
| 3–5 so far: lazy builtins, inline slots, lazy sweeping, exact-size environments and kind payloads, literal sizing, 80-byte object cells (master moved: react 522.2 M before the lazy-sweep commit) |                  518.4 |               377 719 |         16 860 | 1 817 / 69 260 (1.2x / 1.7x)        | 0.9–1.5 / 3.9–4.3          |

Step 1 replaces the arena of 88-byte enum cells with the cell space described
under "Memory:
lazy compilation and layout". It is the foundation, not a win by itself: objects
and
environments are still fixed-size Rust structs that own their property, element
and slot
vectors, so allocator calls do not move. Its first form addressed cells through
a region table
(about 1% more instructions); step 1b moved the space onto a `bmux_vmem` cage,
where a handle is
an offset from one cached base, which removed that load and bounds check from
every cell access:
against master at the same revision, instructions dropped 5–10% on the
JavaScript workloads
(richards -7.5%, crypto -9.3%, arrays -7.8%, closures -9.1%, splay -5.3%) and
1–6% on the pages
(react -1.5%, virtual-list -5.8%, chart.js -3.9%, mermaid -0.7%). The "retained"
column of
`--metrics` (private memory still held after the runtime is dropped) shows what
is left for
steps 3–5: the cage is unmapped on drop, but property, element and slot
vectors freed to the
system allocator stay in its arenas (splay retains 58 MB of its 98 MB).

Step 2 makes strings and `BigInt`s heap cells and removes reference counting
from the value
representation: instructions fell 6–15% on the JavaScript workloads (deltablue
-14.7%,
closures -13.5%, richards -12.9%, raytrace -12.5%, array-functional -11.2%) and
2–9% on the pages
(mermaid -9.3%, virtual-list -7.8%, chart.js -5.7%, react -3.6%), and allocator
calls fell where
strings dominate (string-ops -31%, json -23%, splay -11%, array-functional
-11%). Three costs
come with it. Realm creation makes its few hundred names as cells (startup +7.5%
instructions,
+3% allocator calls). Garbage strings now wait for a collection instead of being
freed when the
last reference goes, so string-heavy workloads hold more garbage at their peak
(json 20.9 →
31.6 MB, array-functional 7.8 → 12.6 MB, arrays 6.4 → 10.3 MB, react 14.7
→ 15.3 MB); the young
generation of step 6 is the designed fix. And strings now count toward the
collection pace, so
closures collects once more, and that collection's trimming of growing vectors
shows as +26%
allocator calls (18 K in all). Not yet done from the plan's step 2: one-byte
(Latin-1) string
cells (every string is UTF-16; reading through `&[u16]` needs a two-form view
first), substring
slices (substrings copy), hashing from the cell's cached hash (the head reserves
it; the atom
table still hashes the units and keeps its own copy as the map key).

Step 3a makes builtin methods lazy: `define_method` stores a `Slot::LazyBuiltin`
(an index
into the runtime's table of function pointer, name and length) and any
observable access
creates the function object (`Runtime::materialize_slot`), so a document pays
only for the
methods it touches. `startup` (engine creation) went from 2.64 M instructions
and 5 424
allocator calls to 1.9 M and 3 865, below the pre-ES2025 baseline (2.30 M, 4
919) with all of
ES2025 and Intl present.

Step 3b moves shaped property values out of `malloc`: an object's slots live
inline in its own
cell (four for ordinary objects, three for functions, two for errors), and a
constructor's
instances get as many inline slots as its previous instance ended up with (slack
tracking on
the constructor's code, up to 16). Objects that outgrow their inline slots move
them to a slots
cell in the cage (`heap::slots`: a `SlotVec` owns its storage the way a `Vec`
owns its buffer,
so borrowing an object borrows its slots; growing goes through
`Heap::reserve_slots` before the
object is borrowed). Allocator calls fell sharply where objects dominate
(raytrace -49%,
property-access -45%, deltablue -35%, splay -26%, hooks -24%, richards -19%),
and instructions
fell on object-heavy workloads (raytrace -4.7%, splay -3.7%, hooks -3.3%). Not
done yet from
step 3 at the time: slack tracking for object literals (done later: an object
literal now gets
exactly as many inline slots as it has own properties, up to 16, known when it
is compiled;
literals with a spread and empty literals keep the default four; splay's peak
fell from 90.5 to
82.8 MB and array-functional's from 21.7 to 17.6 MB). Prototypes in
the shape and validity cells are deprioritized: prototype-dependent inline
caches check one
global prototype epoch, and that epoch moves only about 95–100 times in a
whole page run (react,
mermaid, chart.js; nearly all during library setup), so the misses it causes are
not measurable
next to the cost of shape-per-prototype transitions. They come back if a
workload shows epoch
churn after startup.

Lazy sweeping takes the sweep out of the pause: a collection ends after marking
and weak
processing, every region with cells becomes "unswept", and the allocator sweeps
one region of a
size class (freeing its dead cells, clearing marks, trimming old objects' spare
element
capacity, threading the free list) when that class needs a cell; the next
collection first
finishes the remaining regions, then returns empty regions beyond the retention
budget. Live
size for pacing is counted while tracing. Weak containers are recorded as they
are marked
instead of found by a walk of the whole space (that walk ran twice per
collection, for
ephemerons and for clearing), and strings, `BigInt`s and slot cells are
accounted when marked
instead of going through the worklist. Mermaid's pauses, interleaved runs of the
same binary
pairs under the same load (6 collections): before median 2.2–3.7 ms / max
8.8–11.6 ms, after
1.7–2.5 ms / 5.4–7.5 ms. In a profile the rest of the pause is the trace
itself (cache misses
on 16 MB of live objects); its median and maximum need the young generation of
step 6 (most of
mermaid's collected bytes die young) and incremental marking.

Step 4 gives environments and the common kind payloads exact-size cells. An
environment's
bindings sit inline in its cell after the record (`heap::EnvSlots`; a binding
count never
changes after creation), and the record shares one `EnvLayout` (names and flags)
with every
environment of its scope instead of two reference-counted slices. Closures,
native and bound
functions, promises, generator and async-function coroutines and `for`-`in`
iterators keep
their kind payload inline in the object's cell after its inline slots
(`heap::CellBox`, a `Box`
whose storage is the cell), so creating one is a single cell allocation.
Allocator calls fell
77% on hooks and 27% on closures, 5–6% on virtual-list and chart.js, 1–1.6%
on the other
pages; instructions fell 9% on hooks and 0.3–1.7% on the pages. `arguments`
objects were already made only when a function refers to
them (or has a direct `eval`). Array literals without a spread reserve their
element count up front
(`NewArray`'s capacity), instead of growing from empty by doubling: splay's
allocator calls fell
46% and its peak from 82.8 to 76.4 MB.

Step 5 so far shrinks the object cell from 88 to 80 bytes: a slot vector no
longer stores its
slots cell's handle (a flag in its capacity says the slots are a slots cell's
payload, and the
collector finds the cell from the pointer), so it is a pointer and two 32-bit
counts. A class
constructor's fields and private methods moved behind one optional box, so the
closure in every
function object's cell is 32 bytes smaller (a function cell is 160 bytes instead
of 224):
mermaid's peak fell from 94.8 to 89.5 MB and chart.js's from 33.0 to 31.8 MB.
Tried and not
kept: 16-byte dense element vectors (a 64-byte object) bought nothing with the
current size
classes (a 72-byte cell rounds up to 80) and cost 0.3–2% instructions.

Slots are eight bytes (`heap::PackedSlot`): a data property's value is stored as
it is (the
NaN-boxed `Val`), lazy prototypes and lazy builtins use two tags no value uses,
and an accessor
pair lives in an immutable 16-byte pair cell whose address the slot holds
(redefining an
accessor makes a new pair; dictionary-mode and sparse storage keep the 16-byte
`Slot`). Reading
a slot needs no heap, and inline cache hits test one comparison for "data slot".
Splay's peak
fell from 70.8 to 65.2 MB, json's from 32.1 to 28.7 MB and array-functional's
from 16.8 to
14.6 MB, at no measurable instruction cost (within ±0.7% everywhere).

Collection pacing counts cells exactly: the space adds up the bytes of every
cell it hands out
(strings, ropes and their flattening, environments, slot and pair cells
included), the
`malloc` memory a cell owns is noted where it grows (element buffers, map
entries, buffers), and
the trace measures the live size the same way (each marked cell's size plus its
object's
`malloc` memory) instead of the per-slot estimates that overstated splay's live
size by half.
Splay now collects 22 times instead of 16 and peaks at 53.6 MB instead of 65.2
(QuickJS: 39.8);
the extra marking costs it 3.1% instructions (wall time within noise in
interleaved runs: 1.30–
1.58 s before, 1.32–1.56 s after). Elsewhere: hooks −2.1% and regexp −2.0%
instructions (fewer
collections), array-functional +1.7% and virtual-list +1.3% (one more collection
each);
mermaid's pauses read 0.5 / 2.8 ms.

One-byte strings: a string whose code units are all below 256 is stored one byte
a unit
(`KIND_STR8`); concatenations, slices and flattened ropes stay one-byte when
every part is.
Readers use the cell's own form: `Heap::str_units` (a two-form view),
`extend_units` /
`JsStr::append_to` for building results, `with_units` (a stack copy for short
strings) for
code that needs UTF-16 briefly, and the regexp engine searches one-byte
haystacks directly
(`exec_latin1`). `units()` still gives UTF-16 for any string, widening a
one-byte string into a
copy the heap keeps (and counts for pacing) until the next collection. Peaks:
splay 53.8 →
48.4 MB, json 29.1 → 27.5 MB, markdown 11.4 → 8.4 MB, string-ops 6.5 → 5.5
MB; instructions
regexp −4.8%, markdown −1.5%, json +2.9%, string-ops +2.1%, array-functional
+1.8%, splay
+1.0% (the narrowing check on creation); the pages −0.1 to −1.4%
instructions and −1 to −8%
allocator calls.

Smaller object cells: the object is 48 bytes instead of 72. Element storage is
one tagged word
(`heap::Elements`): zero for none, a `DenseVec` buffer that keeps its length and
capacity in its
own head, or a boxed sparse map; code reads it through the `ElemsRef` /
`ElemsMut` views. An
array made from a Rust `Vec<Value>` converts that buffer in place (a `Value` is
twice a `Val`,
so the head and the values fit where the values were). Private elements live in
a heap side
table keyed by the object (a meta bit says an object has some; entries go when
their object
dies, in the weak pass before its cell can be reused). Size classes step by 8
bytes up to 128,
one property slot. Peaks: splay 48.2 → 39.2 MB (QuickJS 39.8), json 27.8 →
26.5 MB,
array-functional 12.9 → 10.9 MB, mermaid 87.7 → 86.2 MB; instructions within
+1.2% except
classes +2.4% (private fields go through the side table's hash map; allocator
calls −11.8%).

Step 6a makes the collector generational without moving anything (sticky mark
bits). A cell
that survived a collection is old. The write barrier lives in the only ways to
change a cell,
`Heap::obj_mut` and `Heap::env_mut` (and `obj_mut_storing` / `env_mut_storing`,
which skip it
when the stored value is not a cell): the first mutable borrow of an old cell
after a collection
flags it in its header and pushes it onto the remembered set; flattening an old
rope (behind
`&Heap`) remembers the rope. A minor collection marks from the roots and the
remembered cells'
children, never tracing into old cells; the lazy sweep revisits only regions
that received cells
since the last collection (free lists are per region, so other regions' chains
stay valid) and
frees only young unmarked cells; young survivors become old. Weak processing in
a minor
collection counts old cells as live and covers every weak container (a registry,
since old
`WeakRef`s and `WeakMap`s may hold young referents), lane 4's host weak table
and the
private-element side table. Pacing: a minor collection every 1/8 of the old size
(256 KiB–8
MiB), scaled up to 16x while most of the young generation survives (then minor
collections only
move marking forward; a major collection with no minor one since halves the
scale, which only
minor collections measure, unless the last minor one found most of its young
generation alive),
never past the next major collection's allocation limit; a major
collection once as many bytes were allocated since the last one as it left live
(at least 768
KiB; the cycle before a major collection no longer counts toward the next one).
A React-hooks
style script whose renders' objects die young (2–3% of each young generation
survives) then
runs two minor collections per major one and peaks near its live size plus 256
KiB. GC-stress
runs alternate (every fourth collection is major) and verify after each
minor collection that no live cell points at a dead young cell
(`verify_generations`): removing
the barrier makes test262 under `BMUX_JS_GC_STRESS` fail at once. Mermaid's
pauses: median
0.25–0.44 ms, max 1.9–3.5 ms (from 1.2 / 3.7–4.3). Instructions: +0.2 to
+2.9% (the barrier's
header test on every mutable borrow), splay +2.0% at a 39.7 MB peak. Moving
collection
(evacuating the nursery, compaction) waits until engine-internal roots are
handle-scoped:
builtins hold raw `Gc`s in Rust locals, and slot vectors, accessor slots and
`ResolveRef`
register values hold raw addresses or indexes.

Splay's time against QuickJS (1.26x), from a cycle profile: the interpreter is
half of it
(`exec` 41%, `exec_slow` 10%), marking 17% (`trace` 9%, `children` 8%, nearly
all of it waiting
on the first load of each cell: splay keeps ~30 MB live and a major collection
touches all of
it), the allocator and object creation about 8%, and creating object literals'
properties about
5% (each key of a literal is interned at run time; lane 7's `DefineNamed` will
compile it to an
atom with an add-transition cache). From the heap side, a cell's size now lives
in its header
(collections no longer look it up in the region table), dead objects that own
nothing outside
their cell skip the field-by-field drop, and the name sweep (a walk of every
live object) waits
until shapes and atoms grew by a quarter: splay −1.7% instructions, json
−1.5%,
array-functional −1.0%. Tried and not kept: prefetching children's headers
before marking
them, and marking them a few cells after they are found (a prefetch queue): no
time difference
outside noise on this machine, +0.6–2% instructions.

Preparing moving collection and realm images: `Heap::relocate_cell` rewrites a
cell's raw
internal addresses after cells moved (slot vectors, inline kind payloads,
environment bindings
and accessor-pair addresses; `Gc` handles are cage offsets and need nothing),
given a map from
old to new byte addresses; property access keeps its direct pointers.
`Heap::adopt_regions`
takes over regions copied in from an image into a fresh heap: their cells are
immortal (an
`IMMORTAL` header bit: never marked or swept, their children traced as roots by
major
collections, written through the barrier like any old cell). Whether evacuating
the nursery
would pay, measured at the end of runs: the cage's resident memory is within
1.0–1.7x of the
live cells' bytes (splay 28.3 MB resident for 28.5 MB of cells, json 19.4 for
11.2, mermaid 8.7
for 7.1, react 1.0 for 0.8) and, on pages, a tenth of the process peak or less
(mermaid 8.7 of
79 MB), so compaction could return about 2 MB on the largest page; allocation
(cell, region and
object setup) is about 4% of splay's cycles, of which a bump-only nursery could
save half;
minor pauses already meet their targets. Moving cells is therefore not planned
until a
workload shows fragmentation or allocation cost that this does not cover.

Where the remaining memory is. Splay keeps about 36 MB live at its peak: 124 K
two-property
objects (128-byte cells, 15.9 MB), 64 K strings (UTF-16, 111 bytes on average,
7.2 MB), 64 K
arrays (96-byte cells plus 80-byte element buffers from `malloc`, 11 MB);
QuickJS holds about
the same live data, so its 40 MB peak against our 69 MB is collection headroom:
collections run
when as many bytes were allocated as survived, and the survivor estimate
(`object_size`, 24
bytes a slot and 16 an element) overstates splay's live size by half (55 MB
estimated against
36 MB in cells and buffers), so the heap grows to about twice the real live
size. Exact
accounting and pacing are step 7; one-byte strings and 8-byte slots (both since
done) took
about 5 MB off it. On the pages the cell space is small: at the end of
react-todomvc the cage holds
2.0 MB resident (1.4 MB live), vue 2.0 MB, d3 1.9 MB, chart.js 3.7 MB,
virtual-list 12.1 MB,
mermaid 13.4 MB. React's 16.9 MB peak against QuickJS's 12.3 MB is therefore not
the cell heap
(at most 2 MB of it): it is compiled code, parse and compile transients and
other `malloc`
memory, the same place the allocator calls go (see the DHAT breakdown below).

Whether 3b's inline slots worsened pauses (a run read median 3.7 / max 12.9 ms
after 3b,
against 2.2 / 9.4 before): no. Interleaved runs of the binary before 3b, after
3b and with lazy
sweeping, four rounds under the same load, give before 3b 3.3–4.4 /
14.6–18.5 ms, after 3b
2.2–3.7 / 8.8–11.6 ms, lazy 1.9–2.5 / 5.6–7.9 ms; the earlier reading
was load noise (the
machine's load average was near 30 in every run).

Where a cold react run's allocator calls come from (DHAT, by innermost engine
frame, 638 K in
all): the parser and lexer 384 K, the compiler 87 K, the runtime and builtins 74
K, the DOM
28 K, object property storage 20 K, CSS 17 K, atoms 11 K, the heap 3 K. The
object-model steps
of J1 can remove the last group of these; the J1 exit target of under 20 K
allocator calls per
cold react run is out of J1's reach without an allocation-free front end
(interned identifier
tokens, an arena syntax tree) and code caching or realm snapshots (J2, J5).

### Track J3 progress

Runtime paths and the embedding API, against master before the track (J0
instructions;
pages' allocator calls in parentheses): string-ops -18% (0.96x QuickJS's
instructions),
crypto -12.6%, navier-stokes -9.3%, array-functional -7.8%, regexp -7.2%, arrays
-6.4%,
closures -5.8%; pages virtual-list -8.1% (-19.5%), chart.js -5.3% (-13.2%),
react -2.1%
(-2.1%). The steps: native calls from the interpreter with their arguments in
the caller's
registers, string conversions of strings as identities, `call` / `apply` / bound
functions
running their bytecode target in place, fast returns from frames entered from
Rust, handle
scopes for host values (above), `Object.keys` / `values` / `entries` and
`CreateDataProperty` /
`HasProperty` without descriptors on ordinary objects.

Left out, as API cleanliness of low measured value: builtins taking `&[Val]`
instead of
`&[Value]` and `Val` throughout the runtime's support paths (the argument
conversion left is a
few instructions per argument; native calls are 0.8% of a cold react run), and
pre-interned
`Atom` names in the embedding API (the DOM bridge is under 0.1% of a cold react
run).

Chart.js's runtime paths (from callgrind on its page turns): `Object.assign`
copied about
112 K properties a turn through descriptors and the full `[[Set]]` (the
prelude's canvas
`save()` copies the 24-property state), and `ArraySpeciesCreate` read
`constructor` and
`@@species` and called `new Array(len)` for every `map` / `slice`. Now:

- `Object.assign` onto an empty ordinary object from a shaped ordinary source whose
  properties are all default-attribute string-keyed data properties takes the source's
  shape and a copy of its slots (the target's prototype chain is checked once per source
  shape, target prototype and prototype epoch); other ordinary sources are read from their
  storage without descriptors.
- `[[Set]]` additions to shaped objects that are not prototypes use and fill the shared
  set cache's transitions (the entries the interpreter's polymorphic set sites use).
- `ArraySpeciesCreate` on an array of this realm's `Array.prototype` with no own
  `constructor`, while `Array.prototype.constructor` is `%Array%` and `%Array%[@@species]`
  the original getter, is `ArrayCreate` with no lookups or call.
- `Object.prototype.toString` returns atoms' shared strings; `HasOwnProperty` reads ordinary
  storage directly.
- The web bridge: `array_items` reads index keys (it built and interned a decimal string per
  element), `array_numbers` reads an array of numbers from its dense storage at once,
  `with_str` lends short ASCII strings through a stack copy, and ASCII one-byte strings
  convert to Rust text as one block.

chart.js's J0 cold run: -15.3% instructions, -27.8% allocator calls; other pages
-0.2 to
-0.7%. In-loop getters from inline-cache misses are lane 7's (interpreter);
Proxy `get`
traps keep the call through `Runtime::call`, since their invariant check runs
after the trap
returns.

## Switch gate status

Measured on the development machine (32 cores shared with other jobs, so
absolute times vary by
tens of percent between runs; compare the ratios within one table). Every number
below comes
from one session on the same tree (rebased on `master` of 2026-12-21).

**test262** on the same vendored bundle and harness rules (`cargo test --release
-p
bmux_web_api --features quickjs --test test262_quickjs -- --all` for QuickJS):

```text
QuickJS (rquickjs 0.15)        28 447 / 29 547   96.3%  (no Intl: most of intl402 fails)
bmux_js                        29 339 / 29 547   99.3%  (also under BMUX_JS_GC_STRESS=16384)
```

**Page gates** (`cargo test --release -p bmux_html --features
native,quickjs|native,bmux_js
--test bench_engines -- --bench --runs 4`: the TodoMVC, router and library gate
drivers; cold is
the first run in a fresh process, warm the best later run, peak the growth of
the peak resident
set over the whole process):

| workload       | QuickJS cold / warm ms | bmux_js cold / warm ms | turn ratio (cold / warm) | QuickJS peak KiB | bmux_js peak KiB | heap ratio |
| -------------- | ---------------------: | ---------------------: | -----------------------: | ---------------: | ---------------: | ---------: |
| react-todomvc  |            42.5 / 19.1 |            94.9 / 32.9 |            2.23x / 1.72x |            15984 |            22876 |      1.43x |
| preact-todomvc |            27.6 / 12.7 |            54.6 / 21.2 |            1.98x / 1.67x |            12720 |            18200 |      1.43x |
| vue-todomvc    |            43.5 / 14.5 |            91.2 / 23.4 |            2.10x / 1.61x |            17588 |            23860 |      1.36x |
| router         |            32.5 / 10.3 |            81.1 / 19.1 |            2.50x / 1.85x |            15680 |            22148 |      1.41x |
| chart.js       |           155.2 / 90.2 |          297.7 / 171.4 |            1.92x / 1.90x |            27324 |            34600 |      1.27x |
| d3             |             76.9 / 8.6 |           121.6 / 12.8 |            1.58x / 1.49x |            27828 |            30208 |      1.09x |
| mermaid        |           641.1 / 87.5 |          987.7 / 153.5 |            1.54x / 1.75x |           127656 |           139180 |      1.09x |

The previous round measured react at 2.06x / 1.80x and chart.js at 2.12x / 2.24x
on a tree where
QuickJS ran the same pages in about the same time; the interpreter work below
roughly halved
the JavaScript workloads but moved the pages much less, because page time is
spread over many
runtime support paths (generic property lookups, native calls, allocation,
collection) rather
than the dispatch loop. One cold react run executes about 800 million
instructions on bmux_js
against 350 million on QuickJS (the DOM and layout share included) and makes 650
000 allocator
calls against 81 000. Heaptrack puts the peak heap of one cold react run at 6.9
MB on bmux_js
against 5.5 MB on QuickJS; the rest of the resident gap grows over the warm runs
(allocator
retention), so the four-run peak gap (about 7 MB) is larger than the one-run gap
(about 3 MB).

**JavaScript workloads** (`cargo test --release -p bmux_web_api --features
quickjs,bmux_js --test
bench_engines -- --bench`; best of three runs, each workload in a fresh process;
peak is the
growth of the peak resident set):

| workload          | QuickJS ms | bmux_js ms | ratio | QuickJS peak KiB | bmux_js peak KiB | heap ratio |
| ----------------- | ---------: | ---------: | ----: | ---------------: | ---------------: | ---------: |
| startup           |        0.0 |        0.0 | 0.33x |             1308 |             2056 |      1.57x |
| richards          |      211.7 |      315.4 | 1.49x |             1684 |             2764 |      1.64x |
| deltablue         |      166.3 |      234.1 | 1.41x |             1744 |             3624 |      2.08x |
| crypto            |      404.8 |      822.2 | 2.03x |             2076 |             4284 |      2.06x |
| raytrace          |      333.0 |      514.0 | 1.54x |             1708 |             3484 |      2.04x |
| navier-stokes     |      731.9 |     1036.6 | 1.42x |             2840 |             2932 |      1.03x |
| splay             |      675.8 |     1785.9 | 2.64x |            40264 |            95856 |      2.38x |
| regexp            |       97.9 |      353.7 | 3.61x |             2524 |             7392 |      2.93x |
| json              |      143.2 |      168.1 | 1.17x |            14340 |            21432 |      1.49x |
| string-ops        |       53.4 |      152.6 | 2.86x |             3280 |            10396 |      3.17x |
| closures          |       60.9 |      189.0 | 3.11x |             2652 |             3956 |      1.49x |
| property-access   |       88.6 |      198.9 | 2.25x |             5340 |             7108 |      1.33x |
| arrays            |      169.0 |      401.7 | 2.38x |             8496 |             7208 |      0.85x |
| compile-react-dom |        9.3 |       25.0 | 2.69x |             3388 |             3836 |      1.13x |
| compile-vue       |       13.6 |       36.7 | 2.71x |             4064 |             4504 |      1.11x |
| compile-mermaid   |      519.8 |      769.1 | 1.48x |            66720 |            46060 |      0.69x |
| geometric mean    |            |            | 1.84x |                  |                  |      1.55x |

The previous round's workload geometric means were 2.48x (time) and 1.74x
(heap); richards went
from 2.95x to 1.49x, navier-stokes from 3.78x to 1.42x, crypto from 3.83x to
2.03x.

On the current tree (`switchy_regex` automata and the RegExp fast paths, Track
J4) the regexp
workload runs in 52 ms against QuickJS's 109 ms in the same session (0.48x; peak
6264 KiB
against 2168 KiB).

| criterion                        | status                                                                                             |
| -------------------------------- | -------------------------------------------------------------------------------------------------- |
| test262 at or above QuickJS      | **pass**: 29 339 against 28 447 (normal and GC stress)                                             |
| web-platform gate suite green    | **pass**: `bmux_html` tests with `native,simulator,svg-raster,canvas,bmux_js` (and with `quickjs`) |
| turn time within 1.5x of QuickJS | **fail**: 1.54 to 2.50x cold, 1.49 to 1.90x warm; only d3 warm is within                           |
| heap at or below QuickJS         | **fail**: 1.09 to 1.43x on the page gates, 1.55x geometric mean on the workloads                   |

QuickJS stays the default script engine.

What remains, in order of expected effect:

- Runtime support paths outside the loop: the generic `[[Get]]` (`get_with_receiver`,
  `ordinary_get_own_property`), native calls (argument conversion and rooting), computed-key
  interning and `to_property_key`, for-in, and property definition all show up at one to three
  percent each in page profiles; they still work on the 16-byte `Value` and build descriptors.
  Moving them to `Val` and to descriptor-free fast paths is the next step.
- Allocation volume: eight times QuickJS's allocator calls (property and element vectors,
  boxed closures, environment slot vectors, strings). Inline slots in the object cell, an
  environment slot arena and pooled argument vectors would cut both time (malloc is about a
  tenth of page profiles) and the resident set.
- Collection: a generational or incremental collector (splay spends a quarter of its time in
  malloc / free and a tenth in tracing; the heap may still double between collections).
- Compiled code size: 16-byte instructions and 24-byte inline-cache entries per site make
  compiled code the largest single heap consumer on the pages (about 1.9 MB for react).
- Strings and JSON (Track J4 step 3): by instructions json is now 0.47x QuickJS (1198 M
  against 2563 M; 0.55x by time) and string-ops 1.19x (1204 M against 1015 M; about 1.5x by
  time), from 2029 M and 1880 M: one-allocation `Concat` for templates and `+` chains, cells
  filled in place, shared one-unit strings, integer spelling, cached string methods, and the
  JSON shape-tree parse and shape-walking stringify. What is left of string-ops is mostly
  outside strings: about half a million native method calls at roughly 250 instructions of
  call overhead each (argument copying and rooting in `call_native`), the dispatch loop and
  collection pacing. Peak heap stays about 2x QuickJS on both (json 32 MB against 14 MB with
  the same retained size, about 7.8 MB): the gap is garbage between collections and object
  vectors outside the cells, plus UTF-16 storage; Latin-1 cells still need a two-form string
  view first.
- Compile speed and the front end's allocations (J2, milestone 4 in progress): the arena syntax
  tree, slices for names and pooled parser and compiler buffers took the compile workloads to
  41 / 57 / 1 201 M instructions (react-dom / vue / mermaid; 35, 34 and 30% fewer than before,
  about 0.35x / 0.38x / 0.24x QuickJS) and 8 / 15 / 227 thousand allocator calls (84, 80 and
  82% fewer), and the page gates to 20 to 23% fewer instructions and 52 to 60% fewer allocator
  calls (react 174 K calls, from 380 K before the work). Peak memory on the pages is about 16.5
  MB for react against QuickJS's 12.3 MB. Then one interning path (the compiler's short strings
  are the runtime's atom strings, so a name is copied once per runtime, not once per compilation
  and again when loaded) and front-end buffers kept between parses (the lexer's scratch, the
  parser's scopes, lists and pools, and the compiler's per-function buffers and name lists live
  in the runtime's arena between the parses that use it, moved across lifetimes by an in-place
  collect of the emptied vectors) took react's cold run from 140 848 to 104 839 allocator calls
  and mermaid's from 729 731 to 498 937 (the front end made about 56 K of
  react's calls before). References are collected while parsing: the parser logs every
  identifier it checks (and the hidden names `this`, `new.target` and `super` use, and
  `#private` names) with its offset, and closing a function replaces its entries with its
  outward references (minus what it declares; arrow parameters, parsed before the arrow is
  known, are found by offset). A lazy function's references come from that log, and a
  function or script compiled from the tree gets its outward references and captures
  (`ast::ParsedRefs`), so neither is walked again (functions with `eval` or `with` still are;
  debug builds check the log against the walk). Lazy functions' references share
  append-only chunks. Together: page instructions -3.7% (react) to -5.3% (d3), allocator
  calls -1.9% to -3.9%. Lazy functions' skip data became compact bytes (a placeholder used
  to keep its whole subtree of `Rc` records: about 4 MB live on mermaid; dropping it instead
  measured +123% mermaid instructions from parsing nested bodies again), `LazyFunction` a
  `Copy` record in the arena, and reference-log entries 16 bytes instead of 24: mermaid
  private memory 65 448 -> 60 928 KiB, peak 76 552 -> 73 520 KiB, allocator calls -4.3%,
  compile-react-dom / vue / mermaid allocator calls -30% / -44% / -60%, instructions +0.6%
  at most. What remains: a tree-free preparse (lazy bodies are still built, in the arena,
  before being dropped; measured worth only the arena transient now, about 5.6 MB on
  mermaid). Function expressions called at once (UMD wrappers and the factories passed to
  them, `!function`, `function () {}()`) compile with their caller instead of lazily: page
  instructions -1.1% (chart.js) to -10.2% (preact), react -6.9%, mermaid -4.5%; a validation-only parse in `switchy_regex` (validating a literal builds its syntax
  tree, about nine allocations each); fewer persistent allocations
  per function (code, constants and lazy data are separate allocations);
  and a faster correctly rounded `pow` (a first approximation with an error bound, falling back
  to the double-double path only near a rounding boundary, Ziv style).

## Performance smoke benchmark

`cargo test -p bmux_js --release --test perf_smoke -- --ignored --nocapture`
(one run on the
development machine, release build, wall time including compilation of the
script): `BMUX_JS_RUN_FILE=path.js cargo test -p bmux_js --release --test
perf_smoke -- --ignored --exact run_file --nocapture` runs one script file (for
profiling; `BMUX_JS_RUN_REPEAT` repeats it).

```text
fib(27)                      45.4 ms
object property loop         78.9 ms
string building              18.6 ms
array push + reduce          56.0 ms
closures + calls             57.9 ms
regexp + json                10.2 ms
```

## Numbers and math

- `Number::toString` uses an owned Ryū (`number::dtoa`): the shortest digits that read back as
  the same double, the closer of two candidates and on an exact tie the even one, as the
  specification asks (the standard library's formatter rounds such ties up). A 512-entry cache
  of recent conversions serves `ToString` on numbers.
- Decimal strings (`Number()`, `parseFloat`, numeric literals, `JSON.parse`) convert with an
  owned `number::strtod`: Clinger's exact fast path, then Eisel–Lemire, then an exact
  big-integer quotient for the rare inputs those cannot decide. Tests check both directions
  against the standard library on a million random doubles, long digit strings and the usual
  hard cases (halfway points, subnormal boundaries, 767-digit inputs).
- `Math` functions are an owned port of fdlibm (`src/math`), bit-identical on every platform
  (only IEEE 754 basic operations, no fused multiply-add); `sqrt` is the IEEE square root.
  `pow` (and `**`) is correctly rounded (outside extreme halfway cases): fdlibm's special
  cases, then double-double arithmetic (binary powering for integer exponents up to 1100,
  table-driven `exp(y log x)` otherwise, tables computed at compile time) to about 2^-92, with
  integer exponents settled exactly by big integers when that is too close to a rounding
  boundary. It costs about 1 000 instructions a call, against fdlibm's 150.
  Tests compare every function with the platform's math library over 200 000 inputs (within 2
  ulps, `tanh` and `atanh` within 3 as fdlibm documents) plus exact special values, and the
  large-argument reduction (Payne–Hanek) uses 2/π and π/2 tables computed by
  `tools/generate_number_tables.rs`, which also writes the Ryū and Eisel–Lemire power-of-five
  tables (`cargo test -p bmux_js --test generate_number_tables -- --ignored`).
