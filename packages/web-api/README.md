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
  turn deadline and heap bound map onto `bmux_js`'s deadline and heap limit. Large classic
  scripts and modules go through the runtime's code cache hooks onto the process-wide cache;
  the runtime offers them again when it is dropped if functions in them were compiled lazily
  since, so a page loaded again starts with what ran compiled.

## Hosts

`bmux_html`'s `quickjs` feature implements `WebHost` over its `Dom`,
`StyleEngine` and `LayoutEngine` seams, so the simulator, the native engine and
later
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
  `AbortSignal`, and `XMLHttpRequest`, all through the host's network policy,
  with string, `URLSearchParams`, buffer, `Blob` and `FormData`
  (`multipart/form-data`) bodies and binary responses (`arrayBuffer`, `bytes`,
  `blob`, `formData`; XHR `responseType` `arraybuffer` and `blob`).
- The streams of the web ([`bmux_web_scripts`](../web-scripts/README.md)), compiled
  when a script first asks for one: `ReadableStream`, `WritableStream`,
  `TransformStream`, `TextEncoderStream`, `TextDecoderStream`, `CompressionStream`,
  `DecompressionStream`; `body` of requests and responses.
- `Blob` (parts, `size`, `type`, `slice`, `text`, `arrayBuffer`, `bytes`, `stream`),
  `File`, `FileReader` (text, array buffer, binary string and data URL reads
  with their progress events) and `FormData` (from a form's controls, with
  files). `URL.createObjectURL` / `revokeObjectURL` keep a per-document blob
  URL store: `fetch` and XHR read it directly, and the host gets each entry
  (`WebHost::register_blob`) for the document's own loads, which bmux_html
  feeds to `bmux_web_fetch`'s blob hook.
- `EventSource`, and `WebSocket` with `CloseEvent`, where the host can keep connections open
  (`PageRequests::open_events`, `open_socket`), compiled when a script first asks for one. What
  waits for the page or the network counts as the page's memory, and a server that sends faster
  than the page reads is held back. A document has at most 32 event streams and 64 sockets. A
  socket that scripts forget without closing it stays open until its document ends.
- `navigator.sendBeacon`: a keepalive `POST` with credentials queued through
  fetch (and so the page policy, CORS and CSP), `true` when queued, with 64 KiB
  of bodies in flight at most.
- `performance`: `now`, `timeOrigin`, the legacy `timing` (navigation start and
  the document's interactive, DOMContentLoaded, complete and load milestones)
  and legacy `navigation` objects; `navigation`, `resource` (fetch, XHR,
  beacons) and `paint` entries; `mark` / `measure` with User Timing's options, and
  `PerformanceObserver` (`entryTypes`, `type` with `buffered`,
  `supportedEntryTypes`).
- Page visibility (`document.visibilityState`, `hidden`, `visibilitychange`
  through `WebPlatform::set_visibility`) and `document.readyState` transitions.
- Exception reporting as HTML does it: an exception escaping a listener, timer,
  animation frame, observer callback, microtask or script is reported (a
  cancelable `ErrorEvent` at the window, `onerror` with its five arguments,
  then the console with the top of the stack unless canceled) and never reaches
  the dispatcher or stops the remaining callbacks; `reportError()`. Promises
  rejected without a handler get `unhandledrejection` (then the console) after
  the microtask checkpoint, and `rejectionhandled` when one is added later, on
  engines with a rejection tracker (`JsRuntime::take_rejections`: QuickJS).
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

When `WebHost::hosts_events` is true (both backends of bmux_html), node and
window listeners are registered with the host (`listen` / `unlisten`, the
prelude keeping the callbacks on the wrappers) and `dispatchEvent` and host
events run the host's dispatch one listener at a time (`dispatch_begin`,
`dispatch_next`, `dispatch_finish`), so the host decides the event path,
retargeting, phases and passive defaults. An event handler
property registers as a listener when it is set, one of an attribute at the
latest before the next listener for its type, so handlers keep the place the
HTML standard gives them. Other hosts keep the prelude's own listener lists,
where a handler of a node or the window runs after the listeners.

