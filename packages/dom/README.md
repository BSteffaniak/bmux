# bmux_dom

The owned DOM of the native web engine (`docs/engine-plan.md` in trowser): an arena of nodes
following the [DOM Standard](https://dom.spec.whatwg.org/) and the DOM-related parts of the
HTML Standard. It is built by `bmux_html_parser`, matched and invalidated by `bmux_css`, and
will back `bmux_html`'s native backend and `bmux_web_api`'s script bindings. No third-party
dependencies.

## Model

- **Arena.** `Dom` stores nodes in slots addressed by generational `NodeId`s (index +
  generation): freeing a slot bumps its generation, so a stale id is detected (`Dom::get`
  returns `None`, fallible APIs return `DomError::StaleNode`) instead of naming a later node.
  `NodeId::to_bits` packs an id into a `u64` that is never reused in practice (a style map key,
  or the facade `NodeId`). Nodes are created detached and live until `Dom::free` frees a
  detached subtree, so a script engine's GC decides lifetimes.
- **Several documents per arena.** `Dom::new` creates the main HTML document (with a browsing
  context, so a `Window` is its event parent). `create_document` / `create_html_document`
  add more; templates get an inert template-contents owner document. Adoption moves nodes
  between documents in place (ids are stable).
- **Compact nodes.** Parent / first-child / last-child / sibling links give O(1) insertion and
  removal. Element data holds a qualified name with interned (`Atom`) local names and
  prefixes, namespaces inline (`Ns`), attributes inline, and caches of the id, the class list
  and the parsed `style` attribute. Other node kinds: text, CDATA, comment, processing
  instruction, doctype, document, document fragment and shadow root.
- **Side tables.** Listener lists, mutation observer registrations, live ranges and node
  iterators, slot assignments, and the id index (per document / shadow root) live beside the
  nodes, so ordinary nodes stay small.

## What is implemented

| Area | Module | Notes |
| --- | --- | --- |
| Tree mutation | `mutation` | Pre-insert / insert / append / replace / remove with the standard's validity checks; `ChildNode` and `ParentNode` methods (`before`, `after`, `replaceWith`, `prepend`, `append`, `replaceChildren`); `insertAdjacent*`; adopt / import / clone (deep, shallow, clonable shadow roots, HTML cloning steps); `normalize`; `textContent`, `nodeValue`, `CharacterData` in UTF-16 offsets, `splitText`, `wholeText`; `compareDocumentPosition`, `contains`, `isEqualNode`, `lookupNamespaceURI` / `lookupPrefix` / `isDefaultNamespace`. Errors are `DomError` values with their `DOMException` names and codes. |
| Names and attributes | `names`, `attributes` | Current name validation (valid element / attribute local names, prefixes, doctype names, custom element names), *validate and extract*; `get/set/remove/toggle/hasAttribute(NS)` with HTML lowercasing; `DOMTokenList` over any attribute; `getElementById` through an id index. |
| Queries | `query` | `querySelector(All)`, `matches`, `closest` with `bmux_css` Selectors 4 (`:scope`, `:has`, quirks-mode case rules), the last 64 selector texts kept parsed (`selector_cache`); `getElementsByTagName(NS)` / `ClassName`; `LiveCollection` re-evaluates when `Dom::version` changes. |
| Mutation observers | `observer` | Option validation, childList / attributes (old values, filters) / characterData / subtree records, transient registered observers, `takeRecords`, `disconnect`, and *notify mutation observers* returning callbacks and `slotchange` targets. |
| Events | `events` | `Event` with `CustomEvent`, `UIEvent`, `MouseEvent`, `KeyboardEvent`, `FocusEvent` and `InputEvent` data; listeners with capture / passive (and default passive) / once; the dispatch algorithm with event paths, shadow retargeting, related-target retargeting, closed-tree hiding in `composedPath()`, at-target capture-first order, propagation flags, cancellation, legacy webkit type fallback, and activation behaviour (legacy pre-activation / canceled activation). `Dispatcher` runs the same algorithm in steps (`begin`, `next_listener`, `finish`) for hosts whose listeners need the DOM themselves (script engines). Listener callbacks are opaque `ListenerCallback` handles invoked through the `EventHost` trait, which can override activation; built-in HTML activation follows links, toggles checkboxes and radios (firing `input` / `change`), submits and resets forms, toggles `details`, and forwards label clicks. |
| Shadow DOM | `shadow` | `attachShadow` (open / closed, `delegatesFocus`, `clonable`, `serializable`, named / manual slot assignment) with the host-name rules; slots and slottables (*find a slot*, *find slottables*, flattened slottables, `assign()`), `assignedNodes` / `assignedElements` / `assignedSlot`, `slotchange` signalling, flat-tree children / parent / traversal, declarative shadow roots from `<template shadowrootmode>` and `getHTML` / `setHTMLUnsafe`. |
| Ranges and selection | `range` | Live ranges with every mutation update (insert, remove, replace data, split, normalize); set / collapse / select; `compareBoundaryPoints`, `comparePoint`, `isPointInRange`, `intersectsNode`; `cloneContents` / `extractContents` / `deleteContents` / `insertNode` / `surroundContents`; `toString`; `StaticRange`; the Selection API model (anchor / focus / direction, `collapse`, `extend`, `setBaseAndExtent`, `selectAllChildren`, `containsNode`, `deleteFromDocument`, ...). |
| Traversal | `traversal` | `NodeIterator` (live pre-removing steps) and `TreeWalker` with `whatToShow` and host filter closures that may mutate the DOM. |
| Focus | `focus` | Focused element per document, focusable-area rules (tabindex, disabled, inert, `FocusHooks::is_rendered`), focus delegates, sequential navigation order, focusing / unfocusing steps with `focus` / `blur` / `focusin` / `focusout`, focus fixup on removal, hover and active designations. |
| Forms | `forms` | Value modes, dirty value flags, value sanitization for every input type, checkedness and radio groups, indeterminate, option selectedness with the selectedness setting algorithm, `selectedIndex` / `value`, textarea raw and API values, form owners (including the parser's association), *actually disabled* (fieldsets, legends, optgroups), reset, labels, `selectedcontent` mirroring, and the constraint-validation subset that `:valid` / `:invalid` / `:in-range` need. |
| Style bridge | `style` | `ElementRef` implements `bmux_css::selectors::Element` and `bmux_css::stylist::StyledElement` (`opaque_id` is `NodeId::to_bits`, the cached style attribute). Element state flags combine host-set user-action flags (`:hover`, `:active`, `:focus`, `:focus-within`, `:focus-visible`, `:visited`, `:target`, ...) with computed form and definition states. Mutations of connected nodes queue `Invalidation`s; `flush_invalidations` turns them into style dirty bits using any `InvalidationHints` (implemented for `bmux_css::Stylist`) and returns `(id, RestyleHint)` pairs for a `StyleMap` (`flush_invalidations_into` applies them). Layout dirty bits are set eagerly (on a changed text node itself, on elements whose attributes changed, with `ATTRIBUTES_DIRTY`, and on parents of child list changes); `layout_dirty_nodes` finds them along the descendant bits, and `structure_version` changes only when the tree's shape does (links, unlinks, shadow roots, slot assignment). |
| Parsing and serialization | `parse` | `DomSink` implements `bmux_html_parser::TreeSink` (template contents, quirks mode, script flags and pauses through `Parser::sink_mut`, form association, the `option` / `select` children-parsed steps, declarative shadow roots); `Dom::parse_html`, `parse_html_document`, the fragment parsing algorithm, `innerHTML` / `outerHTML` (get and set), `insertAdjacentHTML`, `setHTMLUnsafe`, `getHTML`; a native HTML serializer and `SerializeView`, which implements the parser's `SerializeTree`. |

## The `bmux_html::Dom` seam

`bmux_html`'s `native` backend owns a `bmux_dom::Dom` behind its `Dom` seam
(`packages/html/src/native/dom.rs`, `NativeDom`), styles it with `bmux_css` (driving restyle
with `flush_invalidations_into`) and maps the facade's `NodeId(u64)` to `bmux_dom::NodeId`
with `to_bits` / `from_bits`.

## Conformance

`cargo test -p bmux_dom` runs:

- **html5lib tree construction through bmux_dom** (`tests/html5lib.rs`, reading the suite the
  parser crate vendors under `../html-parser/tests/data`): **3898 / 3898** document and
  fragment runs (scripting off and on) build the expected trees with `DomSink`. The native
  serializer matches the parser's serializer on all 1967 trees, and 1586 of 1761 documents
  are stable under serialize / reparse (the HTML Standard notes that serialization does not
  always round-trip; the test guards at least 90%).
- **A curated WPT subset** translated to Rust (`tests/wpt_*.rs`, 93 tests; each names its
  source file): `dom/nodes` (45), `dom/ranges` and `selection` (14), `dom/events` and
  `shadow-dom` (26), `dom/traversal` (8). All pass. They are translations of the
  originals' assertions, not the full upstream files; JavaScript-specific parts (IDL
  conversions, wrapper identity, exceptions thrown by callbacks) are out of scope.
- **Unit tests** for every module (86).

WPT translations are BSD-3-Clause (`tests/WPT-LICENSE.md`). To refresh them, compare against
the named files in a newer web-platform-tests checkout and update the assertions; the
html5lib data is refreshed in the parser crate (see its README).

## Performance

`cargo test --release -p bmux_dom --test bench -- --ignored --nocapture` builds an 8 MiB
tag-dense document (about one million nodes): parsing into `bmux_dom` runs at roughly 15 MiB/s
against about 26 MiB/s for the parser's minimal arena on the same input (the difference is
interning, caches, connectedness, id indexing and dirty bits); `querySelectorAll` over the
million nodes takes about 40 ms, 5000 attribute and text mutations plus an invalidation flush
about 50 ms, and serialization runs at about 350 MiB/s.

## Not implemented (known gaps)

- `Attr` nodes (`getAttributeNode`, `setAttributeNode`, `attributes[i]` as nodes): attributes
  are values on their element.
- Custom element registries, reactions and upgrades (only the `:defined` flag, which the host
  sets), `ElementInternals`, `moveBefore`, `innerText`, `baseURI`, and XML serialization.
- Lone surrogates: character data is Rust `String`s, so UTF-16 offsets that split a surrogate
  pair round down to the character boundary.
- Touch target lists in dispatch, `window.event`, and exception reporting (the host's job).
- Constraint validation beyond required / type mismatch / range / `maxlength` (no `pattern`,
  `step`), and the `:user-valid` timing rules beyond a host-set interaction flag.
- Mutation observer callbacks are notified in observer creation order.
