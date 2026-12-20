# bmux_web_api

Web platform bindings written once against an engine-neutral JavaScript
runtime.

The web platform pages script against (the DOM, events, timers and animation
frames, observers, `fetch` / `XMLHttpRequest`, storage, `URL`, the console and
the rest) is a JavaScript prelude (`src/prelude.js`) on a small table of
natives (`src/natives.rs`). Both are written against two traits:

- `JsEngine` / `JsRuntime` (`src/runtime.rs`): the JavaScript engine. Values,
  objects, functions, arrays, typed arrays, promises, properties and
  accessors, native callbacks with a `this` and arguments, exceptions,
  microtask enqueue and checkpoints, persistent GC handles, class-like
  interfaces, and classic and module scripts with a host `ModuleLoader`.
- `WebHost` (`src/host.rs`): the document. A DOM addressed by `NodeId`, layout
  geometry, the network and storage under the page policy, and host side
  effects (navigation, focus, activation, bridge calls, URL changes).

`WebPlatform<E: JsEngine>` joins them: one engine heap per document driven in
turns (document scripts, `evaluate`, ticks of timers and frames, host events,
layout notifications), each under the page's CPU budget and memory bound.
Exceeding the memory bound, or the CPU budget three turns in a row, stops
scripts; the host keeps rendering.

## Engines

- `quickjs` (feature): `QuickJsEngine` on rquickjs over quickjs-ng, with a
  process-wide bytecode cache for large classic scripts.
- An owned engine (`bmux_js`, Track C of the engine plan) implements the same
  traits and runs these bindings unchanged.

## Hosts

`bmux_html`'s `quickjs` feature implements `WebHost` over its `Dom`,
`StyleEngine` and `LayoutEngine` seams, so the simulator, Blitz, and later
backends all run the same bindings.

## Tests

`tests/quickjs_runtime.rs` checks the `JsRuntime` contract on `QuickJS`. The
web platform itself is tested through `bmux_html` (`tests/scripts.rs`,
`tests/libraries.rs`), against every DOM backend.