## Native bindings

With an engine that has host objects and a weak wrapper table
(`JsRuntime::has_wrapper_table`:
`bmux_js`), node wrappers are host objects holding their node, made natively and
remembered in
the engine's table (freed wrappers are reported after each turn and their
detached nodes
released, with no `WeakRef` or `FinalizationRegistry` per wrapper), and the hot
DOM surface is
native (`src/bindings.rs`, one table):

- nodes: `nodeType`, `nodeName`, `tagName`, `localName`, `textContent`, `nodeValue`, `data`,
  the tree getters (`parentNode`, `parentElement`, `firstChild` / `lastChild`, siblings,
  element children and `childElementCount`, `isConnected`), and insertion's checks and
  connected-subtree bookkeeping;
- attributes: `getAttribute` / `hasAttribute` / `setAttribute` / `removeAttribute`,
  `className`, `id` and the reflected attributes of the element classes;
- `document.createElement` / `createElementNS` / `createTextNode` / `createComment`;
- events, when the document dispatches them: node `addEventListener` /
  `removeEventListener` (records in Rust, functions in a hidden array on the wrapper, so they
  live and die with it), the hosted dispatch (path, handler registration, the listener loop),
  and trusted events built by the host as the prelude's constructors would.

Each binding calls the prelude's script implementation whenever script state
matters (a
mutation observer observes, Trusted Types are enforced, custom elements are
defined, or the
receiver is not a node wrapper), so both always agree. Other engines (QuickJS)
keep the
script implementations and wrapper cache. The prelude's startup defers what
pages rarely need
(the canvas context's state accessors and drawing methods, `Path2D`'s path
methods, the legacy
`performance.timing` accessors, the encoding label table, the Intl subset on
engines with
Intl) and defines its handler and link accessors natively in one call each.

The prelude runs in two stages. Its definitions (the whole script) set up the
platform alike
for every document of the process and read nothing of the document: the only
natives they call
are engine-wide flags (`hostsEvents`, `wrapperTable`) and the bindings learning
the prelude's
own prototypes and classes. Its attach stage (`__bmux.attach`, which the host
calls right
after) reads what the document decides: the time origin, the navigation timing
entry, the URL,
inherited base and first history entry, `origin`, the host bridges, the eval
guard (CSP and
Trusted Types) and `document`. Debug builds log the natives each stage calls
(`probe::native_calls`), and `bmux_html`'s `prelude_stages` test checks that the
definitions
call only those, the same ones for every document.

On `bmux_js` the definitions are kept as a realm image
(`src/bmux_js/definitions.rs`). The
first document on the process's frozen atom base (the third of a process: the
second freezes
it) whose definitions an image can hold captures them right after its
definitions stage
(`JsRuntime::definitions_done`): the realm (`bmux_js::RealmImage`, the prelude's
code named by
path in bytes the capture writes again with every body compiled so far, which
also go to the
code cache) and what the native bindings recorded of the definitions
(`Bindings::export`:
their tables, each kept handle as the value it roots). Later documents whose key
(`bmux_js::ImageKey`: the frozen atom base, the prelude, the engine-wide flags,
the time zone
and script profiling) matches get an engine copied from it
(`JsEngine::new_document`) and
skip installing the natives and running the definitions: the realm gets the
document's state
behind its natives (realm host data; the natives are bound functions by function
pointer,
which read it at each call) and the bindings their record with each value rooted
again
(`JsRuntime::adopt_definitions`); then the attach stage runs. A copy loads the
prelude from
the code cache's latest bytes, so bodies other documents compiled since come
compiled, and
offers them again when it drops. A process tries at most four captures (one
declines while
the definitions hold what images do not copy; `BMUX_JS_IMAGE_DECLINES=1` prints
why), skips
frames' realms, and `BMUX_JS_DEFINITIONS_IMAGE=0` turns images off.

