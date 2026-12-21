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
- `bmux_js` (feature): `BmuxJsEngine` on the owned `bmux_js` engine. Value
  handles that hold objects are rooted in the runtime's host root table while
  Rust keeps them, pending exceptions stay in the engine until `catch`, and the
  turn deadline and heap bound map onto `bmux_js`'s deadline and heap limit.

## Hosts

`bmux_html`'s `quickjs` feature implements `WebHost` over its `Dom`,
`StyleEngine` and `LayoutEngine` seams, so the simulator, the native engine and later
backends all run the same bindings.

## What scripts get

- Script processing as a parser does it: classic scripts in order, then
  `async`, then deferred classic and module scripts, then `DOMContentLoaded`
  and `load`, with `readyState` transitions and `document.currentScript`
  (classic scripts only). Data blocks and `nomodule` scripts never run.
- ES modules and dynamic `import()` through `PageModules` (import maps with
  exact, prefix and scoped specifiers; `import.meta.url`).
- Microtask checkpoints whenever a callback returns to an empty stack (each
  listener of a host event, each timer, each animation frame callback);
  `queueMicrotask`.
- The event model: `EventTarget` with capture / once / passive / signal and
  `handleEvent` objects, `Event` and its UI, mouse, pointer, wheel, keyboard,
  focus, input, composition, submit, progress, message, popstate, hashchange,
  pagetransition and storage subclasses, `CustomEvent`, `dispatchEvent`.
- History and location: `pushState` / `replaceState` (same-origin checked),
  `back` / `forward` / `go` as tasks firing `popstate`, fragment navigation
  and `hashchange`. Same-document URL changes are reported with
  `WebHost::url_changed`; other documents with `WebHost::navigate`.
- `fetch`, `Request`, `Response`, `Headers`, `AbortController` /
  `AbortSignal`, and `XMLHttpRequest`, all through the host's network policy.
- `URL` and `URLSearchParams` on `switchy_url` (the WHATWG URL Standard),
  `TextEncoder` / `TextDecoder` (UTF-8, UTF-16, windows-1252),
  `structuredClone`, `MessageChannel`, `postMessage`, `atob` / `btoa`.
- `MutationObserver`, `ResizeObserver`, `IntersectionObserver`, `matchMedia`,
  `getComputedStyle`, `requestAnimationFrame`, `requestIdleCallback`.
- `customElements`: `define`, `get`, `getName`, `whenDefined`, `upgrade`, and
  the constructor, connected, disconnected and attribute-changed reactions.
- `localStorage` / `sessionStorage`, the console (with format substitutions),
  Canvas 2D when the host draws canvases (gradients, `createPattern` with
  pattern matrices, `Path2D` from SVG path data or another path with
  `addPath` transforms, `isPointInPath` / `isPointInStroke`, `toDataURL` /
  `toBlob` as PNG), `Blob`, and the host bridge objects.

## Framework gate

`bmux_html`'s `tests/frameworks.rs` runs unmodified npm builds on the
simulator and native backends: a TodoMVC app (add three items by typing and
Enter, toggle one, filter by hash routing, asserting on the DOM and the
laid-out text) in React 18.3.1 (UMD production builds), Preact 10.24.3 (ES
modules through an import map) and Vue 3.5.13 (the global build with its
template compiler), and a React Router-style app that navigates with
`pushState` and back. All of them pass on both backends.

## Events through the host

When `WebHost::hosts_events` is true (bmux_html's native backend), node and
window listeners are registered with the host (`listen` / `unlisten`, the
prelude keeping the callbacks on the wrappers) and `dispatchEvent` and host
events run the host's dispatch one listener at a time (`dispatch_begin`,
`dispatch_next`, `dispatch_finish`), so the host decides the event path,
retargeting, phases and passive defaults. Event handler attributes and
properties register as listeners the first time an event of their type reaches
their node. Other hosts keep the prelude's own listener lists.

## Known gaps

- Shadow DOM: `attachShadow` (open and closed), `shadowRoot`, `ShadowRoot`
  (`innerHTML`, queries, `host`, `mode`) and constructable `CSSStyleSheet`
  (`replace` / `replaceSync`) with `adoptedStyleSheets` go through the host
  (`WebHost::attach_shadow`, `shadow_root`, `set_adopted_style_sheets`); hosts
  without shadow DOM throw `NotSupportedError`. `cssRules` of constructed sheets
  are empty, and `delegatesFocus`, `slotAssignment: "manual"` and declarative
  `ShadowRoot.setHTMLUnsafe` are not exposed.
- `fetch` and `XMLHttpRequest` send only `GET` and `HEAD` (the host's asset
  loader fetches nothing else); bodies are text, without streams, `Blob` or
  `FormData`.
- History traversal past the document's own entries is left to the host and
  not reported.
- `MutationObserver` sees mutations made through the bindings, not ones the
  host makes for input; `IntersectionObserver` reports every target as
  intersecting once.
- Dynamically inserted external scripts run when inserted, not as async tasks.
- JSON and CSS modules and import attributes are not supported.
- WPT `dom/events` and `html/webappapis` subsets are not tracked yet; React 19,
  hydration and Svelte are not in the gate yet.

## Tests

`tests/contract/` is the `JsRuntime` contract written against the traits only;
`tests/quickjs_runtime.rs` and `tests/bmux_js_runtime.rs` run it on each engine. The
web platform itself is tested through `bmux_html` against every DOM backend:
`tests/scripts.rs`, `tests/libraries.rs` (Chart.js, D3, Mermaid),
`tests/web_platform.rs` (the SPA essentials above) and `tests/frameworks.rs`.