Documents offer the code they compiled to the process's code cache when they
close, and a
long-lived one (a tab may not close for long) also while it lives: once it has
run
`OFFER_AFTER` (10 s) of its own time, at its ticks, whenever it compiled
`OFFER_MIN_BYTES`
(16 KiB) of source since its last offer; a host can ask any time
(`WebPlatform::offer_code`,
`bmux_html`'s `Document::offer_code`). The bytes are written while the
document's heap lives,
which a close's offer avoids: mermaid's offer takes about 12 ms and raises the
process's peak by
about 6 MiB (4 MiB of it the bytes the cache keeps, as after a close),
chart.js's about 2 ms and
0.7 MiB. Documents already open pick the offered bodies up: before compiling
from source a
function whose body the bytes they loaded lack, they ask the cache for the
source's latest
bytes (`CodeCache::latest_shared`, by the cache's shared copy of the source,
without hashing
the text) and decode it from there (`bmux_js`'s `Runtime::offer_compiled_code`
and
`ModuleCodeCache::latest`).

With each script's bytes the cache keeps the code a document decoded from them
(`ModuleCodeCache::keep_code`, see `bmux_js`'s "Shared code trees"), so
documents of a page
opened one after another decode it once.

The cache keeps at most 192 MiB of code (decoded code included) and sources,
least recently
used evicted first; a long-lived host bounds it from its memory policy with
`bmux_js::set_code_cache_limit` (`bmux_html`'s
`HtmlEngine::set_script_code_cache_limit`; `0`
turns caching off). An entry counts what its allocations take: with mermaid
cached the cache
counts 19.5 MiB and gives back 18.6 MiB of heap when emptied (the rest is
allocator rounding).
Decoded code grows as documents first call functions, so a script is counted
again whenever it
is loaded and whenever a document that ran it closes; until then the open
document holds that
code itself. A script whose decoded code does not fit in the bound keeps only
its bytes.

`BMUX_JS_GC_STRESS=<bytes>` is a test knob: every document's `bmux_js` runtime
collects after
every that many allocated bytes and protects its heap's uncommitted regions, so
a value held
across an allocation without a root faults at once (as in the test262 runner).
Pages run many
times slower under it; it is read once per process and never meant outside
tests.

## Frames

Each `<iframe>` with a browsing context (`WebHost::open_frame`: its `srcdoc`,
`about:blank`,
or its `src` fetched under the page policy) is another realm of the page's
engine heap
(`JsRuntime::create_realm`), with its own global, builtins, prelude and natives
bound to the
frame's document. A frame is created the first time a script reaches it or when
its parent
finishes loading, so pages without frames pay nothing; its scripts run then and
`load` fires
at the `<iframe>` before the parent's `load`.

- `contentWindow` / `contentDocument`, `parent`, `top`, `frames[i]`, `length` and
  `frameElement`. A same-origin window is the frame's global object; a cross-origin one is a
  restricted window object of the viewing realm (`postMessage`, `location` assignment and
  `replace`, `closed`, `frames`, `length`, `parent`, `top`, `self`, `window`, `focus` / `blur`
  / `close`; anything else throws a `SecurityError`).
- `postMessage` knows the calling realm (`JsRuntime::caller_realm`): `MessageEvent.source`
  and `origin` are the caller's, `targetOrigin` (`*`, `/` or an origin) is checked, and the
  message is cloned into the target realm.
- Origins are `scheme://host[:port]` (`file://` for every local file); `srcdoc` and
  `about:blank` frames inherit their parent's origin and CSP; `sandbox` without
  `allow-same-origin` gives an opaque origin, and without `allow-scripts` no scripts run.
  Each realm has its own compile hook, so a frame's CSP governs its own `eval`.
- Setting `src` / `srcdoc`, or a frame's `location`, loads a new document in a new realm.
  Every frame's timers and animation frames run on the page clock.

- A fetched frame (`src`, fetched as a navigation) is governed by its response's
  `Content-Security-Policy` and `Referrer-Policy`; its CSP `frame-ancestors`, or else its
  `X-Frame-Options`, may refuse to show it in the frame (it then holds an empty document).
- Each frame resolves modules through its own document's import maps, and has its own module
  instances (the engine keeps a module map per realm).
- `window.open(url, target, features)`: `_self`, `_parent`, `_top` and the name of one of the
  page's frames navigate that context; anything else asks the host for a new top-level
  context (`WebHost::open_window`; `bmux_html` reports `Activation::OpenWindow`, which
  trowser opens as a tab), as `target` links do. Without `noopener` the result is a window
  for the new page, and that page's `window.opener` one for this page: each page has its own
  heap (another tab, another worker thread), so they cannot share objects as one agent's
  windows do. Instead `postMessage` on these windows serializes the message (structured
  clone types as JSON with tagged values) and goes through the host
  (`WebHost::post_to_window` / `Activation::PostMessage`), which delivers it to the other page
  (`WindowEvent::Message`; the receiving page checks the target origin); `close()` and the
  other page closing (`WindowEvent::Closed`) set `closed`.

Engines with a single realm (the `quickjs` engine here) have no frames:
`contentWindow` and
`contentDocument` stay `null` and `parent` / `top` are the window itself. With
the native backend
frame documents are laid out and painted in their `<iframe>`s (see the
`bmux_html` README,
"Frames"), and host input reaches them: pointer input over a frame, keys and
text at an
element focused in one, and focus steps into and out of frames run in the
frame's document
and fire in its realm (host events at a frame's nodes carry the frame in their
ids); a link
followed in a frame navigates the frame, and wheels scroll the frame's root
before its
page.

## Known gaps

- Shadow DOM: `attachShadow` (open and closed), `shadowRoot`, `ShadowRoot`
  (`innerHTML`, queries, `host`, `mode`) and constructable `CSSStyleSheet`
  (`replace` / `replaceSync`) with `adoptedStyleSheets` go through the host
  (`WebHost::attach_shadow`, `shadow_root`, `set_adopted_style_sheets`); hosts
  without shadow DOM throw `NotSupportedError`. `cssRules` of constructed sheets
  are empty, and `delegatesFocus`, `slotAssignment: "manual"` and declarative
  `ShadowRoot.setHTMLUnsafe` are not exposed.
- `WebHost::fetch_request` returns whole responses, so `Response.body` gives its
  bytes only once all have arrived, and a stream that is sent is read to its end
  first. Streams cannot be transferred, and `CompressionStream` has no Brotli. Hosts without a transport answer only
  `GET` and `HEAD` from their asset resolver.
- `bmux_js` has no promise rejection tracker yet, so unhandled rejections are
  not reported there, and its errors carry no `stack`.
- `crypto.subtle` is empty. (`crypto.getRandomValues` and `randomUUID` draw from
  the operating system's cryptographically secure source through
  `switchy_random`, or from the run's seeded generator in a simulation build;
  `Math.random` stays the script engine's fast PRNG.)
- History traversal past the document's own entries is left to the host and
  not reported.
- `MutationObserver` sees mutations made through the bindings, not ones the
  host makes for input; `IntersectionObserver` reports every target as
  intersecting once.
- Dynamically inserted external scripts run when inserted, not as async tasks.
  Scripts the fragment parser creates (`innerHTML`, `insertAdjacentHTML`,
  `outerHTML`) never run, as in browsers.
- JSON and CSS modules and import attributes are not supported.
- WPT `dom/events` and `html/webappapis` subsets are not tracked yet; React 19,
  hydration and Svelte are not in the gate yet.

## Tests

`tests/contract/` is the `JsRuntime` contract written against the traits only;
`tests/quickjs_runtime.rs` and `tests/bmux_js_runtime.rs` run it on each engine.
The
web platform itself is tested through `bmux_html` against every DOM backend:
`tests/scripts.rs`, `tests/libraries.rs` (Chart.js, D3, Mermaid),
`tests/web_platform.rs` (the SPA essentials above), `tests/web_compat.rs`
(exception reporting, blobs, beacons, performance, visibility and a
fetch-and-swap router, including HyperChad's real runtime) and
`tests/frameworks.rs`.
