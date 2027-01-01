// The web platform subset BMUX pages script against.
//
// Every DOM, style and layout operation goes through the `__host` natives,
// which call the facade's Dom, StyleEngine and LayoutEngine traits: nothing
// here (or in the natives) knows which backend holds the document.
//
// Memory: node wrappers live in a weak cache. When a wrapper is collected,
// a FinalizationRegistry releases its node once nothing in its detached
// subtree is still wrapped. Listeners are stored on wrappers, so node and
// closure cycles stay inside the collector; only connected wrappers with
// listeners are pinned.
(function (G) {
  "use strict";
  const H = G.__host;
  delete G.__host;
  // Whether the document dispatches events itself: node and window listeners are then
  // registered with it, and events at them go through its dispatch (shadow retargeting,
  // passive defaults), sharing one path with the host's own events.
  const HOSTED = H.hostsEvents();
  // CSP string compilation (`'unsafe-eval'`) and Trusted Types: a module compiled on first
  // use (trusted_types.js), only once a policy applies or the page uses the API.
  const nativeEval = G.eval;
  const NativeFunction = Function;
  const NativePromise = Promise;
  const nativeThen = Promise.prototype.then;
  let internalCompile = false; // the platform compiling a page's string it allowed already
  function internalEval(source) {
    internalCompile = true;
    try { return nativeEval(source); } finally { internalCompile = false; }
  }
  let cspActive = false;
  let ttRequired = false;
  let security = null;
  const S = () => security || (H.trustedTypes("hook"), security = H.module("trusted_types")(G, H, {
    internalEval, NativeFunction, NativeError: Error, Event, classes: securityClasses,
    isCspActive: () => cspActive, isTTRequired: () => ttRequired,
  }));
  // `value` as a plain string for the Trusted Types sink `sink` expecting `kind`.
  const trusted = (kind, value, sink) => ttRequired ? S().comply(kind, value, sink) : String(value);
  function compileStrings(code, kind, args) {
    if (internalCompile || (!cspActive && security === null)) return typeof code === "string" || kind === "function" ? code : undefined;
    return S().compileStrings(code, kind, args);
  }
  function refreshEvalGuard() {
    cspActive = H.trustedTypes("csp") === "true";
    ttRequired = cspActive && H.trustedTypes("required") === "true";
    syncSlow();
    if (!cspActive) return;
    if (H.compileHooked === true) H.trustedTypes("hook");
    else S().guard();
  }
  // Replace `node`'s children with the fragment `text` parses to (`innerHTML`, after its
  // Trusted Types check).
  function setInnerHTML(node, text, declares = false) {
    const into = contentsOf(node);
    // Wrappers for the old children only when an observer records them.
    const removedIds = H.children(into[ID]);
    const removed = observers.length ? removedIds.map(wrap) : null;
    const isCustom = ceDefinitions.size > 0 && H.connected(into[ID]);
    const leaving = isCustom ? removedIds.flatMap(customIn) : null;
    if (declares) H.setInnerUnsafe(node[ID], text);
    else htmlFragmentInto(node, text);
    // Scripts the fragment parser creates are "already started": they never run, not
    // even when moved into the document later (HTML, innerHTML / insertAdjacentHTML).
    markScriptsStarted(into[ID]);
    if (removed) mutated(into, "childList", { removedNodes: removed, addedNodes: childIds(into).map(wrap) });
    if (isCustom) {
      disconnected(leaving);
      for (const id of H.children(into[ID])) connectCustom(id);
    }
    repinRemoved(removedIds);
  }
  // Where what is in `node` is: the contents of a template, else the node itself.
  const contentsOf = (node) => node instanceof HTMLTemplateElement ? node.content : node;
  // Store a value that already passed its Trusted Types check.
  function withoutTrustedTypes(body) {
    const required = ttRequired;
    ttRequired = false;
    try { body(); } finally { ttRequired = required; }
  }
  const setTrustedAttribute = (el, name, value) => withoutTrustedTypes(() => el.setAttribute(name, value));

  const XHTML = "http://www.w3.org/1999/xhtml";
  const SVGNS = "http://www.w3.org/2000/svg";
  const LS = Symbol("listeners");
  const LSID = Symbol("listenerIds");
  // A node wrapper's listener functions when the bindings keep its listeners.
  const FNS = Symbol("listenerFunctions");
  let nextListener = 1;
  const HS = Symbol("handlers");
  // The event handlers of an object outside the document: type -> { value, listener }.
  const EH = Symbol("eventHandlers");
  const ID = Symbol("node");
  const STYLE = Symbol("style");
  const CE = Symbol("customElement");

  // "Report an exception" (HTML): an `error` event at the window (`ErrorEvent`, cancelable;
  // `onerror` gets the legacy five arguments), and the console unless a listener canceled it.
  // An exception in a listener for that event is only logged. Never throws.
  let reportingError = false;
  // The first place in a script of the page that `error`'s stack names.
  function errorLocation(error) {
    try {
      const stack = error && typeof error.stack === "string" ? error.stack : "";
      for (const line of stack.split("\n")) {
        if (line.length > 4096 || !/^\s*at /.test(line)) continue;
        const m = /(?:^\s*at |\()([^\s()]+):(\d+):(\d+)\)?$/.exec(line);
        if (m === null || m[1].startsWith("bmux:")) continue;
        const [filename, lineno] = H.scriptPlace(m[1], Number(m[2]));
        return { filename, lineno: Number(lineno), colno: Number(m[3]) };
      }
    } catch (e) {}
    return { filename: "", lineno: 0, colno: 0 };
  }
  // `String(error)` and the top of its stack. V8-style stacks (bmux_js) repeat the header on
  // their first lines and QuickJS's do not, so only the frame lines are appended.
  function errorText(error) {
    const head = String(error);
    const stack = error && error.stack ? String(error.stack) : "";
    if (!stack) return head;
    const lines = stack.split("\n");
    const first = lines.findIndex((l) => /^\s*at /.test(l));
    if (first >= 0) return [head, ...lines.slice(first, first + 8)].join("\n");
    return stack.startsWith(head) ? head : head + "\n" + lines.slice(0, 8).join("\n");
  }
  function reportError(error) {
    let text;
    let message;
    try {
      message = error instanceof Error || (error && typeof error === "object" && "message" in error) ? String(error) : "Uncaught " + String(error);
      text = errorText(error);
    } catch (e) {
      message = text = "unprintable exception";
    }
    let canceled = false;
    const where = errorLocation(error);
    if (!reportingError && typeof G.dispatchEvent === "function") {
      reportingError = true;
      try {
        const ev = new ErrorEvent("error", { cancelable: true, message, filename: where.filename, lineno: where.lineno, colno: where.colno, error });
        ev.isTrusted = true;
        canceled = !fire(G, ev);
      } catch (e) {
        // The platform itself is not up yet (or the report failed): log only.
      } finally {
        reportingError = false;
      }
    }
    if (!canceled) H.log(3, "Uncaught " + text, where.filename, where.lineno);
  }

  // Custom element definitions by name and by constructor, and the element
  // an upgrade is constructing.
  const ceDefinitions = new Map();
  const ceByConstructor = new Map();
  let ceUpgrading = null;
  // Connected custom elements keep their wrappers (their identity and state).
  const ceInstances = new Map();

  // ---------- wrappers ----------
  // Shadow roots by id: their wrappers carry the mode, host and adopted sheets.
  const shadowRoots = new Map();
  // The engine's weak wrapper table when it has one (and host object wrappers that carry
  // their node), else WeakRefs and a FinalizationRegistry here.
  const NATIVE_WRAPPERS = H.wrapperTable();
  const NODE_WRAPPER = Symbol("nodeWrapper");
  // The native bindings of the hot DOM surface (bindings.rs), with host object wrappers.
  const B = NATIVE_WRAPPERS ? H.bind : null;
  if (B) B.init(FNS, ID);
  // The script paths the bindings defer to whenever script state matters.
  function syncSlow() {
    if (B) B.slow(observers.length > 0 || ttRequired || ceDefinitions.size > 0);
  }
  const cache = new Map(); // id -> WeakRef(wrapper)
  const pinned = new Set(); // connected wrappers with listeners
  const listened = new Map(); // id -> WeakRef to a wrapper that has listeners
  let finalized = []; // the ids whose wrappers a collection freed, released together
  const registry = new FinalizationRegistry((id) => {
    const entry = cache.get(id);
    if (entry && entry.deref() === undefined) cache.delete(id);
    if (finalized.push(id) > 1) return;
    Promise.resolve().then(() => {
      const ids = finalized;
      finalized = [];
      releaseWrappers(ids);
    });
  });

  function cached(id) {
    if (NATIVE_WRAPPERS) return H.wrapper(id);
    const entry = cache.get(id);
    return entry && entry.deref();
  }
  // Records the wrapper of a node (the engine's table, or a WeakRef that finalizes it).
  function remember(id, obj) {
    if (NATIVE_WRAPPERS) { H.setWrapper(id, obj); return; }
    cache.set(id, new WeakRef(obj));
    registry.register(obj, id);
  }
  // Collections freed the wrappers of `ids` (the engine's table): release what nothing wraps.
  function releaseWrappers(ids) {
    if (listened.size > 0) for (const id of ids) forgetListened(id);
    for (const root of H.detachedRoots(ids)) releaseIfUnreferenced(root);
  }
  // The wrapper of `id` was collected: drop its entry among the listened ones.
  function forgetListened(id) {
    if (listened.size === 0) return;
    const ref = listened.get(id);
    if (ref && ref.deref() === undefined) {
      listened.delete(id);
      if (B) B.listened(id, false);
    }
  }

  function alive(id) {
    return cached(id) !== undefined;
  }

  // Releases the tree at `root`, which is outside the document, unless something wraps a
  // node of it.
  function releaseIfUnreferenced(root) {
    if (H.kind(root) < 0 || alive(root)) return;
    for (const n of H.subtree(root, true)) if (alive(n)) return;
    if (inertDocuments.size === 0) { H.release(root); return; }
    // The host keeps an inert document until no node elsewhere belongs to it.
    const from = H.documentOf(root), document = H.owner(from) < 0 ? from : H.owner(from);
    H.release(root);
    if (document === root) { if (H.kind(root) < 0) inertDocuments.delete(root); }
    else if (document !== mainDocument) releaseIfUnreferenced(document);
  }
  // The id of the page's document. Others are inert: nothing in them runs, loads or is shown.
  // What scripts made has its type and URL here. (The one of the templates' contents has not.)
  let mainDocument = -1;
  const inertDocuments = new Map();
  const PAGE_LIKE = { type: "text/html", url: "about:blank" };
  function aboutDocument(id) { return inertDocuments.get(id) || inertDocuments.get(H.owner(id)) || PAGE_LIKE; }
  // Whether scripts made a document of XML, and then whether node `id` belongs to one.
  let hasXml = false;
  function isXml(id) { return hasXml && aboutDocument(H.documentOf(id)).type !== "text/html"; }

  // The bindings make wrappers once they know the classes (the end of this script).
  let nativeWrap = false;
  function wrap(id) {
    return nativeWrap ? B.wrap(id) : wrapScript(id);
  }
  function wrapScript(id) {
    if (id === null || id === undefined || id < 0) return null;
    const hit = NATIVE_WRAPPERS ? H.wrapper(id) : cached(id);
    if (hit) return hit;
    const shadow = shadowRoots.get(id);
    if (shadow) return shadow;
    const instance = ceInstances.get(id);
    if (instance) return instance;
    const kind = H.kind(id);
    if (kind < 0) return null;
    let obj;
    if (kind === 9) obj = make(aboutDocument(id).isXmlDocument ? documents().XMLDocument : Document, id);
    else if (kind === 3) obj = make(Text, id);
    else if (kind === 8) obj = make(Comment, id);
    else if (kind === 1) obj = createElementWrapper(id);
    else if (kind === 11) obj = make(DocumentFragment, id);
    else if (kind === 4) obj = make(CDATASection, id);
    else if (kind === 7) obj = make(ProcessingInstruction, id);
    else if (kind === 10) obj = make(DocumentType, id);
    else obj = make(Node, id);
    if (!B) remember(id, obj);
    return obj;
  }

  // A new wrapper of class `cls` for node `id`: the bindings make and remember it natively
  // (what its constructor and `remember` do), else its constructor.
  function make(cls, id) {
    return B ? B.make(cls.prototype, id) : new cls(id);
  }

  function createElementWrapper(id) {
    const tag = H.tag(id);
    const ns = H.ns(id);
    if (tag === "bmux-fragment") return make(DocumentFragment, id);
    if (ns === SVGNS) return make(SVG_CLASSES[tag] || SVGGraphicsElement, id);
    const cls = HTML_CLASSES[tag];
    const obj = make(cls || HTMLElement, id);
    const definition = ceDefinitions.get(tag);
    // (Custom elements stay as they are until they are in the page's document.)
    if (definition && H.connected(id)) {
      if (NATIVE_WRAPPERS) H.setWrapper(id, obj); else cache.set(id, new WeakRef(obj));
      upgradeElement(obj, definition);
    }
    return obj;
  }

  function idOf(node) {
    if (!node || node[ID] === undefined) throw new TypeError("parameter is not a Node");
    return node[ID];
  }

  // The prototypes of what scripts get and do not make. Their classes are there when a page
  // first names one (see `interfaces`).
  const kinds = {};
  function kind(name, base = Object.prototype, methods = {}) {
    const prototype = Object.create(base, Object.getOwnPropertyDescriptors(methods));
    for (const key of Object.keys(methods)) Object.defineProperty(prototype, key, { enumerable: false });
    Object.defineProperty(prototype, Symbol.toStringTag, { value: name, configurable: true });
    return (kinds[name] = prototype);
  }
  // Lists are no arrays: they have an index for each item, a `length`, and not much else.
  const AP = Array.prototype;
  const find = (list, test) => { const found = AP.find.call(list, test); return found === undefined ? null : found; };
  function listKind(name, base, methods) {
    const prototype = kind(name, base, methods);
    if (base !== Object.prototype) return prototype;
    Object.defineProperty(prototype, Symbol.iterator, { value: AP.values, writable: true, configurable: true });
    // (A list answers for its own length; who asks here has none.)
    Object.defineProperty(prototype, "length", {
      get() { if (isList(this)) return this.length; throw new TypeError("Illegal invocation"); },
      enumerable: true, configurable: true,
    });
    return prototype;
  }
  const isList = (value) => B ? B.isList(value) : Array.isArray(value);
  const itemAt = { item(index) { index = index >>> 0; return this[index] === undefined ? null : this[index]; } };
  const NodeListKind = listKind("NodeList", Object.prototype, {
    ...itemAt, forEach: AP.forEach, entries: AP.entries, keys: AP.keys, values: AP.values,
  });
  // The first element with the name, as its id or its `name`.
  const namedIn = (list, name) => name === "" ? null : find(list, (el) => el.id === name || el.getAttribute("name") === name);
  const CollectionKind = listKind("HTMLCollection", Object.prototype, {
    ...itemAt, namedItem(name) { return namedIn(this, String(name)); },
  });
  const AttributesKind = listKind("NamedNodeMap", Object.prototype, {
    ...itemAt,
    getNamedItem(name) { return find(this, (attribute) => attribute.name === String(name)); },
    getNamedItemNS(ns, name) { return find(this, (attribute) => attribute.localName === name && attribute.namespaceURI === (ns || null)); },
  });
  // What `list.name` is, when it is nothing else.
  const nameOf = function (name) { const found = this.namedItem(name); return found === null ? undefined : found; };
  const attributeOf = function (name) { const found = this.getNamedItem(name); return found === null ? undefined : found; };
  // A list of `items` that stays as it is.
  function fixedList(prototype, items, names) {
    if (B) return B.list(prototype, items, null, names);
    const list = Object.create(prototype, { length: { value: items.length } });
    for (let i = 0; i < items.length; i++) Object.defineProperty(list, i, { value: items[i], enumerable: true, configurable: true });
    if (!names) return list;
    return new Proxy(list, {
      get: (_, key) => typeof key === "string" && !(key in list) ? names.call(list, key) : Reflect.get(list, key),
      has: (_, key) => key in list || (typeof key === "string" && names.call(list, key) !== undefined),
    });
  }
  // A list of what `items` returns, always: asked again when the tree changed since (or, unless
  // `structure`, an attribute).
  function liveList(prototype, structure, items, names) {
    if (B) return B.list(prototype, null, items, names, structure);
    const list = Object.create(prototype, { length: { value: 0, writable: true, configurable: true } });
    let seen = -1;
    const fresh = () => {
      const version = H.treeVersion(structure);
      if (version < 0 || version !== seen) {
        seen = version;
        const now = items();
        for (let i = now.length; i < list.length; i++) delete list[i];
        list.length = now.length;
        for (let i = 0; i < now.length; i++) Object.defineProperty(list, i, { value: now[i], enumerable: true, configurable: true });
      }
    };
    return new Proxy(list, {
      get(_, key) {
        fresh();
        if (names && typeof key === "string" && !(key in list)) return names.call(list, key);
        return Reflect.get(list, key);
      },
      has(_, key) { fresh(); return key in list || !!names && typeof key === "string" && names.call(list, key) !== undefined; },
      set(_, key, value, receiver) {
        fresh();
        if (key === "length") return "length" in prototype && Reflect.set(prototype, key, value, receiver);
        return !/^\d+$/.test(String(key)) && Reflect.set(list, key, value, receiver);
      },
      deleteProperty(_, key) { fresh(); return !(/^\d+$/.test(String(key)) && key in list) && Reflect.deleteProperty(list, key); },
      ownKeys() { fresh(); return Reflect.ownKeys(list).filter((key) => key !== "length"); },
      getOwnPropertyDescriptor(_, key) { fresh(); return Reflect.getOwnPropertyDescriptor(list, key); },
    });
  }
  const AttrKind = kind("Attr");
  const RecordKind = kind("MutationRecord");
  for (const name of ["DOMStringMap", "Storage", "Location", "History", "Navigator", "Selection", "ResizeObserverEntry", "IntersectionObserverEntry"]) kind(name);

  const nodeList = (ids) => fixedList(NodeListKind, ids.map(wrap));
  // The elements that `ids` returns, always.
  const collection = (ids, structure = true) => liveList(CollectionKind, structure, () => ids().map(wrap), nameOf);
  // The live lists of a node, which are the same each time.
  const CHILDREN = Symbol("children"), CHILD_NODES = Symbol("childNodes");
  function kept(node, key, make) {
    if (node[key] === undefined) Object.defineProperty(node, key, { value: make(), configurable: true });
    return node[key];
  }
  const childrenOf = (node) => kept(node, CHILDREN, () => collection(() => elementIds(node)));
  const elementIds = (node) => childIds(node).filter((id) => H.kind(id) === 1);
  function edgeElement(node, isLast) {
    const ids = childIds(node);
    for (let i = 0; i < ids.length; i++) {
      const id = ids[isLast ? ids.length - 1 - i : i];
      if (H.kind(id) === 1) return wrap(id);
    }
    return null;
  }

  function hasHandlers(node) {
    if (node[LS] && node[LS].size > 0) return true;
    if (B && HOSTED && node[FNS] && B.hasListeners(node[ID])) return true;
    if (node[HS]) for (const fn of node[HS].values()) if (fn) return true;
    return false;
  }

  function pinIfListened(node) {
    if (hasHandlers(node) && H.connected(node[ID])) pinned.add(node);
  }

  function listen(node) {
    if (!listened.has(node[ID])) {
      listened.set(node[ID], new WeakRef(node));
      if (B) B.listened(node[ID], true);
    }
    // It was just given a handler.
    if (!pinned.has(node) && H.connected(node[ID])) pinned.add(node);
  }

  // A listened wrapper is pinned while connected.
  function repinOne(id, ref) {
    const node = ref.deref();
    if (!node) {
      listened.delete(id);
      if (B) B.listened(id, false);
      return;
    }
    if (hasHandlers(node) && H.connected(id)) pinned.add(node); else pinned.delete(node);
  }

  // The children `ids` were removed: release the ones nothing wraps (no wrapper's
  // finalizer will), and unpin the listened wrappers among them (one pass).
  function repinRemoved(ids) {
    for (const id of ids) {
      const kind = H.kind(id);
      if (kind === 3 || kind === 8) {
        // A character node has no subtree: unwrapped, nothing refers to it.
        const ref = listened.get(id);
        if (ref) repinOne(id, ref);
        else if (!alive(id)) H.release(id);
        continue;
      }
      if (listened.size > 0) {
        const ref = listened.get(id);
        if (ref) repinOne(id, ref);
        for (const n of H.subtree(id)) {
          const inner = listened.get(n);
          if (inner) repinOne(n, inner);
        }
      }
      if (!alive(id)) releaseWrappers([id]);
    }
  }

  // The subtree at `id` was connected or disconnected: repin the listened wrappers in it
  // (by walking the listened wrappers when they are few, else the subtree).
  function repin(id) {
    if (listened.size === 0) return;
    if (B && id !== undefined) {
      for (const n of B.listenedIn(id)) {
        const ref = listened.get(n);
        if (ref) repinOne(n, ref);
      }
      return;
    }
    if (listened.size <= 32 || id === undefined) {
      for (const [lid, ref] of listened) repinOne(lid, ref);
      return;
    }
    const at = listened.get(id);
    if (at) repinOne(id, at);
    for (const n of H.subtree(id)) {
      const ref = listened.get(n);
      if (ref) repinOne(n, ref);
    }
  }

  // ---------- mutation observers ----------
  const observers = [];
  let deliveryQueued = false;
  // What is observed, by type of record: who observes a node itself (`at`), and who observes
  // all below one (`below`). Made anew when an observer starts or stops.
  let watched = null;
  function watchedNow() {
    const now = { attributes: null, childList: null, characterData: null };
    for (const obs of observers) {
      for (const [target, opts] of obs._targets) {
        for (const type in now) {
          if (!opts[type]) continue;
          const kind = now[type] || (now[type] = { at: new Map(), below: [] });
          const entry = { obs, target, opts };
          const same = kind.at.get(target);
          if (same) same.push(entry); else kind.at.set(target, [entry]);
          if (opts.subtree) kind.below.push(entry);
        }
      }
    }
    return now;
  }
  function interested(found, entry, name) {
    const { obs, opts } = entry;
    if (name !== null && opts.attributeFilter && !opts.attributeFilter.includes(name)) return found;
    const old = name !== null ? !!opts.attributeOldValue : !!opts.characterDataOldValue;
    if (!found) return new Map([[obs, old]]);
    if (old || !found.has(obs)) found.set(obs, old);
    return found;
  }
  function mutated(target, type, extra) {
    if (observers.length === 0) return;
    const kind = (watched || (watched = watchedNow()))[type];
    if (!kind) return;
    const name = type === "attributes" ? extra.attributeName : null;
    let found = null;
    const at = kind.at.get(target);
    if (at) for (const entry of at) found = interested(found, entry, name);
    const id = target[ID];
    for (const entry of kind.below) {
      if (entry.target !== target && H.contains(entry.target[ID], id)) found = interested(found, entry, name);
    }
    if (!found) return;
    for (const [obs, old] of found) {
      const record = Object.assign({
        __proto__: RecordKind, type, target, previousSibling: null,
        nextSibling: null, attributeName: null, attributeNamespace: null, oldValue: null,
      }, extra);
      record.addedNodes = fixedList(NodeListKind, extra.addedNodes || []);
      record.removedNodes = fixedList(NodeListKind, extra.removedNodes || []);
      if (!old) record.oldValue = null;
      obs._records.push(record);
    }
    if (!deliveryQueued) {
      deliveryQueued = true;
      Promise.resolve().then(deliverMutations);
    }
  }
  function deliverMutations() {
    deliveryQueued = false;
    for (const obs of observers.slice()) {
      if (!obs._records.length) continue;
      const records = obs._records.splice(0);
      try {
        obs._cb.call(obs, records, obs);
      } catch (e) {
        reportError(e);
      }
    }
  }
  class MutationObserver {
    constructor(cb) {
      this._cb = cb;
      this._targets = new Map();
      this._records = [];
    }
    observe(target, options) {
      const opts = Object.assign({}, options || {});
      if (opts.attributeOldValue || opts.attributeFilter) opts.attributes = true;
      if (opts.characterDataOldValue) opts.characterData = true;
      this._targets.set(target, opts);
      watched = null;
      if (!observers.includes(this)) { observers.push(this); syncSlow(); }
    }
    disconnect() {
      this._targets.clear();
      watched = null;
      this._records = [];
      const i = observers.indexOf(this);
      if (i >= 0) { observers.splice(i, 1); syncSlow(); }
    }
    takeRecords() {
      return this._records.splice(0);
    }
  }

  // ---------- events ----------
  const NONE = 0, CAPTURING = 1, AT_TARGET = 2, BUBBLING = 3;
  class Event {
    constructor(type, init) {
      if (arguments.length === 0) throw new TypeError("Event requires a type");
      init = init || {};
      this.type = String(type);
      this.bubbles = !!init.bubbles;
      this.cancelable = !!init.cancelable;
      this.composed = !!init.composed;
      this.defaultPrevented = false;
      this.isTrusted = false;
      this.target = null;
      this.currentTarget = null;
      this.eventPhase = NONE;
      this.timeStamp = performance.now();
      this._stop = false;
      this._stopNow = false;
      this._passive = false;
    }
    get srcElement() { return this.target; }
    get returnValue() { return !this.defaultPrevented; }
    set returnValue(v) { if (!v) this.preventDefault(); }
    get cancelBubble() { return this._stop; }
    set cancelBubble(v) { if (v) this._stop = true; }
    preventDefault() {
      if (this.cancelable && !this._passive) this.defaultPrevented = true;
    }
    stopPropagation() { this._stop = true; }
    stopImmediatePropagation() { this._stop = true; this._stopNow = true; }
    composedPath() {
      if (this._pathIds) { this._path = this._pathIds.map(unhosted); this._pathIds = null; }
      return this._path ? this._path.slice() : [];
    }
    initEvent(type, bubbles, cancelable) {
      this.type = String(type);
      this.bubbles = !!bubbles;
      this.cancelable = !!cancelable;
    }
  }
  Event.NONE = NONE; Event.CAPTURING_PHASE = CAPTURING; Event.AT_TARGET = AT_TARGET; Event.BUBBLING_PHASE = BUBBLING;
  class CustomEvent extends Event {
    constructor(type, init) { super(type, init); this.detail = init && init.detail !== undefined ? init.detail : null; }
    initCustomEvent(type, bubbles, cancelable, detail) { this.initEvent(type, bubbles, cancelable); this.detail = detail; }
  }
  class UIEvent extends Event {
    constructor(type, init) { super(type, init); this.view = (init && init.view) || null; this.detail = (init && init.detail) || 0; }
  }
  const modifierInit = (self, init) => {
    self.ctrlKey = !!init.ctrlKey; self.shiftKey = !!init.shiftKey;
    self.altKey = !!init.altKey; self.metaKey = !!init.metaKey;
  };
  class MouseEvent extends UIEvent {
    constructor(type, init) {
      super(type, init);
      init = init || {};
      this.clientX = init.clientX || 0; this.clientY = init.clientY || 0;
      this.screenX = init.screenX || this.clientX; this.screenY = init.screenY || this.clientY;
      this.pageX = this.clientX; this.pageY = this.clientY + viewTop();
      this.x = this.clientX; this.y = this.clientY;
      this.offsetX = init.offsetX || 0; this.offsetY = init.offsetY || 0;
      this.movementX = 0; this.movementY = 0;
      this.button = init.button || 0; this.buttons = init.buttons || 0;
      this.relatedTarget = init.relatedTarget || null;
      modifierInit(this, init);
    }
    getModifierState(k) { return { Control: this.ctrlKey, Shift: this.shiftKey, Alt: this.altKey, Meta: this.metaKey }[k] || false; }
    // A trusted event the host built computes its offsets from its target's box when read.
    get offsetX() { return this._otarget ? this._ox - offsetBox(this).left : 0; }
    set offsetX(v) { Object.defineProperty(this, "offsetX", { value: v, writable: true, enumerable: true, configurable: true }); }
    get offsetY() { return this._otarget ? this._oy - offsetBox(this).top : 0; }
    set offsetY(v) { Object.defineProperty(this, "offsetY", { value: v, writable: true, enumerable: true, configurable: true }); }
  }
  function offsetBox(ev) {
    if (!ev._orect) Object.defineProperty(ev, "_orect", { value: clientRect(ev._otarget), configurable: true });
    return ev._orect;
  }
  class PointerEvent extends MouseEvent {
    constructor(type, init) {
      super(type, init);
      init = init || {};
      this.pointerId = init.pointerId || 1; this.pointerType = init.pointerType || "mouse";
      this.isPrimary = init.isPrimary !== false; this.width = 1; this.height = 1; this.pressure = 0;
    }
  }
  class WheelEvent extends MouseEvent {
    constructor(type, init) { super(type, init); init = init || {}; this.deltaX = init.deltaX || 0; this.deltaY = init.deltaY || 0; this.deltaZ = 0; this.deltaMode = 0; }
  }
  class KeyboardEvent extends UIEvent {
    constructor(type, init) {
      super(type, init);
      init = init || {};
      this.key = init.key || ""; this.code = init.code || ""; this.location = 0;
      this.repeat = !!init.repeat; this.isComposing = false;
      modifierInit(this, init);
      const k = this.key.length === 1 ? this.key.toUpperCase().charCodeAt(0) : ({ Enter: 13, Escape: 27, Backspace: 8, Tab: 9, " ": 32, ArrowLeft: 37, ArrowUp: 38, ArrowRight: 39, ArrowDown: 40, Delete: 46 }[this.key] || 0);
      this.keyCode = k; this.which = k; this.charCode = this.key.length === 1 ? this.key.charCodeAt(0) : 0;
    }
    getModifierState(k) { return { Control: this.ctrlKey, Shift: this.shiftKey, Alt: this.altKey, Meta: this.metaKey }[k] || false; }
  }
  class FocusEvent extends UIEvent {
    constructor(type, init) { super(type, init); this.relatedTarget = (init && init.relatedTarget) || null; }
  }
  class InputEvent extends UIEvent {
    constructor(type, init) { super(type, init); init = init || {}; this.data = init.data === undefined ? null : init.data; this.inputType = init.inputType || ""; this.isComposing = false; }
  }
  class SubmitEvent extends Event {
    constructor(type, init) { super(type, init); this.submitter = (init && init.submitter) || null; }
  }
  class ErrorEvent extends Event {
    constructor(type, init) {
      super(type, init);
      init = init || {};
      this.message = init.message === undefined ? "" : String(init.message);
      this.filename = init.filename === undefined ? "" : String(init.filename);
      this.lineno = init.lineno >>> 0; this.colno = init.colno >>> 0;
      this.error = init.error;
    }
  }
  class PromiseRejectionEvent extends Event {
    constructor(type, init) {
      if (!init || !("promise" in init)) throw new TypeError("Failed to construct 'PromiseRejectionEvent': required member promise is undefined.");
      super(type, init);
      this.promise = init.promise;
      this.reason = init.reason;
    }
  }
  // CSS Contain 2 §4.1: fired at a `content-visibility: auto` element when it starts or
  // stops skipping its contents.
  const cvSkipped = Symbol("skipped");
  class ContentVisibilityAutoStateChangeEvent extends Event {
    constructor(type, init) { super(type, init); this[cvSkipped] = !!(init && init.skipped); }
    get skipped() { return this[cvSkipped]; }
  }
  class PopStateEvent extends Event {
    constructor(type, init) { super(type, init); this.state = init && init.state !== undefined ? init.state : null; this.hasUAVisualTransition = false; }
  }
  class HashChangeEvent extends Event {
    constructor(type, init) { super(type, init); init = init || {}; this.oldURL = init.oldURL === undefined ? "" : String(init.oldURL); this.newURL = init.newURL === undefined ? "" : String(init.newURL); }
  }
  class PageTransitionEvent extends Event {
    constructor(type, init) { super(type, init); this.persisted = !!(init && init.persisted); }
  }
  class MessageEvent extends Event {
    constructor(type, init) {
      super(type, init);
      init = init || {};
      this.data = init.data === undefined ? null : init.data;
      this.origin = init.origin === undefined ? "" : String(init.origin);
      this.lastEventId = init.lastEventId === undefined ? "" : String(init.lastEventId);
      this.source = init.source || null;
      this.ports = init.ports ? Array.from(init.ports) : [];
    }
  }
  class CompositionEvent extends UIEvent {
    constructor(type, init) { super(type, init); this.data = (init && init.data) || ""; }
  }
  class StorageEvent extends Event {
    constructor(type, init) { super(type, init); init = init || {}; this.key = init.key === undefined ? null : init.key; this.oldValue = init.oldValue === undefined ? null : init.oldValue; this.newValue = init.newValue === undefined ? null : init.newValue; this.url = init.url || ""; this.storageArea = init.storageArea || null; }
  }
  class ProgressEvent extends Event {
    constructor(type, init) { super(type, init); init = init || {}; this.loaded = init.loaded || 0; this.total = init.total || 0; this.lengthComputable = !!init.lengthComputable; }
  }

  const inlineHandlers = new Map(); // source -> compiled function
  function attributeHandler(node, type) {
    // The window's are on the body.
    const isWindow = node === G;
    const id = !isWindow ? node[ID] : WINDOW_EVENTS.has(type) ? H.bodyWith("on" + type) : -1;
    if (id === undefined || id < 0 || H.kind(id) !== 1) return null;
    const source = H.getAttr(id, "on" + type);
    if (source === undefined || source === null) return null;
    // CSP `script-src-attr`: a refused handler is never compiled.
    if (!H.allowsInlineHandler(id, source)) return null;
    const isError = isWindow && type === "error";
    const key = isError ? "error:" + source : source;
    let fn = inlineHandlers.get(key);
    if (!fn) {
      try {
        // Not a string compilation CSP's 'unsafe-eval' governs: `script-src-attr` did.
        internalCompile = true;
        try { fn = isError ? new NativeFunction("event", "source", "lineno", "colno", "error", source) : new NativeFunction("event", source); } finally { internalCompile = false; }
      } catch (e) {
        reportError(e);
        return null;
      }
      if (inlineHandlers.size > 512) inlineHandlers.clear();
      inlineHandlers.set(key, fn);
    }
    return fn;
  }

  // The HTML event loop performs a microtask checkpoint whenever a callback
  // returns to an empty JavaScript stack: after each listener of a host
  // event, each timer, each animation frame callback.
  let hostTask = false;
  let callbackDepth = 0;
  // (Not within another: a microtask runs to its end, also one that dispatches an event.)
  let isAtCheckpoint = false;
  function checkpoint() {
    if (isAtCheckpoint) return;
    isAtCheckpoint = true;
    try { H.checkpoint(); } finally { isAtCheckpoint = false; }
  }
  function callback(fn, thisArg, args) {
    callbackDepth++;
    try {
      return fn.apply(thisArg, args);
    } finally {
      callbackDepth--;
      if (callbackDepth === 0 && hostTask) checkpoint();
    }
  }
  // `callback(fn, thisArg, [arg])` without the array.
  function callbackWith(fn, thisArg, arg) {
    callbackDepth++;
    try {
      return fn.call(thisArg, arg);
    } finally {
      callbackDepth--;
      if (callbackDepth === 0 && hostTask) checkpoint();
    }
  }
  // (Entry points take at most six arguments.)
  function hostEntry(fn) {
    return function (a, b, c, d, e, f) {
      const outer = hostTask;
      hostTask = true;
      try { return fn.call(this, a, b, c, d, e, f); } finally { hostTask = outer; }
    };
  }

  function callListener(node, l, ev, passive) {
    ev._passive = passive;
    try {
      if (typeof l.fn === "function") callbackWith(l.fn, node, ev);
      else if (l.fn && typeof l.fn.handleEvent === "function") callbackWith(l.fn.handleEvent, l.fn, ev);
    } catch (e) {
      reportError(e);
    }
    ev._passive = false;
  }

  function handlerOf(node, type) {
    if (node[HS] && node[HS].has(type)) return node[HS].get(type);
    if (Object.prototype.hasOwnProperty.call(node, "on" + type)) return node["on" + type];
    return WINDOW_EVENTS.has(type) && node instanceof HTMLBodyElement ? null : attributeHandler(node, type);
  }

  function runHandler(node, ev) {
    const handler = handlerOf(node, ev.type);
    if (typeof handler === "function") {
      try {
        // The window's `onerror` is an OnErrorEventHandler: it gets the message, source,
        // line, column and error of an ErrorEvent, and returning true cancels it.
        if (node === G && ev.type === "error" && ev instanceof ErrorEvent) {
          if (callback(handler, node, [ev.message, ev.filename, ev.lineno, ev.colno, ev.error]) === true) ev.preventDefault();
          return;
        }
        const result = callbackWith(handler, node, ev);
        if (result === false) ev.preventDefault();
      } catch (e) {
        reportError(e);
      }
    }
  }

  function invoke(node, ev, phase) {
    ev.currentTarget = node;
    ev.eventPhase = phase;
    const all = node[LS] && node[LS].get(ev.type);
    if (all && all.length) {
      for (const l of all.slice()) {
        if (l.removed) continue;
        if (phase === CAPTURING && !l.capture) continue;
        if (phase === BUBBLING && l.capture) continue;
        if (l.once) removeListener(node, ev.type, l);
        callListener(node, l, ev, l.passive);
        if (ev._stopNow) return;
      }
    }
    // (Those of objects outside the document are among the listeners.)
    if (phase !== CAPTURING && (node[ID] !== undefined || node === G)) runHandler(node, ev);
  }

  const hostedId = (target) => (target === G ? -2 : target[ID]);
  const unhosted = (id) => (id === -2 ? G : wrap(id));

  // An event handler is a listener of the document from when it is set (`H.handler`). One that
  // an attribute or a function declared as `onload` gave registers before the next listener for
  // its type is added, or here: the first time such an event reaches its node.
  function registerHandler(node, type) {
    if (node && typeof handlerOf(node, type) === "function") H.handler(hostedId(node), type, true);
  }

  // The event types whose handler properties the platform defines on nodes.
  const HANDLER_TYPES = new Set();
  // Those of the window that the body's properties and attributes set.
  const WINDOW_EVENTS = new Set();
  // A dispatch through the document: it builds the path and hands out listeners one at a
  // time.
  function fireHosted(target, ev) {
    if (B) return B.fireHosted(target, ev, HANDLER_TYPES.has(ev.type));
    return fireHostedScript(target, ev);
  }
  function fireHostedScript(target, ev) {
    const related = ev.relatedTarget && (ev.relatedTarget === G || ev.relatedTarget[ID] !== undefined)
      ? hostedId(ev.relatedTarget) : -1;
    const begun = H.dispatchBegin(hostedId(target), ev.type, ev.bubbles, ev.cancelable, ev.composed, ev.isTrusted, related);
    if (!begun) return true;
    const handle = begun[0];
    const ids = begun.slice(1);
    // The path's wrappers only when the page asks for it (`composedPath`).
    ev._path = null;
    ev._pathIds = ids;
    ev.target = target;
    // Event handlers register on first use. Only nodes with a live wrapper can have handler
    // properties; the rest only handler attributes, which the document finds in one pass.
    const type = ev.type;
    const onType = "on" + type;
    const withAttr = H.withAttr(ids, onType);
    for (const id of ids) {
      let node = id === -2 ? G : cached(id) || shadowRoots.get(id);
      const property = node && ((node[HS] && node[HS].has(type)) || Object.prototype.hasOwnProperty.call(node, onType));
      if (!property && (withAttr.length === 0 || !withAttr.includes(id))) continue;
      registerHandler(node || wrap(id), type);
    }
    for (;;) {
      const step = H.dispatchNext(handle, ev._stop, ev._stopNow, ev.defaultPrevented);
      if (!step) break;
      const node = unhosted(step[0]);
      if (!node) continue;
      ev.currentTarget = node;
      ev.target = step[1] === -1 ? null : unhosted(step[1]);
      if (step[2] !== -1 && "relatedTarget" in ev) ev.relatedTarget = unhosted(step[2]);
      ev.eventPhase = step[3];
      if (step[4] === 0) {
        if (ev.eventPhase !== CAPTURING) runHandler(node, ev);
        continue;
      }
      const l = node[LSID] && node[LSID].get(step[4]);
      if (!l || l.removed) continue;
      if (l.once) removeListener(node, ev.type, l);
      callListener(node, l, ev, step[5] === 1);
    }
    ev.currentTarget = null;
    ev.eventPhase = NONE;
    return H.dispatchFinish(handle, ev._stop, ev._stopNow, ev.defaultPrevented);
  }

  function eventParent(node, ev) {
    if (node === G) return null;
    if (node[ID] === undefined) return null;
    if (H.kind(node[ID]) === 9) return ev.type === "load" ? null : G;
    return wrap(H.parent(node[ID]));
  }

  function fire(target, ev) {
    if (HOSTED && (target === G || (target && target[ID] !== undefined))) return fireHosted(target, ev);
    ev.target = target;
    const path = [];
    for (let n = target; n; n = eventParent(n, ev)) path.push(n);
    ev._path = path;
    ev._pathIds = null;
    for (let i = path.length - 1; i > 0 && !ev._stop; i--) invoke(path[i], ev, CAPTURING);
    if (!ev._stop) invoke(path[0], ev, AT_TARGET);
    if (ev.bubbles) for (let i = 1; i < path.length && !ev._stop; i++) invoke(path[i], ev, BUBBLING);
    ev.currentTarget = null;
    ev.eventPhase = NONE;
    return !ev.defaultPrevented;
  }

  function removeListener(node, type, l) {
    const all = node[LS] && node[LS].get(type);
    if (!all) return;
    const i = all.indexOf(l);
    if (i >= 0) all.splice(i, 1);
    l.removed = true;
    if (l.hosted) {
      H.unlisten(hostedId(node), type, l.id, l.capture);
      node[LSID].delete(l.id);
    }
    if (all.length === 0) node[LS].delete(type);
    if (!hasHandlers(node)) pinned.delete(node);
  }

  const EventTargetMethods = {
    addEventListener(type, fn, options) {
      if (!fn) return;
      let capture = false, once = false, passive = false, explicit = false, signal = null;
      if (typeof options === "boolean") capture = options;
      else if (options && typeof options === "object") {
        capture = !!options.capture;
        once = !!options.once;
        passive = !!options.passive;
        explicit = "passive" in options;
        signal = options.signal;
      } else capture = !!(options && options.capture);
      let ls = this[LS];
      if (!ls) {
        Object.defineProperty(this, LS, { value: new Map(), configurable: true });
        ls = this[LS];
      }
      let all = ls.get(type);
      if (!all) ls.set(type, (all = []));
      for (let i = 0; i < all.length; i++) if (all[i].fn === fn && all[i].capture === capture) return;
      const l = { fn, capture, once, passive, removed: false, id: 0, hosted: false };
      all.push(l);
      const id = this[ID];
      if (HOSTED && (this === G || id !== undefined)) {
        l.id = nextListener++;
        l.hosted = true;
        let byId = this[LSID];
        if (!byId) {
          Object.defineProperty(this, LSID, { value: new Map(), configurable: true });
          byId = this[LSID];
        }
        byId.set(l.id, l);
        H.listen(id === undefined ? -2 : id, type, l.id, capture, once, explicit ? passive : undefined);
      }
      if (signal) signal.addEventListener("abort", () => removeListener(this, type, l));
      if (id !== undefined) listen(this);
      if ((type === "load" || type === "error") && this.localName === "img") expectImage(this);
    },
    removeEventListener(type, fn, options) {
      const capture = typeof options === "boolean" ? options : !!(options && options.capture);
      const all = this[LS] && this[LS].get(type);
      if (!all) return;
      const l = all.find((x) => x.fn === fn && x.capture === capture);
      if (l) removeListener(this, type, l);
    },
    dispatchEvent(ev) {
      if (!(ev instanceof Event)) throw new TypeError("dispatchEvent needs an Event");
      ev.isTrusted = false;
      return fire(this, ev);
    },
  };

  class EventTarget {
    // Node wrappers are the engine's host objects (holding their node) when it has them.
    constructor(token = undefined, id = undefined) {
      if (token === NODE_WRAPPER && NATIVE_WRAPPERS) return H.hostObject(new.target.prototype, id);
    }
  }
  Object.assign(EventTarget.prototype, EventTargetMethods);

  // HTML's event handlers of objects outside the document (`socket.onmessage`): a handler is a
  // listener from when it is set until it is set to null, and keeps its place among the others
  // when it is replaced.
  function setEventHandler(target, type, value) {
    let handlers = target[EH];
    const old = handlers && handlers.get(type);
    if (typeof value !== "function" && (typeof value !== "object" || value === null)) {
      if (!old) return;
      handlers.delete(type);
      removeListener(target, type, old.listener);
      return;
    }
    if (old) { old.value = value; return; }
    if (!handlers) {
      handlers = new Map();
      Object.defineProperty(target, EH, { value: handlers });
    }
    const handler = { value, listener: null };
    // (The function is this handler's own, so scripts cannot add or remove the same listener.)
    const run = function (ev) {
      if (typeof handler.value === "function" && handler.value.call(this, ev) === false) ev.preventDefault();
    };
    EventTargetMethods.addEventListener.call(target, type, run);
    handler.listener = target[LS].get(type).at(-1);
    handlers.set(type, handler);
  }
  // Gives the objects of `cls` a property `on<type>` for each of the space-separated `types`.
  function defineHandlers(cls, types) {
    for (const type of types.split(" ")) {
      Object.defineProperty(cls.prototype, "on" + type, {
        configurable: true,
        enumerable: true,
        get() { const handler = this[EH] && this[EH].get(type); return handler ? handler.value : null; },
        set(value) { setEventHandler(this, type, value); },
      });
    }
  }

  class AbortSignal extends EventTarget {
    constructor() { super(); this.aborted = false; this.reason = undefined; }
    throwIfAborted() { if (this.aborted) throw this.reason; }
    static abort(reason) { const c = new AbortController(); c.abort(reason); return c.signal; }
    static timeout(ms) {
      ms = Math.trunc(Number(ms));
      if (!(ms >= 0 && ms <= Number.MAX_SAFE_INTEGER)) throw new TypeError("Failed to execute 'timeout' on 'AbortSignal': the delay is outside the range of an unsigned integer.");
      const c = new AbortController(); later(() => c.abort(new DOMException("timed out", "TimeoutError")), ms); return c.signal;
    }
  }
  defineHandlers(AbortSignal, "abort");
  class AbortController {
    constructor() { this.signal = new AbortSignal(); }
    abort(reason) {
      if (this.signal.aborted) return;
      this.signal.aborted = true;
      this.signal.reason = reason === undefined ? new DOMException("aborted", "AbortError") : reason;
      fire(this.signal, new Event("abort"));
    }
  }

  class DOMException extends Error {
    constructor(message, name) {
      super(message === undefined ? "" : String(message));
      this.name = name || "Error";
      this.code = { IndexSizeError: 1, HierarchyRequestError: 3, NoModificationAllowedError: 7, NotFoundError: 8, NotSupportedError: 9, InvalidStateError: 11, SyntaxError: 12, QuotaExceededError: 22, AbortError: 20, TimeoutError: 23, DataCloneError: 25 }[this.name] || 0;
    }
    get [Symbol.toStringTag]() { return "DOMException"; }
  }

  // ---------- nodes ----------
  const VOID = new Set(["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr"]);
  const RAW = new Set(["script", "style", "xmp", "iframe", "noembed", "noframes", "plaintext"]);
  const escText = (s) => String(s).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/\u00a0/g, "&nbsp;");
  const escAttr = (s) => String(s).replace(/&/g, "&amp;").replace(/"/g, "&quot;").replace(/\u00a0/g, "&nbsp;");

  // (With a list of what comes next, nodes and end tags: trees can be deeper than the stack.)
  function serialize(root, out) {
    const next = [root];
    const inside = (id) => {
      const kids = H.children(id);
      for (let i = kids.length - 1; i >= 0; i--) next.push(kids[i]);
    };
    while (next.length > 0) {
      const id = next.pop();
      if (typeof id === "string") { out.push(id); continue; }
      const kind = H.kind(id);
      if (kind === 3) {
        const p = H.parent(id);
        const ptag = p >= 0 ? H.tag(p) : null;
        out.push(ptag && RAW.has(ptag) ? H.text(id) : escText(H.text(id)));
      } else if (kind === 8) {
        out.push("<!--" + H.text(id) + "-->");
      } else if (kind === 4) out.push(escText(H.text(id)));
      else if (kind === 7) out.push("<?" + H.names(id)[0] + " " + H.text(id) + ">");
      else if (kind === 10) out.push("<!DOCTYPE " + H.names(id)[0] + ">");
      else if (kind === 1) {
        const tag = qualifiedName(id);
        if (tag === "bmux-fragment") { inside(id); continue; }
        const svg = H.ns(id) === SVGNS;
        out.push("<" + tag);
        if (tag === "svg" && H.getAttr(id, "xmlns") === undefined) out.push(' xmlns="' + SVGNS + '"');
        for (const name of H.attrNames(id)) out.push(" " + name + '="' + escAttr(H.getAttr(id, name)) + '"');
        out.push(">");
        if (!svg && VOID.has(tag)) continue;
        next.push("</" + tag + ">");
        const contents = tag === "template" ? H.contents(id) : -1;
        inside(contents < 0 ? id : contents);
      } else if (kind === 9 || kind === 11) inside(id);
    }
  }

  // The name of an element with its prefix, unless it is one of HTML.
  function qualifiedName(id) {
    if (H.ns(id) === XHTML) return H.tag(id);
    const [prefix, name] = H.names(id);
    return prefix === "" ? name : prefix + ":" + name;
  }

  function textOf(id) {
    return H.text(id);
  }

  function childIds(node) {
    return H.children(node[ID]);
  }

  // Inserts `nodes` before `ref`, which observers hear of as one change.
  function insertNodes(parent, nodes, ref) {
    if (observers.length === 0 || nodes.length === 0) {
      for (const node of nodes) insertNode(parent, node, ref);
      return;
    }
    const nextSibling = ref || null;
    const before = () => nextSibling ? nextSibling.previousSibling : parent.lastChild;
    let previousSibling = before();
    while (previousSibling && nodes.includes(previousSibling)) previousSibling = previousSibling.previousSibling;
    if (nodes.length > 1) takeOut(nodes, parent);
    for (const node of nodes) insertNode(parent, node, ref, true);
    mutated(parent, "childList", { addedNodes: nodes, previousSibling, nextSibling });
  }
  // Nodes that come together leave where they are first.
  function takeOut(nodes, parent) {
    for (const node of nodes) {
      if (node.contains(parent)) throw new DOMException("The new child element contains the parent.", "HierarchyRequestError");
    }
    for (const node of nodes) removeNode(node);
  }
  // What `append` and the like are given, as the nodes to insert.
  function nodesOf(given) {
    const nodes = [];
    for (let node of given) {
      node = toNode(node);
      if (node instanceof DocumentFragment) for (const id of childIds(node)) nodes.push(wrap(id));
      else {
        const at = nodes.indexOf(node);
        if (at >= 0) nodes.splice(at, 1);
        nodes.push(node);
      }
    }
    return nodes;
  }
  function replaceAll(parent, given) {
    const nodes = nodesOf(given), removedNodes = childIds(parent).map(wrap);
    for (const node of nodes) {
      if (node.contains(parent)) throw new DOMException("The new child element contains the parent.", "HierarchyRequestError");
    }
    for (const node of removedNodes) if (H.parent(node[ID]) === parent[ID]) removeNode(node, true);
    for (const node of nodes) insertNode(parent, node, null, true);
    if (removedNodes.length > 0 || nodes.length > 0) mutated(parent, "childList", { addedNodes: nodes, removedNodes });
  }
  // (`isPart`: of a change that is recorded as a whole.)
  function insertNode(parent, node, ref, isPart) {
    const pid = parent[ID];
    if (node instanceof DocumentFragment) {
      const kids = childIds(node).map(wrap);
      if (isPart) for (const k of kids) insertNode(parent, k, ref, true);
      else insertNodes(parent, kids, ref);
      return node;
    }
    const cid = idOf(node);
    if (B && observers.length === 0 && ceDefinitions.size === 0) {
      // The bindings check and insert; nothing observes or reacts.
      const inserted = B.insert(parent, node, ref);
      if (inserted !== false) {
        repin(cid);
        if (inserted !== true) runScripts(inserted);
      }
      return node;
    }
    if (ref !== null && ref !== undefined && H.parent(ref[ID]) !== pid) {
      throw new DOMException("The node before which the new node is to be inserted is not a child of this node.", "NotFoundError");
    }
    for (let a = pid, steps = 1; a >= 0; a = H.owner(a), steps++) {
      if (a === cid) throw new DOMException("The new child element contains the parent.", "HierarchyRequestError");
      // (Only a node with something inside contains another one: asked in deep trees.)
      if (steps === 32 && H.children(cid).length === 0 && H.contents(cid) < 0) break;
    }
    const oldParent = H.parent(cid);
    const leaving = ceDefinitions.size && H.connected(cid) ? customIn(cid) : null;
    if (oldParent >= 0 && observers.length > 0) {
      mutated(wrap(oldParent), "childList", { removedNodes: [node], previousSibling: node.previousSibling, nextSibling: node.nextSibling });
    }
    H.insert(pid, cid, ref ? ref[ID] : -1);
    if (leaving) disconnected(leaving);
    if (!isPart && observers.length > 0) {
      mutated(parent, "childList", { addedNodes: [node], previousSibling: node.previousSibling, nextSibling: ref || null });
    }
    if (H.connected(cid)) {
      repin(cid);
      if (ceDefinitions.size) connectCustom(cid);
      runInsertedScripts(cid);
    }
    return node;
  }

  function removeNode(node, isPart) {
    const id = node[ID];
    const p = H.parent(id);
    if (p < 0) return node;
    const parent = wrap(p);
    const leaving = ceDefinitions.size && H.connected(id) ? customIn(id) : null;
    const record = isPart || observers.length === 0 ? null : { removedNodes: [node], previousSibling: node.previousSibling, nextSibling: node.nextSibling };
    H.remove(id);
    if (record) mutated(parent, "childList", record);
    if (leaving) disconnected(leaving);
    repin(id);
    return node;
  }

  function toNode(v) {
    return v instanceof Node ? v : G.document.createTextNode(String(v));
  }

  class Node extends EventTarget {
    constructor(id) {
      super(NODE_WRAPPER, id);
      Object.defineProperty(this, ID, { value: id });
    }
    get nodeType() { const k = H.kind(this[ID]); return k < 0 ? 1 : k; }
    get nodeName() {
      const k = H.kind(this[ID]);
      if (k === 3) return "#text";
      if (k === 8) return "#comment";
      if (k === 9) return "#document";
      if (k === 4) return "#cdata-section";
      return k === 7 || k === 10 ? H.names(this[ID])[0] : this.tagName;
    }
    get ownerDocument() {
      const id = H.documentOf(this[ID]);
      return id === mainDocument ? this === G.document ? null : G.document : id === this[ID] ? null : wrap(id);
    }
    get parentNode() { return wrap(H.parent(this[ID])); }
    get parentElement() { const p = H.parent(this[ID]); return p >= 0 && H.kind(p) === 1 ? wrap(p) : null; }
    get childNodes() { return kept(this, CHILD_NODES, () => liveList(NodeListKind, true, () => childIds(this).map(wrap))); }
    get firstChild() { const c = childIds(this); return c.length ? wrap(c[0]) : null; }
    get lastChild() { const c = childIds(this); return c.length ? wrap(c[c.length - 1]) : null; }
    get nextSibling() {
      const p = H.parent(this[ID]);
      if (p < 0) return null;
      const c = H.children(p);
      const i = c.indexOf(this[ID]);
      return i >= 0 && i + 1 < c.length ? wrap(c[i + 1]) : null;
    }
    get previousSibling() {
      const p = H.parent(this[ID]);
      if (p < 0) return null;
      const c = H.children(p);
      const i = c.indexOf(this[ID]);
      return i > 0 ? wrap(c[i - 1]) : null;
    }
    get isConnected() { return H.inDocument(this[ID]); }
    get textContent() { const k = H.kind(this[ID]); return k === 9 || k === 10 ? null : textOf(this[ID]); }
    set textContent(v) {
      const k = H.kind(this[ID]);
      if (ttRequired && k === 1 && H.tag(this[ID]) === "script") v = trusted("TrustedScript", v === null || v === undefined ? "" : v, "HTMLScriptElement textContent");
      const text = v === null || v === undefined ? "" : String(v);
      if (k === 9 || k === 10) return;
      if (hasData(k)) {
        const old = H.text(this[ID]);
        H.setText(this[ID], text);
        mutated(this, "characterData", { oldValue: old });
        return;
      }
      // Wrappers for the old children only when an observer records them.
      const removedIds = H.children(this[ID]);
      const removed = observers.length ? removedIds.map(wrap) : null;
      if (text === "") {
        for (const c of removedIds) H.remove(c);
      } else {
        H.setText(this[ID], text);
      }
      if (removed) mutated(this, "childList", { removedNodes: removed, addedNodes: childIds(this).map(wrap) });
      repinRemoved(removedIds);
    }
    get nodeValue() { return hasData(H.kind(this[ID])) ? H.text(this[ID]) : null; }
    set nodeValue(v) { if (hasData(H.kind(this[ID]))) this.textContent = v; }
    hasChildNodes() { return childIds(this).length > 0; }
    appendChild(c) { return insertNode(this, c, null); }
    insertBefore(c, ref) { return insertNode(this, c, ref || null); }
    removeChild(c) {
      if (!c || H.parent(idOf(c)) !== this[ID]) throw new DOMException("The node to be removed is not a child of this node.", "NotFoundError");
      return removeNode(c);
    }
    replaceChild(n, old) {
      if (!old || H.parent(idOf(old)) !== this[ID]) throw new DOMException("The node to be replaced is not a child of this node.", "NotFoundError");
      for (let id = H.first(idOf(n)) < 0 && H.contents(n[ID]) < 0 ? -1 : this[ID]; id >= 0; id = H.owner(id)) {
        if (id === n[ID]) throw new DOMException("The new child element contains the parent.", "HierarchyRequestError");
      }
      const kind = H.kind(n[ID]), isInDocument = H.kind(this[ID]) === 9;
      if (kind === 9 || kind === (isInDocument ? 3 : 10)) throw new DOMException("This node cannot be inserted here.", "HierarchyRequestError");
      let next = H.next(old[ID]);
      if (next === n[ID]) next = H.next(next);
      const nextSibling = next < 0 ? null : wrap(next);
      if (observers.length === 0) {
        removeNode(old);
        insertNode(this, n, H.parent(next) === this[ID] ? nextSibling : null);
        return old;
      }
      let previousSibling = old.previousSibling;
      if (previousSibling === n) previousSibling = n.previousSibling;
      const addedNodes = nodesOf([n]);
      removeNode(old, true);
      for (const node of addedNodes) insertNode(this, node, H.parent(next) === this[ID] ? nextSibling : null, true);
      mutated(this, "childList", { addedNodes, removedNodes: [old], previousSibling, nextSibling });
      return old;
    }
    contains(o) {
      if (!o || o[ID] === undefined) return false;
      return H.contains(this[ID], o[ID]);
    }
    getRootNode() { let r = this[ID]; for (let p = H.parent(r); p >= 0; p = H.parent(r)) r = p; return wrap(r); }
    compareDocumentPosition(o) {
      if (o === this) return 0;
      const chain = (n) => { const c = []; for (let id = n[ID]; id >= 0; id = H.parent(id)) c.push(id); return c.reverse(); };
      const a = chain(this), b = chain(o);
      if (a[0] !== b[0]) return 1 | 32 | (a[0] < b[0] ? 4 : 2);
      let i = 0;
      while (i < a.length && i < b.length && a[i] === b[i]) i++;
      if (i === a.length) return 4 | 16; // o is a descendant: following + contained_by
      if (i === b.length) return 2 | 8; // o is an ancestor: preceding + contains
      const kids = H.children(a[i - 1]);
      return kids.indexOf(b[i]) > kids.indexOf(a[i]) ? 4 : 2;
    }
    isSameNode(o) { return o === this; }
    isEqualNode(o) { return !!o && o.nodeType === this.nodeType && serializeNode(this) === serializeNode(o); }
    normalize() {
      // What it changes, for the observers: [text, its data, the texts that go into it].
      const changes = [];
      if (observers.length > 0) {
        for (const parent of [this[ID], ...H.subtree(this[ID])]) {
          let last = null;
          for (const id of H.children(parent)) {
            if (H.kind(id) !== 3) { last = null; continue; }
            if (H.text(id) === "") changes.push([null, null, [wrap(id)], wrap(parent)]);
            else if (last === null) changes.push(last = [wrap(id), H.text(id), [], wrap(parent)]);
            else last[2].push(wrap(id));
          }
        }
      }
      H.normalize(this[ID]);
      for (const [node, oldValue, removedNodes, parent] of changes) {
        if (node !== null && removedNodes.length > 0) mutated(node, "characterData", { oldValue });
        for (const removed of removedNodes) mutated(parent, "childList", { removedNodes: [removed] });
      }
    }
    cloneNode(deep) {
      if (this instanceof ShadowRoot) throw new DOMException("A shadow root cannot be cloned.", "NotSupportedError");
      return cloneInto(this, !!deep, H.documentOf(this[ID]));
    }
    lookupNamespaceURI(prefix) { return documents().lookupNamespace(this[ID], prefix === null || prefix === undefined ? "" : String(prefix)) || null; }
    lookupPrefix(namespace) { return namespace ? documents().lookupPrefix(this[ID], String(namespace)) : null; }
    isDefaultNamespace(namespace) { return this.lookupNamespaceURI(null) === (namespace ? String(namespace) : null); }
    get baseURI() { return H.resolve(""); }
  }
  Object.assign(Node, { ELEMENT_NODE: 1, ATTRIBUTE_NODE: 2, TEXT_NODE: 3, CDATA_SECTION_NODE: 4, PROCESSING_INSTRUCTION_NODE: 7, COMMENT_NODE: 8, DOCUMENT_NODE: 9, DOCUMENT_TYPE_NODE: 10, DOCUMENT_FRAGMENT_NODE: 11, DOCUMENT_POSITION_DISCONNECTED: 1, DOCUMENT_POSITION_PRECEDING: 2, DOCUMENT_POSITION_FOLLOWING: 4, DOCUMENT_POSITION_CONTAINS: 8, DOCUMENT_POSITION_CONTAINED_BY: 16, DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC: 32 });

  // Whether nodes of a type have data: text, CDATA, processing instructions, comments.
  function hasData(kind) { return kind === 3 || kind === 4 || kind === 7 || kind === 8; }

  function serializeNode(n) {
    const out = [];
    serialize(n[ID], out);
    return out.join("");
  }

  // (With a list of the nodes to copy into copies: trees can be deeper than the stack.)
  // The copy belongs to the document with the id `document`.
  function cloneInto(node, deep, document) {
    const next = [node[ID], -1];
    let root = null;
    const inside = (id, copy) => {
      const kids = H.children(id);
      for (let i = kids.length - 1; i >= 0; i--) next.push(kids[i], copy);
    };
    while (next.length > 0) {
      const into = next.pop(), id = next.pop();
      const kind = H.kind(id);
      let copy;
      if (kind === 3) copy = H.createText(H.text(id));
      else if (kind === 8) copy = H.createComment(H.text(id));
      else if (kind === 11) {
        copy = H.create("bmux-fragment");
        if (deep) inside(id, copy);
      } else if (kind === 4 || kind === 7) copy = H.createNode(H.documentOf(id), kind, kind === 7 ? H.names(id)[0] : "", H.text(id), "");
      else if (kind === 10) copy = H.createNode(H.documentOf(id), 10, ...H.names(id));
      else if (kind === 9) {
        const about = aboutDocument(id);
        copy = H.newDocument(about.type === "text/html");
        inertDocuments.set(copy, id === mainDocument ? { type: about.type, url: locationHref } : about);
        if (deep) inside(id, copy);
      } else if (kind === 1) {
        const ns = H.ns(id), tag = H.tag(id);
        copy = ns !== XHTML ? H.createNS(ns, qualifiedName(id)) : H.create(tag);
        H.copyAttrs(id, copy);
        // (A script that ran, or never will, has copies that do not run either.)
        if (tag === "script" && ran.has(id)) ran.add(copy);
        if (deep) {
          inside(id, copy);
          const contents = tag === "template" ? H.contents(id) : -1;
          if (contents >= 0) inside(contents, H.contents(copy));
        }
      } else throw new DOMException("cannot clone this node", "NotSupportedError");
      if (into >= 0) H.insert(into, copy, -1);
      else root = copy;
    }
    if (H.kind(root) === 9) return wrap(root);
    if (document !== mainDocument) H.adopt(root, document);
    else if (ceDefinitions.size) G.customElements.upgrade(wrap(root));
    return wrap(root);
  }

  const ChildNodeMethods = {
    remove() { removeNode(this); },
    before(...nodes) {
      const p = this.parentNode;
      if (!p) return;
      let previous = this.previousSibling;
      while (previous && nodes.includes(previous)) previous = previous.previousSibling;
      nodes = nodesOf(nodes);
      let next = previous ? previous.nextSibling : p.firstChild;
      while (next && nodes.includes(next)) next = next.nextSibling;
      insertNodes(p, nodes, next);
    },
    after(...nodes) {
      const p = this.parentNode;
      if (!p) return;
      let next = this.nextSibling;
      while (next && nodes.includes(next)) next = next.nextSibling;
      insertNodes(p, nodesOf(nodes), next);
    },
    replaceWith(...nodes) {
      const p = this.parentNode;
      if (!p) return;
      let next = this.nextSibling;
      while (next && nodes.includes(next)) next = next.nextSibling;
      nodes = nodesOf(nodes);
      if (nodes.includes(this)) { insertNodes(p, nodes, next); return; }
      if (nodes.length === 1) { p.replaceChild(nodes[0], this); return; }
      if (observers.length === 0 || nodes.length === 0) {
        removeNode(this);
        insertNodes(p, nodes, next);
        return;
      }
      takeOut(nodes, p);
      const previousSibling = this.previousSibling;
      removeNode(this, true);
      for (const node of nodes) insertNode(p, node, next, true);
      mutated(p, "childList", { addedNodes: nodes, removedNodes: [this], previousSibling, nextSibling: next });
    },
  };

  function checkedOffset(node, offset) {
    offset >>>= 0;
    if (offset > node.length) throw new DOMException(`The offset ${offset} is larger than the node's length (${node.length}).`, "IndexSizeError");
    return offset;
  }
  // "Replace data" of a text, a comment or a processing instruction.
  function replaceData(node, offset, count, data) {
    const oldValue = observers.length > 0 ? H.text(node[ID]) : null;
    H.replaceData(node[ID], offset, count, data);
    mutated(node, "characterData", { oldValue });
  }
  class CharacterData extends Node {
    get data() { return H.text(this[ID]); }
    set data(v) { this.textContent = v; }
    get length() { return this.data.length; }
    appendData(s) { replaceData(this, this.length, 0, String(s)); }
    insertData(offset, s) { replaceData(this, this.#offset(offset), 0, String(s)); }
    deleteData(offset, count) { replaceData(this, this.#offset(offset), count >>> 0, ""); }
    replaceData(offset, count, s) { replaceData(this, this.#offset(offset), count >>> 0, String(s)); }
    substringData(offset, count) { offset = this.#offset(offset); return this.data.slice(offset, offset + (count >>> 0)); }
    #offset(offset) { return checkedOffset(this, offset); }
    get nextElementSibling() { return nextElement(this, 1); }
    get previousElementSibling() { return nextElement(this, -1); }
  }
  Object.assign(CharacterData.prototype, ChildNodeMethods);
  class Text extends CharacterData {
    get assignedSlot() { return wrap(H.assignedSlot(this[ID])); }
    constructor(data) {
      if (typeof data === "number") { super(data); return; }
      const id = H.createText(data === undefined ? "" : String(data));
      super(id);
      remember(id, this);
    }
    get wholeText() {
      const isText = (id) => H.kind(id) === 3 || H.kind(id) === 4, out = [];
      let id = this[ID];
      for (let before; isText(before = H.previous(id));) id = before;
      for (; isText(id); id = H.next(id)) out.push(H.text(id));
      return out.join("");
    }
    splitText(offset) {
      offset = checkedOffset(this, offset);
      const oldValue = observers.length > 0 ? this.data : null, nextSibling = this.nextSibling, parent = this.parentNode;
      const made = wrap(H.splitText(this[ID], offset));
      if (parent) mutated(parent, "childList", { addedNodes: [made], previousSibling: this, nextSibling });
      mutated(this, "characterData", { oldValue });
      return made;
    }
  }
  class Comment extends CharacterData {
    constructor(data) {
      if (typeof data === "number") { super(data); return; }
      const id = H.createComment(data === undefined ? "" : String(data));
      super(id);
      remember(id, this);
    }
  }
  class CDATASection extends Text {}
  class ProcessingInstruction extends CharacterData {
    get target() { return H.names(this[ID])[0]; }
  }
  class DocumentType extends Node {
    get name() { return H.names(this[ID])[0]; }
    get publicId() { return H.names(this[ID])[1]; }
    get systemId() { return H.names(this[ID])[2]; }
  }
  Object.assign(DocumentType.prototype, ChildNodeMethods);

  function nextElement(node, step) {
    const p = H.parent(node[ID]);
    if (p < 0) return null;
    const c = H.children(p);
    for (let i = c.indexOf(node[ID]) + step; i >= 0 && i < c.length; i += step) if (H.kind(c[i]) === 1) return wrap(c[i]);
    return null;
  }

  // ---------- CSS declarations ----------
  function splitDeclarations(text) {
    const out = [];
    let depth = 0, quote = null, start = 0;
    for (let i = 0; i < text.length; i++) {
      const ch = text[i];
      if (quote) { if (ch === "\\") i++; else if (ch === quote) quote = null; continue; }
      if (ch === '"' || ch === "'") quote = ch;
      else if (ch === "(") depth++;
      else if (ch === ")") depth = Math.max(0, depth - 1);
      else if (ch === ";" && depth === 0) { out.push(text.slice(start, i)); start = i + 1; }
    }
    out.push(text.slice(start));
    const decls = [];
    for (const part of out) {
      const colon = part.indexOf(":");
      if (colon < 0) continue;
      const name = part.slice(0, colon).trim().toLowerCase();
      let value = part.slice(colon + 1).trim();
      let priority = "";
      const m = /!\s*important\s*$/i.exec(value);
      if (m) { priority = "important"; value = value.slice(0, m.index).trim(); }
      if (name) decls.push([name, value, priority]);
    }
    return decls;
  }
  const kebab = (p) => p.startsWith("--") ? p : p.replace(/^(webkit|moz|ms)(?=[A-Z])/, "-$1").replace(/[A-Z]/g, (m) => "-" + m.toLowerCase()).replace(/^css-?float$/, "float");
  const camel = (p) => p.replace(/^-(webkit|moz|ms)-/, "$1-").replace(/-([a-z])/g, (_, c) => c.toUpperCase());

  class CSSStyleDeclaration {
    constructor(owner) { Object.defineProperty(this, "_owner", { value: owner }); }
    _read() { return splitDeclarations(H.getAttr(this._owner[ID], "style") || ""); }
    _write(decls) {
      // Serialized as browsers do: `name: value;` declarations separated by spaces.
      const text = decls.map(([n, v, p]) => n + ": " + v + (p ? " !important" : "") + ";").join(" ");
      const old = H.getAttr(this._owner[ID], "style");
      // Not governed by CSP `style-src`, unlike a style attribute in markup.
      H.cssomStyle(this._owner[ID], text);
      if (text) H.setAttr(this._owner[ID], "style", text);
      else if (old !== undefined && old !== null) H.setAttr(this._owner[ID], "style", "");
      mutated(this._owner, "attributes", { attributeName: "style", oldValue: old === undefined ? null : old });
    }
    getPropertyValue(name) {
      name = String(name).toLowerCase();
      const hit = this._read().filter((d) => d[0] === name).pop();
      return hit ? hit[1] : "";
    }
    getPropertyPriority(name) {
      const hit = this._read().filter((d) => d[0] === String(name).toLowerCase()).pop();
      return hit ? hit[2] : "";
    }
    setProperty(name, value, priority) {
      name = String(name).trim();
      if (!name.startsWith("--")) name = name.toLowerCase();
      const decls = this._read().filter((d) => d[0] !== name);
      if (value !== null && value !== undefined && String(value).trim() !== "") {
        let v = String(value).trim();
        if (typeof value === "number" && value !== 0 && PX_PROPS.has(name)) v = value + "px";
        decls.push([name, v, priority === "important" ? "important" : ""]);
      }
      this._write(decls);
    }
    removeProperty(name) {
      const old = this.getPropertyValue(name);
      this._write(this._read().filter((d) => d[0] !== String(name).toLowerCase()));
      return old;
    }
    item(i) { const d = this._read()[i]; return d ? d[0] : ""; }
    get length() { return this._read().length; }
    get cssText() { return H.getAttr(this._owner[ID], "style") || ""; }
    set cssText(v) { this._write(splitDeclarations(String(v || ""))); }
  }
  const PX_PROPS = new Set(["width", "height", "top", "left", "right", "bottom", "min-width", "min-height", "max-width", "max-height", "margin", "padding", "font-size", "line-height"]);
  function styleOf(el) {
    if (el[STYLE]) return el[STYLE];
    const decl = new CSSStyleDeclaration(el);
    const proxy = new Proxy(decl, {
      get(t, p) {
        if (typeof p !== "string" || p in t) return Reflect.get(t, p, t);
        if (/^\d+$/.test(p)) return t.item(+p);
        return t.getPropertyValue(kebab(p));
      },
      set(t, p, v) {
        if (typeof p !== "string" || p in t) { t[p] = v; return true; }
        t.setProperty(kebab(p), v);
        return true;
      },
      has(t, p) { return typeof p === "string" ? true : p in t; },
    });
    Object.defineProperty(el, STYLE, { value: proxy });
    return proxy;
  }

  // ---------- geometry ----------
  function viewport() {
    const v = H.viewport();
    return { cols: v[0], rows: v[1], cw: v[2], ch: v[3], dark: v[4] === 1, docCols: v[5], docRows: v[6] };
  }
  class DOMRect {
    constructor(x, y, w, h) { this.x = x || 0; this.y = y || 0; this.width = w || 0; this.height = h || 0; }
    get left() { return Math.min(this.x, this.x + this.width); }
    get top() { return Math.min(this.y, this.y + this.height); }
    get right() { return Math.max(this.x, this.x + this.width); }
    get bottom() { return Math.max(this.y, this.y + this.height); }
    toJSON() { return { x: this.x, y: this.y, width: this.width, height: this.height, top: this.top, left: this.left, right: this.right, bottom: this.bottom }; }
    static fromRect(r) { r = r || {}; return new DOMRect(r.x, r.y, r.width, r.height); }
  }
  const DOMRectReadOnly = DOMRect;

  function svgRoot(el) {
    let outer = null;
    for (let id = el[ID]; id >= 0; id = H.parent(id)) {
      if (H.kind(id) === 1 && H.ns(id) === SVGNS && H.tag(id) === "svg") outer = id;
    }
    return outer;
  }
  function insideSvg(el) {
    for (let id = H.parent(el[ID]); id >= 0; id = H.parent(id)) if (H.kind(id) === 1 && H.ns(id) === SVGNS) return true;
    return false;
  }

  // The border box of an element in CSS pixels. Elements inside SVG are
  // measured from SVG geometry (see SVGGraphicsElement); HTML inside
  // foreignObject is measured as shrink-to-fit text.
  function isRootElement(el) {
    return el[ID] !== undefined && H.kind(H.parent(el[ID])) === 9;
  }
  function finiteOr(v, fallback) { const n = Number(v); return Number.isFinite(n) ? n : fallback; }
  // `scrollTo(x, y)` or `scrollTo({ left, top })`: absent members keep `missing`.
  function scrollTarget(x, y, missingX, missingY) {
    if (x !== null && typeof x === "object") {
      return [x.left === undefined ? missingX : finiteOr(x.left, 0), x.top === undefined ? missingY : finiteOr(x.top, 0)];
    }
    return [x === undefined ? missingX : finiteOr(x, 0), y === undefined ? missingY : finiteOr(y, 0)];
  }
  function setScroll(el, left, top) {
    H.setScroll(el[ID], left, top);
    // (Unless the root is a container of its own.)
    if (!Number.isNaN(top) && isRootElement(el)) { const m = H.scrollMetrics(el[ID]); if (!(m && m[1] > 0)) scrollView(top); }
  }
  function scrollMetric(el, index, rectKey) {
    const m = H.scrollMetrics(el[ID]);
    if (index === 1 && shownTop > 0 && !(m && m[1] > 0) && isRootElement(el)) return viewTop();
    if (m) return m[index];
    return rectKey ? clientRect(el)[rectKey] : 0;
  }
  function clientMetric(el, index, rectKey) {
    const m = H.clientMetrics(el[ID]);
    if (m) return m[index];
    return rectKey ? clientRect(el)[rectKey] : 0;
  }
  function clientRect(el) {
    if (el instanceof SVGElement && insideSvg(el)) return svg().svgClientRect(el);
    if (!(el instanceof SVGElement) && insideSvg(el)) return svg().foreignClientRect(el);
    const r = H.rect(el[ID]);
    return r ? new DOMRect(r[0], r[1] - viewTop(), r[2], r[3]) : new DOMRect(0, 0, 0, 0);
  }

  // ---------- the view of the document ----------
  // The host scrolls the document. Rectangles and pointers are relative to its view for scripts.
  // Where the view starts and ends, in CSS pixels down the document as scripts measure it (the
  // host shows it on a grid of cells, where it may be higher or lower); NaN: to be asked for.
  let viewStart = 0, viewEnd = NaN;
  // Where it starts in the document as it is shown, as the host's pointers are.
  let shownTop = 0;
  // Whether the host told where its view is. Until then, all of the document counts as in view:
  // whoever reads a page from its start to its end scrolls nowhere.
  let hasView = false;
  const askView = () => { const v = H.viewSpan(); viewStart = shownTop > 0 ? v[0] : 0; viewEnd = v[1]; };
  function viewTop() { if (Number.isNaN(viewStart)) askView(); return viewStart; }
  function viewBottom() { if (Number.isNaN(viewEnd)) askView(); return viewEnd; }
  const forgetView = () => { if (shownTop > 0) viewStart = NaN; viewEnd = NaN; };
  const viewScrolled = () => { fire(G.document, new Event("scroll", { bubbles: true })); scheduleIntersections(); };
  // A script scrolls the document: the host's view follows.
  function scrollView(top) {
    if (Math.max(0, top) === viewTop()) return;
    const before = viewStart;
    const at = H.scrollView(top);
    if (!at) return; // (Nobody scrolls the document of a frame.)
    shownTop = at[0];
    viewStart = at[1];
    viewEnd = NaN;
    if (viewStart !== before) later(viewScrolled, 0);
  }

  // ---------- elements ----------
  class DOMTokenList {
    constructor(el, attr) { this._el = el; this._attr = attr; }
    _get() { return (H.getAttr(this._el[ID], this._attr) || "").split(/\s+/).filter(Boolean); }
    _set(list) { this._el.setAttribute(this._attr, list.join(" ")); }
    get length() { return this._get().length; }
    get value() { return H.getAttr(this._el[ID], this._attr) || ""; }
    set value(v) { this._el.setAttribute(this._attr, v); }
    item(i) { return this._get()[i] || null; }
    contains(t) { return this._get().includes(String(t)); }
    add(...ts) { const l = this._get(); let changed = false; for (const t of ts) if (!l.includes(String(t))) { l.push(String(t)); changed = true; } if (changed || H.getAttr(this._el[ID], this._attr) === undefined) this._set(l); }
    remove(...ts) { const l = this._get(); const n = l.filter((x) => !ts.map(String).includes(x)); if (n.length !== l.length) this._set(n); }
    toggle(t, force) {
      t = String(t);
      const has = this.contains(t);
      const want = force === undefined ? !has : !!force;
      if (want && !has) this.add(t);
      if (!want && has) this.remove(t);
      return want;
    }
    replace(a, b) { const l = this._get(); const i = l.indexOf(a); if (i < 0) return false; l[i] = b; this._set(l); return true; }
    supports() { return true; }
    forEach(cb, thisArg) { this._get().forEach(cb, thisArg); }
    entries() { return this._get().entries(); }
    keys() { return this._get().keys(); }
    values() { return this._get().values(); }
    [Symbol.iterator]() { return this._get()[Symbol.iterator](); }
    toString() { return this.value; }
  }

  function datasetOf(el) {
    return new Proxy(Object.create(kinds.DOMStringMap), {
      get(_, p) {
        if (typeof p !== "string") return undefined;
        const v = H.getAttr(el[ID], "data-" + kebab(p));
        return v === undefined || v === null ? undefined : v;
      },
      set(_, p, v) { el.setAttribute("data-" + kebab(p), String(v)); return true; },
      deleteProperty(_, p) { el.removeAttribute("data-" + kebab(p)); return true; },
      has(_, p) { return typeof p === "string" && H.getAttr(el[ID], "data-" + kebab(p)) !== undefined; },
      ownKeys() { return H.attrNames(el[ID]).filter((n) => n.startsWith("data-")).map((n) => camel(n.slice(5))); },
      getOwnPropertyDescriptor(_, p) {
        const v = H.getAttr(el[ID], "data-" + kebab(String(p)));
        return v === undefined ? undefined : { value: v, enumerable: true, configurable: true, writable: true };
      },
    });
  }

  function htmlFragmentInto(el, html) {
    html = String(html);
    H.setInner(el[ID], html);
    imagesCame(el, html);
  }
  // `html` was parsed into `root`: its images may have attributes that listen for their load.
  function imagesCame(root, html) {
    if (/\bon(?:load|error)\b/i.test(html)) later(() => expectImagesIn(root[ID]), 0);
  }
  // The fragment that `html` parses to as what is in `context` (as in a `body` when that is
  // no element, or the root). Its scripts never run, unless `runs`.
  function parseFragment(context, html, runs = false) {
    const id = context[ID];
    const tag = context.nodeType === 1 ? H.tag(id) : "html";
    const ns = H.ns(id);
    const holder = tag === "html" ? H.create("body") : ns && ns !== XHTML ? H.createNS(ns, tag) : H.create(tag);
    H.setInner(holder, html);
    const contents = H.contents(holder);
    const from = contents < 0 ? holder : contents;
    if (!runs) markScriptsStarted(from);
    const fragment = G.document.createDocumentFragment();
    if (/\bon(?:load|error)\b/i.test(html)) expectImagesIn(from);
    for (const c of H.children(from)) H.insert(fragment[ID], c, -1);
    H.release(holder);
    return fragment;
  }

  // Event handler properties (`el.onclick = fn`) live with the node's listeners: a handler
  // keeps its node's wrapper alive while the node is connected, like a listener does.
  const HANDLER_EVENTS = [
    "abort", "animationend", "animationiteration", "animationstart", "auxclick", "beforeinput",
    "beforetoggle", "blur", "cancel", "change", "click", "close", "command", "contextmenu", "copy", "cut", "dblclick",
    "drag", "dragend", "dragenter", "dragleave", "dragover", "dragstart", "drop", "error",
    "focus", "focusin", "focusout", "input", "invalid", "keydown", "keypress", "keyup", "load",
    "mousedown", "mouseenter", "mouseleave", "mousemove", "mouseout", "mouseover", "mouseup",
    "paste", "pointercancel", "pointerdown", "pointerenter", "pointerleave", "pointermove",
    "pointerout", "pointerover", "pointerup", "reset", "resize", "scroll", "securitypolicyviolation",
    "select", "slotchange", "submit", "toggle", "transitionend", "wheel",
  ];
  // An event handler property (`onclick`, ...) of a node or the window.
  function handlerGet(type) {
    if (this[HS] && this[HS].has(type)) return this[HS].get(type);
    return attributeHandler(this, type);
  }
  function handlerSet(type, fn) {
    const isSet = typeof fn === "function" || (typeof fn === "object" && fn !== null);
    if (!isSet && !this[HS] && handlerGet.call(this, type) === null) return;
    if (!this[HS]) Object.defineProperty(this, HS, { value: new Map(), configurable: true });
    this[HS].set(type, isSet ? fn : null);
    if (HOSTED) H.handler(hostedId(this), type, isSet);
    if (this === G) return;
    if (isSet) listen(this);
    else if (!hasHandlers(this)) pinned.delete(this);
    if (isSet && (type === "load" || type === "error") && this.localName === "img") expectImage(this);
  }
  // The attribute `on<type>` of node `id` was set or removed: that sets its handler, too.
  // `src`, `srcset` or `open` of an element was set (`is`) or removed, which it had before or not.
  function watchedAttribute(id, name, was, is) {
    const tag = H.tag(id);
    if (name !== "open") { if (tag === "img") imageChanged(id); return; }
    if (tag !== "details" || was === is) return;
    tellDetails(wrap(id), is);
    if (is) closeGroup(id);
  }
  // `toggle` comes for those that the markup has open, too: as if they opened at first.
  const toldDetails = new WeakSet();
  function tellDetails(el, isOpen) {
    const isFirst = !isOpen && readyState === "loading" && !toldDetails.has(el);
    toldDetails.add(el);
    if (isFirst) topLayer().tellToggle(el, true);
    topLayer().tellToggle(el, isOpen);
  }
  // Of those with a name, one `<details>` is open.
  function closeGroup(id) {
    const name = H.getAttr(id, "name");
    if (!name) return;
    for (const other of H.qsa(wrap(id).getRootNode()[ID], "details[open]")) {
      if (other !== id && H.getAttr(other, "name") === name) H.removeAttr(other, "open");
    }
  }
  function handlerAttribute(id, type, isSet) {
    const ofWindow = WINDOW_EVENTS.has(type) && H.tag(id) === "body";
    const node = ofWindow ? G : cached(id);
    if (node && node[HS] && node[HS].delete(type) && node !== G && !hasHandlers(node)) pinned.delete(node);
    H.handler(ofWindow ? -2 : id, type, isSet ? true : null);
    if (isSet && (type === "load" || type === "error") && H.tag(id) === "img") expectImage(wrap(id));
  }
  // `target.on<type>` for each of `types`. The bindings define them natively (one getter and
  // setter per type, calling these).
  function defineHandlerAccessors(target, types, get, set) {
    if (B) { B.accessors(target, types, "on", get, set); return; }
    for (const type of types) {
      Object.defineProperty(target, "on" + type, {
        configurable: true,
        enumerable: false,
        get() { return get.call(this, type); },
        set(fn) { set.call(this, type, fn); },
      });
    }
  }
  HANDLER_EVENTS.forEach(HANDLER_TYPES.add, HANDLER_TYPES);
  defineHandlerAccessors(Node.prototype, HANDLER_EVENTS, handlerGet, handlerSet);
  // The window has them, too, and those for its own events. The body shares some with it.
  const WINDOW_ONLY_EVENTS = [
    "afterprint", "beforeprint", "beforeunload", "hashchange", "languagechange", "message", "messageerror",
    "offline", "online", "pagehide", "pageshow", "popstate", "rejectionhandled", "storage", "unhandledrejection", "unload",
  ];
  const BODY_EVENTS = ["blur", "error", "focus", "load", "resize", "scroll"].concat(WINDOW_ONLY_EVENTS);
  BODY_EVENTS.forEach(WINDOW_EVENTS.add, WINDOW_EVENTS);
  const windowGet = (type) => handlerGet.call(G, type), windowSet = (type, fn) => handlerSet.call(G, type, fn);
  defineHandlerAccessors(G, HANDLER_EVENTS.filter((type) => type !== "focusin" && type !== "focusout").concat(WINDOW_ONLY_EVENTS), windowGet, windowSet);

  // The name (`part` 0) or the value (2) of the attribute with a namespace and a local name.
  function attributeNS(id, ns, local, part) {
    ns = ns === null || ns === undefined ? "" : String(ns);
    local = String(local);
    const all = H.attributes(id);
    for (let i = 0; i < all.length; i += 3) {
      if (all[i + 1] === ns && (ns === "" ? all[i] : all[i].slice(all[i].indexOf(":") + 1)) === local) return all[i + part];
    }
    return null;
  }

  class Element extends Node {
    get tagName() {
      const name = qualifiedName(this[ID]);
      return H.ns(this[ID]) === XHTML && !isXml(this[ID]) ? name.toUpperCase() : name;
    }
    get localName() { return H.tag(this[ID]); }
    get namespaceURI() { return H.ns(this[ID]) || null; }
    get prefix() { return H.names(this[ID])[0] || null; }
    get id() { return H.getAttr(this[ID], "id") || ""; }
    set id(v) { this.setAttribute("id", v); }
    get className() { return H.getAttr(this[ID], "class") || ""; }
    set className(v) { this.setAttribute("class", v); }
    get classList() { return this._classList || (this._classList = new DOMTokenList(this, "class")); }
    get dataset() { return this._dataset || (this._dataset = datasetOf(this)); }
    get style() { return styleOf(this); }
    set style(v) { styleOf(this).cssText = v; }
    get attributes() {
      const el = this;
      const all = H.attributes(this[ID]), list = [];
      for (let i = 0; i < all.length; i += 3) {
        const name = all[i], namespaceURI = all[i + 1] || null;
        const colon = namespaceURI === null ? -1 : name.indexOf(":");
        list.push({ __proto__: AttrKind, nodeType: 2, name, localName: name.slice(colon + 1), nodeName: name, value: all[i + 2], namespaceURI, prefix: colon < 0 ? null : name.slice(0, colon), specified: true, ownerElement: el });
      }
      return fixedList(AttributesKind, list, attributeOf);
    }
    hasAttributes() { return H.attrNames(this[ID]).length > 0; }
    getAttributeNames() { return H.attrNames(this[ID]); }
    getAttribute(k) { const v = H.getAttr(this[ID], String(k)); return v === undefined ? null : v; }
    getAttributeNS(ns, k) { return attributeNS(this[ID], ns, k, 2); }
    getAttributeNode(k) { k = String(k); return this.hasAttribute(k) ? find(this.attributes, (at) => at.name === k || at.name === k.toLowerCase()) : null; }
    hasAttribute(k) { return H.getAttr(this[ID], String(k)) !== undefined; }
    hasAttributeNS(ns, k) { return attributeNS(this[ID], ns, k, 0) !== null; }
    setAttribute(k, v) {
      k = String(k);
      if (ttRequired) v = S().trustedAttribute(H.tag(this[ID]), H.ns(this[ID]), k, v);
      // The old value only matters to observers and custom elements.
      const recorded = observers.length > 0 || this[CE];
      const old = recorded ? this.getAttribute(k) : null;
      H.setAttr(this[ID], k, String(v));
      if (recorded) {
        mutated(this, "attributes", { attributeName: k, oldValue: old });
        if (this[CE]) attributeChanged(this, k.toLowerCase(), old, String(v));
      }
    }
    setAttributeNS(ns, k, v) {
      ns = ns === null || ns === undefined ? "" : String(ns);
      k = String(k);
      if (ttRequired) v = S().trustedAttribute(H.tag(this[ID]), H.ns(this[ID]), k, v);
      const recorded = observers.length > 0 || this[CE];
      const old = recorded ? this.getAttributeNS(ns, k.slice(k.indexOf(":") + 1)) : null;
      H.setAttrNS(this[ID], ns, k, String(v));
      if (recorded) {
        mutated(this, "attributes", { attributeName: k, oldValue: old });
        if (this[CE]) attributeChanged(this, k, old, String(v));
      }
    }
    removeAttribute(k) {
      const old = this.getAttribute(k);
      if (old === null) return;
      H.removeAttr(this[ID], String(k));
      mutated(this, "attributes", { attributeName: String(k), oldValue: old });
      if (this[CE]) attributeChanged(this, String(k).toLowerCase(), old, null);
    }
    removeAttributeNS(ns, k) { const name = attributeNS(this[ID], ns, k, 0); if (name !== null) this.removeAttribute(name); }
    toggleAttribute(k, force) {
      const has = this.hasAttribute(k);
      const want = force === undefined ? !has : !!force;
      if (want && !has) this.setAttribute(k, "");
      if (!want && has) this.removeAttribute(k);
      return want;
    }
    get children() { return childrenOf(this); }
    get childElementCount() { return elementIds(this).length; }
    get firstElementChild() { return edgeElement(this, false); }
    get lastElementChild() { return edgeElement(this, true); }
    get nextElementSibling() { return nextElement(this, 1); }
    get previousElementSibling() { return nextElement(this, -1); }
    append(...nodes) {
      if (nodes.length === 1) this.appendChild(toNode(nodes[0]));
      else insertNodes(this, nodesOf(nodes), null);
    }
    prepend(...nodes) {
      nodes = nodesOf(nodes);
      let first = this.firstChild;
      while (first && nodes.includes(first)) first = first.nextSibling;
      insertNodes(this, nodes, first);
    }
    replaceChildren(...nodes) { replaceAll(this, nodes); }
    querySelectorAll(sel) { return nodeList(H.qsa(this[ID], String(sel))); }
    querySelector(sel) { const id = H.qs(this[ID], String(sel)); return id < 0 ? null : wrap(id); }
    getElementsByTagName(t) { return elementsByTagName(this[ID], String(t)); }
    getElementsByTagNameNS(ns, t) { return elementsByTagNameNS(this[ID], ns, String(t)); }
    getElementsByClassName(c) { return elementsByClassName(this[ID], String(c)); }
    matches(sel) { return H.matches(this[ID], String(sel)); }
    webkitMatchesSelector(sel) { return this.matches(sel); }
    closest(sel) { for (let el = this; el; el = el.parentElement) if (el.matches(sel)) return el; return null; }
    get innerHTML() {
      if (isXml(this[ID])) return documents().serializeInside(this);
      const out = []; for (const c of childIds(contentsOf(this))) serialize(c, out); return out.join("");
    }
    set innerHTML(v) {
      if (isXml(this[ID])) { const text = trusted("TrustedHTML", v === null ? "" : v, "Element innerHTML"), fragment = documents().parseInside(this, text); this.replaceChildren(fragment); return; }
      // Inline (hot: frameworks decode entities through it): the Trusted Types check only
      // when a policy requires it.
      const text = v === null ? "" : ttRequired ? S().comply("TrustedHTML", v, "Element innerHTML") : String(v);
      if (ceDefinitions.size > 0) { setInnerHTML(this, text); return; }
      const into = contentsOf(this);
      const removedIds = H.children(into[ID]);
      const removed = observers.length ? removedIds.map(wrap) : null;
      htmlFragmentInto(this, text);
      markScriptsStarted(into[ID]);
      if (removed) mutated(into, "childList", { removedNodes: removed, addedNodes: childIds(into).map(wrap) });
      repinRemoved(removedIds);
    }
    getHTML() { return this.innerHTML; }
    setHTMLUnsafe(html) { setInnerHTML(this, trusted("TrustedHTML", html, "Element setHTMLUnsafe"), true); }
    get outerHTML() { return isXml(this[ID]) ? documents().serialize(this) : serializeNode(this); }
    set outerHTML(v) {
      const html = trusted("TrustedHTML", v === null ? "" : v, "Element outerHTML");
      const p = this.parentNode;
      if (!p) return;
      if (p.nodeType === 9) throw new DOMException("The parent is the document.", "NoModificationAllowedError");
      const fragment = parseFragment(p, html);
      const next = this.nextSibling;
      removeNode(this);
      insertNode(p, fragment, next);
    }
    insertAdjacentHTML(where, html) {
      html = trusted("TrustedHTML", html, "Element insertAdjacentHTML");
      const at = String(where).toLowerCase();
      let context = this;
      if (at === "beforebegin" || at === "afterend") {
        context = this.parentNode;
        if (!context || context.nodeType === 9) throw new DOMException("The element has no parent to insert into.", "NoModificationAllowedError");
      } else if (at !== "afterbegin" && at !== "beforeend") throw new DOMException("bad position", "SyntaxError");
      this.insertAdjacentElement(at, parseFragment(context, html));
    }
    insertAdjacentElement(where, el) {
      switch (String(where).toLowerCase()) {
        case "beforebegin": if (this.parentNode) this.parentNode.insertBefore(el, this); break;
        case "afterbegin": this.insertBefore(el, this.firstChild); break;
        case "beforeend": this.appendChild(el); break;
        case "afterend": if (this.parentNode) this.parentNode.insertBefore(el, this.nextSibling); break;
        default: throw new DOMException("bad position", "SyntaxError");
      }
      return el;
    }
    insertAdjacentText(where, text) { this.insertAdjacentElement(where, this.ownerDocument.createTextNode(text)); }
    getBoundingClientRect() { return clientRect(this); }
    getClientRects() { const r = clientRect(this); const l = r.width || r.height ? [r] : []; l.item = (i) => l[i] || null; return l; }
    // CSSOM View: the root element's client box is the viewport; the host scrolls the
    // document (its scroll position reads 0), the page scrolls its scroll containers.
    get clientWidth() { return isRootElement(this) ? G.innerWidth : clientMetric(this, 2, "width"); }
    get clientHeight() { return isRootElement(this) ? G.innerHeight : clientMetric(this, 3, "height"); }
    get clientTop() { return clientMetric(this, 1, null); }
    get clientLeft() { return clientMetric(this, 0, null); }
    get scrollWidth() { return scrollMetric(this, 2, "width"); }
    get scrollHeight() { return scrollMetric(this, 3, "height"); }
    get scrollTop() { return scrollMetric(this, 1, null); }
    set scrollTop(v) { setScroll(this, NaN, finiteOr(v, 0)); }
    get scrollLeft() { return scrollMetric(this, 0, null); }
    set scrollLeft(v) { H.setScroll(this[ID], finiteOr(v, 0), NaN); }
    scrollIntoView(arg) {
      let block = "start", inline = "nearest";
      if (arg === false) block = "end";
      else if (arg && typeof arg === "object") {
        if (arg.block !== undefined) block = String(arg.block);
        if (arg.inline !== undefined) inline = String(arg.inline);
      }
      H.scrollIntoView(this[ID], block, inline);
    }
    scrollTo(x, y) {
      const [left, top] = scrollTarget(x, y, NaN, NaN);
      setScroll(this, left, top);
    }
    scroll(x, y) { this.scrollTo(x, y); }
    scrollBy(x, y) {
      const [dx, dy] = scrollTarget(x, y, 0, 0);
      const left = this.scrollLeft + (Number.isNaN(dx) ? 0 : dx);
      const top = this.scrollTop + (Number.isNaN(dy) ? 0 : dy);
      setScroll(this, left, top);
    }
    focus() { focusElement(this); }
    blur() { if (activeId === this[ID]) focusElement(null); }
    get slot() { return this.getAttribute("slot") || ""; }
    set slot(v) { this.setAttribute("slot", String(v)); }
    get assignedSlot() { return wrap(H.assignedSlot(this[ID])); }
    attachShadow(init) {
      if (!init || (init.mode !== "open" && init.mode !== "closed")) {
        throw new TypeError("attachShadow needs a mode of open or closed");
      }
      const manual = init.slotAssignment === "manual";
      const id = H.attachShadow(this[ID], init.mode, manual);
      const root = shadowRoots.get(id) || declaredShadowRoot(id, this);
      if (manual) Object.defineProperty(root, "slotAssignment", { value: "manual", configurable: true });
      return root;
    }
    get shadowRoot() {
      const id = H.shadowRoot(this[ID]);
      if (id < 0) return null;
      const root = shadowRoots.get(id) || declaredShadowRoot(id, this);
      return root.mode === "open" ? root : null;
    }
    animate() { return { finished: Promise.resolve(), cancel() {}, play() {}, pause() {}, onfinish: null }; }
    getAnimations() { return []; }
  }
  Object.assign(Element.prototype, ChildNodeMethods);

  class HTMLElement extends Element {
    constructor(id) {
      if (id === undefined) {
        // `new MyElement()`, `document.createElement("my-element")`, or an
        // upgrade of an existing element.
        const definition = ceByConstructor.get(new.target);
        if (!definition) throw new TypeError("Illegal constructor");
        if (ceUpgrading) {
          const el = ceUpgrading;
          ceUpgrading = null;
          Object.setPrototypeOf(el, new.target.prototype);
          return el;
        }
        const nodeId = H.create(definition.name);
        super(nodeId);
        remember(nodeId, this);
        this[CE] = definition;
        return;
      }
      super(id);
    }
    get hidden() { return this.hasAttribute("hidden"); }
    set hidden(v) { this.toggleAttribute("hidden", !!v); }
    get title() { return this.getAttribute("title") || ""; }
    set title(v) { this.setAttribute("title", v); }
    get lang() { return this.getAttribute("lang") || ""; }
    set lang(v) { this.setAttribute("lang", v); }
    get dir() { return (this.getAttribute("dir") || "").toLowerCase(); }
    set dir(v) { this.setAttribute("dir", v); }
    get tabIndex() {
      const v = this.getAttribute("tabindex");
      if (v !== null && /^-?\d+$/.test(v.trim())) return parseInt(v, 10);
      return /^(a|button|input|select|textarea|summary)$/.test(this.localName) ? 0 : -1;
    }
    set tabIndex(v) { this.setAttribute("tabindex", String(v)); }
    get innerText() { return this.textContent; }
    set innerText(v) { this.textContent = v; }
    get outerText() { return this.textContent; }
    get offsetWidth() { return clientRect(this).width; }
    get offsetHeight() { return clientRect(this).height; }
    get offsetTop() { const r = clientRect(this); const p = this.offsetParent; return p ? r.top - clientRect(p).top : r.top + viewTop(); }
    get offsetLeft() { const r = clientRect(this); const p = this.offsetParent; return p ? r.left - clientRect(p).left : r.left; }
    get offsetParent() { const b = G.document.body; return this === b ? null : b; }
    get contentEditable() {
      const v = this.getAttribute("contenteditable");
      if (v === null) return "inherit";
      return v === "" ? "true" : /^(true|false|plaintext-only)$/i.test(v) ? v.toLowerCase() : "inherit";
    }
    set contentEditable(v) {
      v = String(v).toLowerCase();
      if (v === "inherit") this.removeAttribute("contenteditable");
      else if (/^(true|false|plaintext-only)$/.test(v)) this.setAttribute("contenteditable", v);
      else throw new DOMException("The value provided ('" + v + "') is not one of 'true', 'false', 'plaintext-only', or 'inherit'.", "SyntaxError");
    }
    get isContentEditable() { return false; }
    get draggable() {
      const v = (this.getAttribute("draggable") || "").toLowerCase();
      return v === "true" || (v !== "false" && (this.localName === "img" || (this.localName === "a" && this.hasAttribute("href"))));
    }
    set draggable(v) { this.setAttribute("draggable", v ? "true" : "false"); }
    get spellcheck() { return (this.getAttribute("spellcheck") || "").toLowerCase() !== "false"; }
    set spellcheck(v) { this.setAttribute("spellcheck", v ? "true" : "false"); }
    get translate() { return (this.getAttribute("translate") || "").toLowerCase() !== "no"; }
    set translate(v) { this.setAttribute("translate", v ? "yes" : "no"); }
    click() { activateElement(this); }
    get popover() { return H.popoverKind(this[ID]) || null; }
    set popover(v) { if (v === null || v === undefined) this.removeAttribute("popover"); else this.setAttribute("popover", v); }
    showPopover(options) { topLayer().show(this, (options && options.source) || null); }
    hidePopover() { if (H.topLayerKind(this[ID])) topLayer().hide(this, true); }
    togglePopover(options) { return topLayer().toggle(this, options); }
  }

  let topLayerModule = null;
  const topLayer = () => topLayerModule || (topLayerModule = H.module("top_layer")(H, {
    G, ID, Element, Event, DOMException, wrap, fire, later, focusElement, focused: () => activeId >= 0 ? wrap(activeId) : null,
  }));
  // `popoverTargetElement` and `popoverTargetAction`.
  function popoverTargets(cls) {
    Object.defineProperties(cls.prototype, {
      popoverTargetElement: {
        get() { return topLayer().target(this, "popovertarget"); },
        set(v) { topLayer().setTarget(this, "popovertarget", v); },
        enumerable: true, configurable: true,
      },
      popoverTargetAction: {
        get() { const v = (this.getAttribute("popovertargetaction") || "").toLowerCase(); return v === "show" || v === "hide" ? v : "toggle"; },
        set(v) { this.setAttribute("popovertargetaction", v); },
        enumerable: true, configurable: true,
      },
    });
  }
  // Token lists other than `classList`, by the attribute they are of.
  const TOKENS = Symbol("tokens");
  function tokenLists(cls, attributes) {
    for (const [name, attribute] of Object.entries(attributes)) {
      Object.defineProperty(cls.prototype, name, {
        get() { const own = this[TOKENS] || (this[TOKENS] = {}); return own[name] || (own[name] = new DOMTokenList(this, attribute)); },
        set(v) { this.setAttribute(attribute, v); },
        enumerable: true, configurable: true,
      });
    }
  }

  const HTML_CLASSES = {};
  function htmlClass(tags, cls) {
    if (B) B.htmlClass(HTML_CLASSES, tags, cls);
    else for (const t of tags.split(" ")) HTML_CLASSES[t] = cls;
    G[cls.name] = cls;
    return cls;
  }

  function reflect(cls, props) {
    if (B) { B.reflect(cls.prototype, props, false); return; }
    for (const p of props) {
      const attr = p.toLowerCase();
      Object.defineProperty(cls.prototype, p, {
        get() { return this.getAttribute(attr) || ""; },
        set(v) { this.setAttribute(attr, v); },
        configurable: true,
      });
    }
  }
  function reflectBool(cls, props) {
    if (B) { B.reflect(cls.prototype, props, true); return; }
    for (const p of props) {
      const attr = p.toLowerCase();
      Object.defineProperty(cls.prototype, p, {
        get() { return this.hasAttribute(attr); },
        set(v) { this.toggleAttribute(attr, !!v); },
        configurable: true,
      });
    }
  }

  // Accessors for `names` that share a getter and a setter, which are given the name.
  function sharedAccessors(cls, names, get, set) {
    if (B) { B.accessors(cls.prototype, names, "", get, set); return; }
    for (const name of names) {
      Object.defineProperty(cls.prototype, name, {
        get() { return get.call(this, name); },
        set(v) { set.call(this, name, v); },
        enumerable: true, configurable: true,
      });
    }
  }
  // Whole numbers, and what they are without a (valid) attribute when not 0.
  const NUMBERS = { colSpan: 1, rowSpan: 1, span: 1, start: 1, maxLength: -1, minLength: -1 };
  function numberGet(name) {
    const found = /^[\t\n\f\r ]*([+-]?\d+)/.exec(this.getAttribute(name.toLowerCase()) || "");
    const n = found ? parseInt(found[1], 10) : NaN;
    const other = name === "size" && this.localName === "input" ? 20 : NUMBERS[name] || 0;
    if (!(n >= -2147483648 && n <= 2147483647)) return other;
    // (Only a list counts with negative numbers.)
    return n < 0 && name !== "start" && name !== "value" ? other : (name === "colSpan" || name === "span") && n === 0 ? 1 : n;
  }
  function numberSet(name, v) {
    v |= 0;
    if (v < 0 && (name === "maxLength" || name === "minLength")) throw new DOMException("The value provided (" + v + ") is negative.", "IndexSizeError");
    this.setAttribute(name.toLowerCase(), String(v));
  }
  function reflectNumber(cls, names) { sharedAccessors(cls, names, numberGet, numberSet); }
  function urlGet(name) {
    const v = this.getAttribute(name.toLowerCase());
    if (v === null || (v === "" && name !== "formAction")) return "";
    try { return new URL(v, baseHref()).href; } catch (e) { return v; }
  }
  function urlSet(name, v) { this.setAttribute(name.toLowerCase(), v); }
  function reflectUrl(cls, names) { sharedAccessors(cls, names, urlGet, urlSet); }
  // `ariaLabel` and the like, `null` without their attribute.
  const ariaName = (name) => name === "role" ? name : "aria-" + name.slice(4).toLowerCase();
  function ariaGet(name) { return this.getAttribute(ariaName(name)); }
  function ariaSet(name, v) { if (v === null || v === undefined) this.removeAttribute(ariaName(name)); else this.setAttribute(ariaName(name), v); }
  sharedAccessors(Element, ["role", ...("Atomic AutoComplete BrailleLabel BrailleRoleDescription Busy Checked ColCount ColIndex ColIndexText ColSpan "
    + "Current Description Disabled Expanded HasPopup Hidden Invalid KeyShortcuts Label Level Live Modal MultiLine MultiSelectable "
    + "Orientation Placeholder PosInSet Pressed ReadOnly Relevant Required RoleDescription RowCount RowIndex RowIndexText RowSpan "
    + "Selected SetSize Sort ValueMax ValueMin ValueNow ValueText").split(" ").map((name) => "aria" + name)], ariaGet, ariaSet);
  reflect(HTMLElement, ["accessKey", "autocapitalize", "enterKeyHint", "inputMode", "nonce"]);
  reflectBool(HTMLElement, ["autofocus", "inert"]);

  // URL decomposition (`link.pathname`, `link.hash`, ...) of an `href`.
  const URL_PARTS = ["protocol", "username", "password", "host", "hostname", "port", "pathname", "search", "hash"];
  function hyperlinkPartGet(part) { const h = this.getAttribute("href"); if (h === null) return ""; try { return new URL(h, baseHref())[part]; } catch (e) { return ""; } }
  function hyperlinkPartSet(part, v) { const h = this.getAttribute("href"); let u; try { u = new URL(h === null ? "" : h, baseHref()); } catch (e) { return; } u[part] = v; this.setAttribute("href", u.href); }
  function hyperlinkParts(cls) {
    if (B) B.accessors(cls.prototype, URL_PARTS, "", hyperlinkPartGet, hyperlinkPartSet);
    else for (const part of URL_PARTS) {
      Object.defineProperty(cls.prototype, part, {
        configurable: true,
        get() { return hyperlinkPartGet.call(this, part); },
        set(v) { hyperlinkPartSet.call(this, part, v); },
      });
    }
    Object.defineProperty(cls.prototype, "origin", { configurable: true, get() { const h = this.getAttribute("href"); if (h === null) return ""; try { return new URL(h, baseHref()).origin; } catch (e) { return ""; } } });
  }
  class HTMLAnchorElement extends HTMLElement {
    get href() { const h = this.getAttribute("href"); if (h === null) return ""; try { return new URL(h, baseHref()).href; } catch (e) { return h; } }
    set href(v) { this.setAttribute("href", v); }
    get text() { return this.textContent; }
    set text(v) { this.textContent = v; }
    toString() { return this.href; }
  }
  hyperlinkParts(HTMLAnchorElement);
  reflect(HTMLAnchorElement, ["name", "target", "rel", "download", "hreflang", "type"]);
  reflect(HTMLAnchorElement, ["referrerPolicy", "ping"]);
  tokenLists(HTMLAnchorElement, { relList: "rel" });
  htmlClass("a", HTMLAnchorElement);

  function formOf(el) {
    const fid = el.getAttribute("form");
    if (fid) { const f = G.document.getElementById(fid); return f && f.localName === "form" ? f : null; }
    return el.closest("form");
  }

  // Live control state lives in attributes (`value`, `checked`, `selected`), so
  // the painted document shows what scripts and input set.
  class HTMLInputElement extends HTMLElement {
    get type() { const t = (this.getAttribute("type") || "text").toLowerCase(); return t; }
    set type(v) { this.setAttribute("type", v); }
    get value() {
      const v = this.getAttribute("value");
      if (v === null) return this.type === "checkbox" || this.type === "radio" ? "on" : "";
      return v;
    }
    set value(v) { this.setAttribute("value", v === null || v === undefined ? "" : String(v)); }
    get valueAsNumber() { const n = parseFloat(this.value); return isNaN(n) ? NaN : n; }
    set valueAsNumber(n) { this.value = String(n); }
    get defaultValue() { return this.getAttribute("value") || ""; }
    set defaultValue(v) { this.setAttribute("value", v === null || v === undefined ? "" : String(v)); }
    get checked() { return this.hasAttribute("checked"); }
    set checked(v) {
      v = !!v;
      if (v && this.type === "radio") uncheckRadioGroup(this);
      this.toggleAttribute("checked", v);
    }
    get defaultChecked() { return this.hasAttribute("checked"); }
    set defaultChecked(v) { this.toggleAttribute("checked", !!v); }
    get indeterminate() { return !!this._indeterminate; }
    set indeterminate(v) { this._indeterminate = !!v; }
    get files() { return null; }
    get list() { const id = this.getAttribute("list"); return id ? G.document.getElementById(id) : null; }
    get form() { return formOf(this); }
    get labels() { return labelsOf(this); }
    get selectionStart() { return this._selStart === undefined ? this.value.length : Math.min(this._selStart, this.value.length); }
    set selectionStart(v) { this._selStart = Number(v) || 0; }
    get selectionEnd() { return this._selEnd === undefined ? this.value.length : Math.min(this._selEnd, this.value.length); }
    set selectionEnd(v) { this._selEnd = Number(v) || 0; }
    get selectionDirection() { return "none"; }
    set selectionDirection(v) {}
    setSelectionRange(start, end) { this._selStart = Number(start) || 0; this._selEnd = Number(end) || 0; }
    setRangeText() {}
    select() {}
    checkValidity() { return !(this.required && !this.value); }
    reportValidity() { return this.checkValidity(); }
    setCustomValidity() {}
    get validity() { return { valid: this.checkValidity(), valueMissing: this.required && !this.value }; }
    get willValidate() { return true; }
  }
  reflect(HTMLInputElement, ["name", "placeholder", "min", "max", "step", "pattern", "accept", "autocomplete"]);
  reflectBool(HTMLInputElement, ["disabled", "required", "readOnly", "multiple"]);
  reflect(HTMLInputElement, ["alt", "formMethod", "formEnctype", "formTarget"]);
  reflectBool(HTMLInputElement, ["formNoValidate"]);
  reflectNumber(HTMLInputElement, ["maxLength", "minLength", "size", "width", "height"]);
  reflectUrl(HTMLInputElement, ["src", "formAction"]);
  popoverTargets(HTMLInputElement);
  htmlClass("input", HTMLInputElement);

  function uncheckRadioGroup(input) {
    const name = input.getAttribute("name");
    if (!name) return;
    const scope = input.form || G.document;
    for (const other of scope.querySelectorAll("input")) {
      if (other !== input && other.type === "radio" && other.getAttribute("name") === name && other.form === input.form) {
        other.removeAttribute("checked");
      }
    }
  }

  function labelsOf(el) {
    const out = [];
    if (el.id) for (const l of G.document.querySelectorAll("label")) if (l.getAttribute("for") === el.id) out.push(l);
    const parentLabel = el.closest("label");
    if (parentLabel && !out.includes(parentLabel)) out.push(parentLabel);
    return out;
  }

  class HTMLTextAreaElement extends HTMLElement {
    get value() { const v = this.getAttribute("value"); return v === null ? this.textContent : v; }
    set value(v) { this.setAttribute("value", v === null || v === undefined ? "" : String(v)); }
    get defaultValue() { return this.textContent; }
    set defaultValue(v) { this.textContent = v; }
    get type() { return "textarea"; }
    get form() { return formOf(this); }
    get labels() { return labelsOf(this); }
    get selectionStart() { return this._selStart === undefined ? this.value.length : Math.min(this._selStart, this.value.length); }
    set selectionStart(v) { this._selStart = Number(v) || 0; }
    get selectionEnd() { return this._selEnd === undefined ? this.value.length : Math.min(this._selEnd, this.value.length); }
    set selectionEnd(v) { this._selEnd = Number(v) || 0; }
    setSelectionRange(start, end) { this._selStart = Number(start) || 0; this._selEnd = Number(end) || 0; }
    select() {}
    checkValidity() { return !(this.required && !this.value); }
  }
  reflect(HTMLTextAreaElement, ["name", "placeholder", "rows", "cols", "wrap"]);
  reflectBool(HTMLTextAreaElement, ["disabled", "required", "readOnly"]);
  reflect(HTMLTextAreaElement, ["autocomplete"]);
  reflectNumber(HTMLTextAreaElement, ["maxLength", "minLength"]);
  htmlClass("textarea", HTMLTextAreaElement);

  class HTMLOptionElement extends HTMLElement {
    get value() { const v = this.getAttribute("value"); return v === null ? this.text : v; }
    set value(v) { this.setAttribute("value", v); }
    get text() { return this.textContent.replace(/\s+/g, " ").trim(); }
    set text(v) { this.textContent = v; }
    get label() { return this.getAttribute("label") || this.text; }
    get selected() {
      const sel = this.closest("select");
      return sel ? selectedOf(sel).includes(this) : this.hasAttribute("selected");
    }
    set selected(v) {
      const sel = this.closest("select");
      if (v && sel && !sel.multiple) for (const o of sel.options) if (o !== this) o.removeAttribute("selected");
      this.toggleAttribute("selected", !!v);
    }
    get defaultSelected() { return this.hasAttribute("selected"); }
    get index() { const sel = this.closest("select"); return sel ? optionsOf(sel).indexOf(this) : 0; }
    get form() { const sel = this.closest("select"); return sel ? sel.form : null; }
  }
  reflectBool(HTMLOptionElement, ["disabled"]);
  htmlClass("option", HTMLOptionElement);
  G.Option = function (text, value, defaultSelected, selected) {
    const o = G.document.createElement("option");
    if (text !== undefined) o.text = text;
    if (value !== undefined) o.value = value;
    if (defaultSelected || selected) o.setAttribute("selected", "");
    return o;
  };

  // ---------- the options of a list ----------
  const OPTIONS = Symbol("options"), SELECTED = Symbol("selected"), OWNER = Symbol("owner");
  const optionsOf = (select) => H.qsa(select[ID], "option").map(wrap);
  function selectedOf(select) {
    const all = optionsOf(select);
    const chosen = all.filter((option) => option.hasAttribute("selected"));
    if (select.multiple) return chosen;
    if (chosen.length) return [chosen[chosen.length - 1]];
    return all.length && !select.hasAttribute("size") ? [all[0]] : [];
  }
  function setOptionCount(select, count) {
    count >>>= 0;
    const all = optionsOf(select);
    for (let i = all.length; i > count; i--) removeNode(all[i - 1]);
    for (let i = all.length; i < count && i < 100000; i++) select.append(G.document.createElement("option"));
  }
  const OptionsKind = listKind("HTMLOptionsCollection", CollectionKind, {
    add(option, before) { this[OWNER].add(option, before); },
    remove(index) { this[OWNER].remove(index); },
  });
  Object.defineProperties(OptionsKind, {
    length: { get() { return optionsOf(this[OWNER]).length; }, set(count) { setOptionCount(this[OWNER], count); }, enumerable: true, configurable: true },
    selectedIndex: { get() { return this[OWNER].selectedIndex; }, set(index) { this[OWNER].selectedIndex = index; }, enumerable: true, configurable: true },
  });

  class HTMLSelectElement extends HTMLElement {
    get options() {
      return kept(this, OPTIONS, () => {
        const list = liveList(OptionsKind, true, () => optionsOf(this), nameOf);
        Object.defineProperty(list, OWNER, { value: this });
        return list;
      });
    }
    get length() { return optionsOf(this).length; }
    set length(length) { setOptionCount(this, length); }
    get selectedOptions() { return kept(this, SELECTED, () => liveList(CollectionKind, false, () => selectedOf(this), nameOf)); }
    get selectedIndex() { const s = selectedOf(this)[0]; return s ? optionsOf(this).indexOf(s) : -1; }
    set selectedIndex(i) {
      const opts = optionsOf(this);
      for (const o of opts) o.removeAttribute("selected");
      if (opts[i]) opts[i].setAttribute("selected", "");
    }
    get value() { const s = selectedOf(this)[0]; return s ? s.value : ""; }
    set value(v) {
      const opts = optionsOf(this);
      const hit = opts.find((o) => o.value === String(v));
      for (const o of opts) o.removeAttribute("selected");
      if (hit) hit.setAttribute("selected", "");
    }
    get type() { return this.multiple ? "select-multiple" : "select-one"; }
    get form() { return formOf(this); }
    get labels() { return labelsOf(this); }
    item(i) { return this.options.item(i); }
    namedItem(n) { return this.options.namedItem(n); }
    [Symbol.iterator]() { return this.options[Symbol.iterator](); }
    add(o, before) { if (typeof before === "number") before = this.options[before]; this.insertBefore(o, before || null); }
    remove(i) { if (i === undefined) { removeNode(this); return; } const o = this.options[i]; if (o) removeNode(o); }
    checkValidity() { return true; }
  }
  reflect(HTMLSelectElement, ["name"]);
  reflectBool(HTMLSelectElement, ["disabled", "required", "multiple"]);
  reflect(HTMLSelectElement, ["autocomplete"]);
  reflectNumber(HTMLSelectElement, ["size"]);
  htmlClass("select", HTMLSelectElement);

  class HTMLButtonElement extends HTMLElement {
    get type() { const t = (this.getAttribute("type") || "submit").toLowerCase(); return t === "button" || t === "reset" ? t : "submit"; }
    set type(v) { this.setAttribute("type", v); }
    get value() { return this.getAttribute("value") || ""; }
    set value(v) { this.setAttribute("value", v); }
    get form() { return formOf(this); }
    get labels() { return labelsOf(this); }
    get commandForElement() { return topLayer().target(this, "commandfor"); }
    set commandForElement(v) { topLayer().setTarget(this, "commandfor", v); }
    get command() {
      const given = this.getAttribute("command") || "", name = given.toLowerCase();
      if (given.startsWith("--")) return given;
      return /^((toggle|show|hide)-popover|show-modal|close|request-close)$/.test(name) ? name : "";
    }
    set command(v) { this.setAttribute("command", v); }
  }
  popoverTargets(HTMLButtonElement);
  reflect(HTMLButtonElement, ["name"]);
  reflectBool(HTMLButtonElement, ["disabled"]);
  reflect(HTMLButtonElement, ["formMethod", "formEnctype", "formTarget"]);
  reflectBool(HTMLButtonElement, ["formNoValidate"]);
  reflectUrl(HTMLButtonElement, ["formAction"]);
  htmlClass("button", HTMLButtonElement);

  // ---------- the controls of a form ----------
  const CONTROLS = Symbol("controls");
  const ControlsKind = listKind("HTMLFormControlsCollection", CollectionKind, {
    // One control, or the list of those that share the name (radio buttons).
    namedItem(name) {
      name = String(name);
      if (name === "") return null;
      const found = AP.filter.call(this, (el) => el.id === name || el.getAttribute("name") === name);
      if (found.length < 2) return found.length === 0 ? null : found[0];
      return fixedList(RadioListKind, found);
    },
  });
  const isRadio = (el) => el.localName === "input" && el.type === "radio";
  const RadioListKind = listKind("RadioNodeList", NodeListKind, {});
  Object.defineProperty(RadioListKind, "value", {
    get() { const on = find(this, (el) => isRadio(el) && el.checked); return on === null ? "" : on.value; },
    set(value) { const on = find(this, (el) => isRadio(el) && el.value === String(value)); if (on !== null) on.checked = true; },
    enumerable: true, configurable: true,
  });
  const controlsOf = (form) => H.qsa(H.connected(form[ID]) ? G.document[ID] : form[ID], "button, fieldset, input, object, output, select, textarea").map(wrap)
    .filter((el) => formOf(el) === form && !(el.localName === "input" && el.type === "image"));
  // `form.email` is the control with that name.
  const FormNames = new Proxy(Object.create(HTMLElement.prototype), {
    get(_, key, form) {
      if (typeof key !== "string" || key in HTMLElement.prototype) return Reflect.get(HTMLElement.prototype, key, form);
      if (form === null || typeof form !== "object" || form[ID] === undefined) return undefined;
      const found = form.elements.namedItem(key);
      return found === null ? undefined : found;
    },
  });
  class HTMLFormElement extends HTMLElement {
    get elements() { return kept(this, CONTROLS, () => liveList(ControlsKind, false, () => controlsOf(this), nameOf)); }
    get length() { return this.elements.length; }
    [Symbol.iterator]() { return this.elements[Symbol.iterator](); }
    get method() { const m = (this.getAttribute("method") || "get").toLowerCase(); return m === "post" || m === "dialog" ? m : "get"; }
    set method(v) { this.setAttribute("method", v); }
    get action() { const a = this.getAttribute("action"); return a === null ? H.resolve("") : H.resolve(a); }
    set action(v) { this.setAttribute("action", v); }
    submit() { sendForm(this, null); }
    requestSubmit(submitter) { submitForm(this, submitter || null); }
    reset() {
      if (!fire(this, new Event("reset", { bubbles: true, cancelable: true }))) return;
      for (const el of this.elements) {
        if (el.localName === "input" && (el.type === "checkbox" || el.type === "radio")) continue;
        if (el.localName === "input") el.removeAttribute("value");
        if (el.localName === "textarea") el.removeAttribute("value");
      }
    }
    checkValidity() { return controlsOf(this).every((e) => !e.checkValidity || e.checkValidity()); }
    reportValidity() { return this.checkValidity(); }
  }
  reflect(HTMLFormElement, ["name", "target", "enctype"]);
  reflectBool(HTMLFormElement, ["noValidate"]);
  reflect(HTMLFormElement, ["autocomplete", "rel"]);
  Object.defineProperties(HTMLFormElement.prototype, {
    encoding: { get() { return this.enctype; }, set(v) { this.enctype = v; }, enumerable: true, configurable: true },
    acceptCharset: { get() { return this.getAttribute("accept-charset") || ""; }, set(v) { this.setAttribute("accept-charset", v); }, enumerable: true, configurable: true },
  });
  tokenLists(HTMLFormElement, { relList: "rel" });
  Object.setPrototypeOf(HTMLFormElement.prototype, FormNames);
  htmlClass("form", HTMLFormElement);

  function submitForm(form, submitter) {
    const ev = new SubmitEvent("submit", { bubbles: true, cancelable: true, submitter });
    if (fire(form, ev)) sendForm(form, submitter);
  }
  function sendForm(form, submitter) {
    const method = (submitter && submitter.getAttribute("formmethod")) || form.getAttribute("method") || "";
    if (method.trim().toLowerCase() !== "dialog") { H.submit(form[ID], submitter ? submitter[ID] : -1); return; }
    const dialog = form.closest("dialog");
    if (dialog) dialog.close(submitter && submitter.hasAttribute("value") ? submitter.getAttribute("value") : undefined);
  }

  class HTMLLabelElement extends HTMLElement {
    get htmlFor() { return this.getAttribute("for") || ""; }
    set htmlFor(v) { this.setAttribute("for", v); }
    get control() {
      const f = this.getAttribute("for");
      if (f) return G.document.getElementById(f);
      return this.querySelector("input, select, textarea, button");
    }
    get form() { const c = this.control; return c ? c.form : null; }
  }
  htmlClass("label", HTMLLabelElement);

  class HTMLDetailsElement extends HTMLElement {}
  reflectBool(HTMLDetailsElement, ["open"]);
  reflect(HTMLDetailsElement, ["name"]);
  htmlClass("details", HTMLDetailsElement);
  class HTMLDialogElement extends HTMLElement {
    get returnValue() { return H.dialogValue(this[ID]); }
    set returnValue(v) { H.setDialogValue(this[ID], String(v)); }
    get closedBy() {
      const given = (this.getAttribute("closedby") || "").toLowerCase();
      if (given === "any" || given === "closerequest" || given === "none") return given;
      return H.topLayerKind(this[ID]) === "modal" ? "closerequest" : "none";
    }
    set closedBy(v) { this.setAttribute("closedby", v); }
    show() { topLayer().showDialog(this, false); }
    showModal() { topLayer().showDialog(this, true); }
    close(v) { topLayer().close(this, v); }
    requestClose(v) { topLayer().requestClose(this, v); }
  }
  reflectBool(HTMLDialogElement, ["open"]);
  htmlClass("dialog", HTMLDialogElement);

  class HTMLImageElement extends HTMLElement {
    get src() { const s = this.getAttribute("src"); return s === null ? "" : H.resolve(s); }
    set src(v) { this.setAttribute("src", v); }
    get currentSrc() { const s = H.imageSource(this[ID]); return s === undefined || s === null ? "" : H.resolve(s); }
    _decoded() {
      if (this._image === undefined) {
        const s = H.imageSource(this[ID]);
        if (s && !H.imageReady(s)) {
          if (this._awaits !== s) scheduleImageLoad(this);
          return null;
        }
        try { this._image = s ? H.loadImage(s) : null; } catch (e) { this._image = null; }
      }
      return this._image;
    }
    get complete() {
      if (this._image !== undefined) return true;
      const s = H.imageSource(this[ID]);
      if (!s || H.imageReady(s)) return true;
      if (this._awaits !== s) scheduleImageLoad(this);
      return false;
    }
    get naturalWidth() { const i = this._decoded(); return i ? Math.round(i[1] / H.imageDensity(this[ID])) : 0; }
    get naturalHeight() { const i = this._decoded(); return i ? Math.round(i[2] / H.imageDensity(this[ID])) : 0; }
    get width() { const a = this.getAttribute("width"); return a !== null ? parseInt(a, 10) || 0 : this.naturalWidth; }
    set width(v) { this.setAttribute("width", v); }
    get height() { const a = this.getAttribute("height"); return a !== null ? parseInt(a, 10) || 0 : this.naturalHeight; }
    set height(v) { this.setAttribute("height", v); }
    decode() {
      return new Promise((resolve, reject) => whenImage(this, (ok) => {
        if (ok) resolve(); else reject(new DOMException("cannot decode", "EncodingError"));
      }));
    }
  }
  reflect(HTMLImageElement, ["name", "alt", "crossOrigin", "loading", "decoding", "srcset", "sizes"]);
  reflect(HTMLImageElement, ["fetchPriority", "referrerPolicy", "useMap"]);
  reflectBool(HTMLImageElement, ["isMap"]);
  htmlClass("img", HTMLImageElement);
  // What waits for images that did not come yet.
  const waitingImages = [];
  // Calls `done` with whether the image can be shown, once that is known, unless it was given
  // another source by then.
  let readyImages = [];
  function tellReadyImages() {
    const all = readyImages;
    readyImages = [];
    for (const tell of all) tell();
  }
  function whenImage(img, done) {
    const src = H.imageSource(img[ID]);
    const tell = () => { if (H.imageSource(img[ID]) === src) done(!!img._decoded()); };
    if (!src || H.imageReady(src)) { if (readyImages.push(tell) === 1) later(tellReadyImages, 0); }
    else H.imagesWaiting(waitingImages.push({ src, tell }));
  }
  function scheduleImageLoad(img) {
    img._awaits = H.imageSource(img[ID]);
    whenImage(img, (ok) => {
      img._told = img._awaits;
      img._awaits = undefined;
      fire(img, new Event(ok ? "load" : "error"));
    });
  }
  // Something listens for the load of an image. (Others load when they are laid out, and nobody
  // hears of it.)
  let nearImages = null;
  function expectImage(img) {
    const src = H.imageSource(img[ID]);
    if (!src || img._awaits === src || img._told === src) return;
    // (It is late for what was there before.)
    if (readyState === "complete" && H.connected(img[ID]) && H.imageKnown(src)) return;
    if (H.connected(img[ID]) && !H.imageKnown(src) && lower(img.getAttribute("loading")) === "lazy") {
      if (nearImages === null) {
        nearImages = new G.IntersectionObserver((entries) => {
          for (const entry of entries) {
            if (!entry.isIntersecting) continue;
            nearImages.unobserve(entry.target);
            if (entry.target._told === undefined) scheduleImageLoad(entry.target);
          }
        }, { rootMargin: "1250px" });
      }
      nearImages.observe(img);
      return;
    }
    scheduleImageLoad(img);
  }
  const lower = (text) => text === null ? "" : text.trim().toLowerCase();
  const expectsImage = (id) => H.getAttr(id, "onload") !== undefined || H.getAttr(id, "onerror") !== undefined;
  // The images in `root` whose attributes listen for their load.
  function expectImagesIn(root) {
    if (H.kind(root) < 0) return;
    for (const id of H.qsa(root, "img[onload], img[onerror]")) expectImage(wrap(id));
  }
  // An image was given another source.
  function imageChanged(id) {
    const img = cached(id) || (expectsImage(id) ? wrap(id) : null);
    if (!img) return;
    img._image = img._told = img._awaits = undefined;
    if (!H.imageSource(id)) return;
    if (!H.connected(id)) scheduleImageLoad(img);
    else if (expectsImage(id) || hasHandlers(img)) expectImage(img);
  }
  G.Image = function (w, h) {
    const img = G.document.createElement("img");
    if (w !== undefined) img.width = w;
    if (h !== undefined) img.height = h;
    return img;
  };

  class HTMLScriptElement extends HTMLElement {
    get src() { const s = this.getAttribute("src"); return s === null ? "" : H.resolve(s); }
    set src(v) { setTrustedAttribute(this, "src", trusted("TrustedScriptURL", v, "HTMLScriptElement src")); }
    get text() { return this.textContent; }
    set text(v) {
      const text = trusted("TrustedScript", v, "HTMLScriptElement text");
      withoutTrustedTypes(() => { this.textContent = text; });
    }
  }
  reflect(HTMLScriptElement, ["type", "charset", "crossOrigin", "integrity"]);
  reflect(HTMLScriptElement, ["fetchPriority", "referrerPolicy"]);
  reflectBool(HTMLScriptElement, ["async", "defer", "noModule"]);
  // Inserted scripts run in no order, unless a page asks for one with `async = false`.
  const inOrder = new Set();
  const asyncOfScript = Object.getOwnPropertyDescriptor(HTMLScriptElement.prototype, "async");
  Object.defineProperty(HTMLScriptElement.prototype, "async", {
    configurable: true,
    enumerable: asyncOfScript.enumerable,
    get: asyncOfScript.get,
    set(v) {
      asyncOfScript.set.call(this, v);
      if (v) inOrder.delete(this[ID]); else inOrder.add(this[ID]);
    },
  });
  htmlClass("script", HTMLScriptElement);
  const ran = new Set();
  function markScriptsStarted(rootId) {
    const roots = [rootId];
    while (roots.length > 0) {
      for (const id of H.qsa(roots.pop(), "script,template")) {
        if (H.tag(id) === "script") ran.add(id);
        else if (H.contents(id) >= 0) roots.push(H.contents(id));
      }
    }
  }
  function runInsertedScripts(rootId) {
    runScripts(H.kind(rootId) === 1 && H.tag(rootId) === "script" ? [rootId] : H.qsa(rootId, "script"));
  }
  function runScripts(ids) {
    for (const id of ids) {
      if (ran.has(id)) continue;
      ran.add(id);
      runScriptElement(wrap(id));
    }
  }
  // Inserted scripts whose source did not come yet.
  const waitingScripts = [];
  // Runs the first of them that can run now, or tells about an image that came. Whether there
  // was one.
  function runArrived() {
    let isHeld = false;
    for (let i = 0; i < waitingScripts.length; i++) {
      const script = waitingScripts[i];
      const isOrdered = inOrder.has(script[ID]);
      if (!(isOrdered && isHeld) && H.scriptReady(script[ID])) {
        waitingScripts.splice(i, 1);
        H.scriptsWaiting(waitingScripts.length);
        runNow(script);
        return true;
      }
      isHeld = isHeld || isOrdered;
    }
    const came = waitingImages.findIndex((image) => H.imageReady(image.src));
    if (came < 0) return false;
    const [image] = waitingImages.splice(came, 1);
    H.imagesWaiting(waitingImages.length);
    image.tell();
    return true;
  }
  function runScriptElement(script) {
    const isHeld = inOrder.has(script[ID]) && waitingScripts.some((other) => inOrder.has(other[ID]));
    if (isHeld || !H.scriptReady(script[ID])) {
      H.scriptsWaiting(waitingScripts.push(script));
      return;
    }
    runNow(script);
  }
  function runNow(script) {
    const type = (script.getAttribute("type") || "").trim().toLowerCase();
    if (type === "importmap" || (type && type !== "module" && !/^(text|application)\/(x-)?(java|ecma|j|live)script[\d.]*$/.test(type))) {
      if (type === "importmap") H.runScript(script[ID]);
      return;
    }
    const prev = G.document.currentScript;
    currentScript = type === "module" ? null : script;
    let ok = true;
    try {
      ok = H.runScript(script[ID]);
    } catch (e) {
      ok = false;
      reportError(e);
    }
    currentScript = prev;
    if (script.hasAttribute("src")) later(() => fire(script, new Event(ok ? "load" : "error")), 0);
  }

  class HTMLStyleElement extends HTMLElement { get sheet() { return { cssRules: [], insertRule() { return 0; }, deleteRule() {} }; } }
  reflect(HTMLStyleElement, ["media", "type"]);
  htmlClass("style", HTMLStyleElement);
  class HTMLLinkElement extends HTMLElement {}
  reflect(HTMLLinkElement, ["rel", "href", "type", "media", "as"]);
  reflect(HTMLLinkElement, ["crossOrigin", "integrity", "hreflang", "imageSrcset", "imageSizes", "fetchPriority", "referrerPolicy"]);
  tokenLists(HTMLLinkElement, { relList: "rel", sizes: "sizes" });
  htmlClass("link", HTMLLinkElement);
  class HTMLMetaElement extends HTMLElement {}
  reflect(HTMLMetaElement, ["name", "content", "media", "scheme"]);
  Object.defineProperty(HTMLMetaElement.prototype, "httpEquiv", {
    get() { return this.getAttribute("http-equiv") || ""; },
    set(v) { this.setAttribute("http-equiv", v); },
    enumerable: true, configurable: true,
  });
  htmlClass("meta", HTMLMetaElement);
  class HTMLBodyElement extends HTMLElement {}
  defineHandlerAccessors(HTMLBodyElement.prototype, BODY_EVENTS, windowGet, windowSet);
  htmlClass("body", HTMLBodyElement);
  class HTMLHtmlElement extends HTMLElement {}
  htmlClass("html", HTMLHtmlElement);
  class HTMLHeadElement extends HTMLElement {}
  htmlClass("head", HTMLHeadElement);
  class HTMLDivElement extends HTMLElement {}
  htmlClass("div", HTMLDivElement);
  class HTMLSpanElement extends HTMLElement {}
  htmlClass("span", HTMLSpanElement);
  class HTMLParagraphElement extends HTMLElement {}
  htmlClass("p", HTMLParagraphElement);
  let tablesModule = null;
  const tables = () => tablesModule || (tablesModule = H.module("tables")(H, { ID, DOMException, collection, wrap }));
  class HTMLTableElement extends HTMLElement {
    get rows() { return tables().rows(this); }
    insertRow(index) { return tables().insertRow(this, index); }
    deleteRow(index) { tables().deleteRow(this, index); }
    get caption() { return tables().part(this, "caption"); }
    set caption(v) { tables().setPart(this, "caption", v); }
    createCaption() { return tables().createPart(this, "caption"); }
    deleteCaption() { tables().deletePart(this, "caption"); }
    get tHead() { return tables().part(this, "thead"); }
    set tHead(v) { tables().setPart(this, "thead", v); }
    createTHead() { return tables().createPart(this, "thead"); }
    deleteTHead() { tables().deletePart(this, "thead"); }
    get tFoot() { return tables().part(this, "tfoot"); }
    set tFoot(v) { tables().setPart(this, "tfoot", v); }
    createTFoot() { return tables().createPart(this, "tfoot"); }
    deleteTFoot() { tables().deletePart(this, "tfoot"); }
    get tBodies() { return tables().bodies(this); }
    createTBody() { return tables().createBody(this); }
  }
  htmlClass("table", HTMLTableElement);
  // Those that have nothing of their own but what they reflect.
  class HTMLHeadingElement extends HTMLElement {}
  htmlClass("h1 h2 h3 h4 h5 h6", HTMLHeadingElement);
  class HTMLUListElement extends HTMLElement {}
  htmlClass("ul", HTMLUListElement);
  class HTMLOListElement extends HTMLElement {}
  reflect(HTMLOListElement, ["type"]);
  reflectBool(HTMLOListElement, ["reversed"]);
  reflectNumber(HTMLOListElement, ["start"]);
  htmlClass("ol", HTMLOListElement);
  class HTMLLIElement extends HTMLElement {}
  reflectNumber(HTMLLIElement, ["value"]);
  htmlClass("li", HTMLLIElement);
  class HTMLDListElement extends HTMLElement {}
  htmlClass("dl", HTMLDListElement);
  class HTMLHRElement extends HTMLElement {}
  htmlClass("hr", HTMLHRElement);
  class HTMLBRElement extends HTMLElement {}
  htmlClass("br", HTMLBRElement);
  class HTMLPreElement extends HTMLElement {}
  htmlClass("pre", HTMLPreElement);
  class HTMLQuoteElement extends HTMLElement {}
  reflect(HTMLQuoteElement, ["cite"]);
  htmlClass("blockquote q", HTMLQuoteElement);
  class HTMLModElement extends HTMLElement {}
  reflect(HTMLModElement, ["cite", "dateTime"]);
  htmlClass("ins del", HTMLModElement);
  class HTMLTimeElement extends HTMLElement {}
  reflect(HTMLTimeElement, ["dateTime"]);
  htmlClass("time", HTMLTimeElement);
  class HTMLTitleElement extends HTMLElement {
    get text() { return this.textContent; }
    set text(v) { this.textContent = v; }
  }
  htmlClass("title", HTMLTitleElement);
  class HTMLBaseElement extends HTMLElement {
    get href() { const h = this.getAttribute("href"); try { return new URL(h || "", G.document.URL).href; } catch (e) { return h || ""; } }
    set href(v) { this.setAttribute("href", v); }
  }
  reflect(HTMLBaseElement, ["target"]);
  htmlClass("base", HTMLBaseElement);
  class HTMLPictureElement extends HTMLElement {}
  htmlClass("picture", HTMLPictureElement);
  class HTMLSourceElement extends HTMLElement {}
  reflect(HTMLSourceElement, ["src", "srcset", "sizes", "type", "media"]);
  reflectNumber(HTMLSourceElement, ["width", "height"]);
  htmlClass("source", HTMLSourceElement);
  class HTMLTableSectionElement extends HTMLElement {
    get rows() { return tables().sectionRows(this); }
    insertRow(index) { return tables().insertSectionRow(this, index); }
    deleteRow(index) { tables().deleteSectionRow(this, index); }
  }
  htmlClass("thead tbody tfoot", HTMLTableSectionElement);
  class HTMLTableRowElement extends HTMLElement {
    get cells() { return tables().cells(this); }
    get rowIndex() { return tables().rowIndex(this); }
    get sectionRowIndex() { return tables().sectionRowIndex(this); }
    insertCell(index) { return tables().insertCell(this, index); }
    deleteCell(index) { tables().deleteCell(this, index); }
  }
  htmlClass("tr", HTMLTableRowElement);
  class HTMLTableCellElement extends HTMLElement {
    get cellIndex() { return tables().cellIndex(this); }
  }
  reflect(HTMLTableCellElement, ["headers", "abbr", "scope"]);
  reflectNumber(HTMLTableCellElement, ["colSpan", "rowSpan"]);
  htmlClass("td th", HTMLTableCellElement);
  class HTMLTemplateElement extends HTMLElement {
    get content() { return wrap(H.contents(this[ID])); }
  }
  htmlClass("template", HTMLTemplateElement);
  // An iframe's browsing context is another realm in this heap (see frames.rs): `null` on
  // engines without realms, or when the host has no frame for it.
  class HTMLIFrameElement extends HTMLElement {
    get contentWindow() { return H.frameWindow(this[ID]); }
    get contentDocument() { return H.frameDocument(this[ID]); }
    get src() { const v = this.getAttribute("src"); return v === null || v === "" ? "" : new URL(v, baseHref()).href; }
    set src(v) { this.setAttribute("src", v); }
    get srcdoc() { return this.getAttribute("srcdoc") || ""; }
    set srcdoc(v) { this.setAttribute("srcdoc", v); }
    get name() { return this.getAttribute("name") || ""; }
    set name(v) { this.setAttribute("name", v); }
    setAttribute(k, v) {
      super.setAttribute(k, v);
      const name = String(k).toLowerCase();
      if (name === "src" || name === "srcdoc") H.frameChanged(this[ID]);
    }
    removeAttribute(k) {
      super.removeAttribute(k);
      const name = String(k).toLowerCase();
      if (name === "src" || name === "srcdoc") H.frameChanged(this[ID]);
    }
  }
  tokenLists(HTMLIFrameElement, { sandbox: "sandbox" });
  htmlClass("iframe", HTMLIFrameElement);
  reflect(HTMLIFrameElement, ["allow", "width", "height", "loading", "referrerPolicy"]);
  reflectBool(HTMLIFrameElement, ["allowFullscreen"]);
  class HTMLTableColElement extends HTMLElement {}
  reflectNumber(HTMLTableColElement, ["span"]);
  htmlClass("col colgroup", HTMLTableColElement);
  class HTMLOptGroupElement extends HTMLElement {}
  reflect(HTMLOptGroupElement, ["label"]);
  reflectBool(HTMLOptGroupElement, ["disabled"]);
  htmlClass("optgroup", HTMLOptGroupElement);
  class HTMLFieldSetElement extends HTMLElement {
    get type() { return "fieldset"; }
    get form() { return this.closest("form"); }
  }
  reflect(HTMLFieldSetElement, ["name"]);
  reflectBool(HTMLFieldSetElement, ["disabled"]);
  htmlClass("fieldset", HTMLFieldSetElement);
  class HTMLOutputElement extends HTMLElement {
    get type() { return "output"; }
    get form() { return this.closest("form"); }
    get value() { return this.textContent; }
    set value(v) { this.textContent = v; }
  }
  reflect(HTMLOutputElement, ["name"]);
  tokenLists(HTMLOutputElement, { htmlFor: "for" });
  htmlClass("output", HTMLOutputElement);
  class HTMLDataElement extends HTMLElement {}
  reflect(HTMLDataElement, ["value"]);
  htmlClass("data", HTMLDataElement);
  class HTMLMapElement extends HTMLElement {
    get areas() { return this.getElementsByTagName("area"); }
  }
  reflect(HTMLMapElement, ["name"]);
  htmlClass("map", HTMLMapElement);
  class HTMLAreaElement extends HTMLElement {}
  reflect(HTMLAreaElement, ["alt", "coords", "shape", "target", "rel", "download", "ping", "referrerPolicy"]);
  reflectUrl(HTMLAreaElement, ["href"]);
  tokenLists(HTMLAreaElement, { relList: "rel" });
  htmlClass("area", HTMLAreaElement);
  class HTMLEmbedElement extends HTMLElement {}
  reflect(HTMLEmbedElement, ["type", "width", "height"]);
  reflectUrl(HTMLEmbedElement, ["src"]);
  htmlClass("embed", HTMLEmbedElement);
  class HTMLObjectElement extends HTMLElement {}
  reflect(HTMLObjectElement, ["type", "name", "width", "height", "useMap"]);
  reflectUrl(HTMLObjectElement, ["data"]);
  htmlClass("object", HTMLObjectElement);
  // A number of `el`'s attribute, or `other`.
  const measure = (el, name, other) => { const n = parseFloat(el.getAttribute(name)); return Number.isFinite(n) ? n : other; };
  const between = (n, low, high) => Math.max(low, Math.min(n, high));
  const setMeasure = (el, name, v) => {
    v = Number(v);
    if (!Number.isFinite(v)) throw new TypeError("The provided double value is non-finite.");
    el.setAttribute(name, String(v));
  };
  class HTMLProgressElement extends HTMLElement {
    get max() { const n = measure(this, "max", 1); return n > 0 ? n : 1; }
    set max(v) { if (!(Number(v) <= 0)) setMeasure(this, "max", v); }
    get value() { return between(measure(this, "value", 0), 0, this.max); }
    set value(v) { setMeasure(this, "value", v); }
    get position() { return this.hasAttribute("value") ? this.value / this.max : -1; }
  }
  htmlClass("progress", HTMLProgressElement);
  class HTMLMeterElement extends HTMLElement {
    get min() { return measure(this, "min", 0); }
    set min(v) { setMeasure(this, "min", v); }
    get max() { return Math.max(measure(this, "max", 1), this.min); }
    set max(v) { setMeasure(this, "max", v); }
    get value() { return between(measure(this, "value", 0), this.min, this.max); }
    set value(v) { setMeasure(this, "value", v); }
    get low() { return between(measure(this, "low", this.min), this.min, this.max); }
    set low(v) { setMeasure(this, "low", v); }
    get high() { return between(measure(this, "high", this.max), this.low, this.max); }
    set high(v) { setMeasure(this, "high", v); }
    get optimum() { return between(measure(this, "optimum", (this.min + this.max) / 2), this.min, this.max); }
    set optimum(v) { setMeasure(this, "optimum", v); }
  }
  htmlClass("meter", HTMLMeterElement);
  // Nothing can be played here: a page that asks hears so, and shows what it has instead.
  class HTMLMediaElement extends HTMLElement {
    get currentSrc() { return ""; }
    get paused() { return true; }
    get ended() { return false; }
    get seeking() { return false; }
    get readyState() { return 0; }
    get networkState() { return this.hasAttribute("src") ? 3 : 0; }
    get duration() { return NaN; }
    get error() { return null; }
    get currentTime() { return 0; }
    set currentTime(v) {}
    canPlayType() { return ""; }
    play() { return Promise.reject(new DOMException("The element has no supported sources.", "NotSupportedError")); }
    pause() {}
    load() {}
  }
  const mediaState = new WeakMap();
  const MEDIA = { volume: 1, playbackRate: 1, defaultPlaybackRate: 1 };
  sharedAccessors(HTMLMediaElement, Object.keys(MEDIA), function (name) {
    const state = mediaState.get(this);
    return state && name in state ? state[name] : MEDIA[name];
  }, function (name, v) {
    v = Number(v);
    if (name === "volume" && !(v >= 0 && v <= 1)) throw new DOMException("The volume provided (" + v + ") is outside the range [0, 1].", "IndexSizeError");
    mediaState.set(this, Object.assign(mediaState.get(this) || {}, { [name]: v }));
  });
  Object.defineProperty(HTMLMediaElement.prototype, "muted", {
    get() { const state = mediaState.get(this); return state && "muted" in state ? state.muted : this.hasAttribute("muted"); },
    set(v) { mediaState.set(this, Object.assign(mediaState.get(this) || {}, { muted: !!v })); },
    enumerable: true, configurable: true,
  });
  Object.defineProperty(HTMLMediaElement.prototype, "defaultMuted", {
    get() { return this.hasAttribute("muted"); },
    set(v) { this.toggleAttribute("muted", !!v); },
    enumerable: true, configurable: true,
  });
  reflect(HTMLMediaElement, ["preload", "crossOrigin"]);
  reflectBool(HTMLMediaElement, ["controls", "autoplay", "loop"]);
  reflectUrl(HTMLMediaElement, ["src"]);
  G.HTMLMediaElement = HTMLMediaElement;
  class HTMLVideoElement extends HTMLMediaElement {
    get videoWidth() { return 0; }
    get videoHeight() { return 0; }
  }
  reflectBool(HTMLVideoElement, ["playsInline"]);
  reflectNumber(HTMLVideoElement, ["width", "height"]);
  reflectUrl(HTMLVideoElement, ["poster"]);
  htmlClass("video", HTMLVideoElement);
  class HTMLAudioElement extends HTMLMediaElement {}
  htmlClass("audio", HTMLAudioElement);
  G.Audio = function (src) {
    const audio = G.document.createElement("audio");
    audio.preload = "auto";
    if (src !== undefined) audio.src = src;
    return audio;
  };
  G.Audio.prototype = HTMLAudioElement.prototype;
  class HTMLTrackElement extends HTMLElement {}
  reflect(HTMLTrackElement, ["kind", "srclang", "label"]);
  reflectBool(HTMLTrackElement, ["default"]);
  reflectUrl(HTMLTrackElement, ["src"]);
  htmlClass("track", HTMLTrackElement);
  class HTMLTableCaptionElement extends HTMLElement {}
  htmlClass("caption", HTMLTableCaptionElement);
  class HTMLLegendElement extends HTMLElement {
    get form() { const set = this.parentElement; return set instanceof HTMLFieldSetElement ? set.form : null; }
  }
  htmlClass("legend", HTMLLegendElement);
  class HTMLDataListElement extends HTMLElement { get options() { return this.getElementsByTagName("option"); } }
  htmlClass("datalist", HTMLDataListElement);
  class HTMLMenuElement extends HTMLElement {}
  htmlClass("menu", HTMLMenuElement);
  class HTMLFontElement extends HTMLElement {}
  htmlClass("font", HTMLFontElement);
  class HTMLMarqueeElement extends HTMLElement {}
  htmlClass("marquee", HTMLMarqueeElement);
  class HTMLFrameElement extends HTMLElement {}
  htmlClass("frame", HTMLFrameElement);
  class HTMLFrameSetElement extends HTMLElement {}
  htmlClass("frameset", HTMLFrameSetElement);
  class HTMLParamElement extends HTMLElement {}
  htmlClass("param", HTMLParamElement);
  class HTMLDirectoryElement extends HTMLElement {}
  htmlClass("dir", HTMLDirectoryElement);
  class HTMLSlotElement extends HTMLElement {
    assign(...nodes) {
      for (const node of nodes) {
        if (!(node instanceof Element) && !(node instanceof Text)) throw new TypeError("Failed to execute 'assign' on 'HTMLSlotElement': parameter 1 is not of type 'Node'.");
      }
      H.slotAssign(this[ID], nodes.map(idOf));
    }
    assignedNodes(options) { return H.assignedNodes(this[ID], !!(options && options.flatten)).map(wrap); }
    assignedElements(options) { return this.assignedNodes(options).filter((node) => node.nodeType === 1); }
  }
  reflect(HTMLSlotElement, ["name"]);
  htmlClass("slot", HTMLSlotElement);

  class HTMLUnknownElement extends HTMLElement {}
  G.HTMLUnknownElement = HTMLUnknownElement;

  // ---------- canvas ----------
  let canvasModule = null;
  const canvas = () => canvasModule || (canvasModule = H.module("canvas")(H, { ID, DOMException, DOMMatrix, HTMLCanvasElement, ImageData }));
  class ImageData {
    constructor(a, b, c) {
      if (typeof a === "number") { this.width = a; this.height = b; this.data = new Uint8ClampedArray(a * b * 4); }
      else { this.data = a; this.width = b; this.height = c === undefined ? a.length / 4 / b : c; }
      this.colorSpace = "srgb";
    }
  }

  class HTMLCanvasElement extends HTMLElement {
    get width() { const v = parseInt(this.getAttribute("width"), 10); return v >= 0 ? v : 300; }
    set width(v) { this.setAttribute("width", String(Math.max(0, v | 0))); this._reset(); }
    get height() { const v = parseInt(this.getAttribute("height"), 10); return v >= 0 ? v : 150; }
    set height(v) { this.setAttribute("height", String(Math.max(0, v | 0))); this._reset(); }
    // Setting either dimension clears the bitmap and the context state.
    _reset() {
      H.canvasResize(this[ID], this.width, this.height, true);
      if (this._ctx) { this._ctx._clear(); }
    }
    getContext(kind) {
      if (kind !== "2d") return null;
      if (!this._ctx) {
        H.canvasResize(this[ID], this.width, this.height, false);
        Object.defineProperty(this, "_ctx", { value: new (canvas().CanvasRenderingContext2D)(this), configurable: true });
        // A drawn canvas must outlive its wrapper while connected.
        pinned.add(this);
      }
      return this._ctx;
    }
    // The bitmap encoded (PNG, the one type offered; other types fall back to it).
    toDataURL(type, quality) {
      if (!this._ctx) H.canvasResize(this[ID], this.width, this.height, false);
      return H.canvasDataUrl(this[ID], type === undefined ? "image/png" : String(type), typeof quality === "number" ? quality : NaN);
    }
    toBlob(callback, type, quality) {
      if (typeof callback !== "function") throw new TypeError("toBlob requires a callback");
      const url = this.toDataURL(type, quality);
      let blob = null;
      const comma = url.indexOf(",");
      if (url !== "data:," && comma > 0) {
        const binary = G.atob(url.slice(comma + 1));
        const bytes = new Uint8Array(binary.length);
        for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
        blob = new Blob([bytes], { type: url.slice(5, url.indexOf(";")) });
      }
      later(() => callback(blob), 0);
    }
    captureStream() { return null; }
  }
  htmlClass("canvas", HTMLCanvasElement);

  // ---------- SVG ----------
  const SVG_CLASSES = {};
  class SVGElement extends Element {
    get ownerSVGElement() { let p = this.parentElement; while (p && !(p instanceof SVGSVGElement)) p = p.parentElement; return p; }
    get viewportElement() { return this.ownerSVGElement; }
    get className() {
      const el = this;
      return { get baseVal() { return el.getAttribute("class") || ""; }, set baseVal(v) { el.setAttribute("class", v); }, get animVal() { return el.getAttribute("class") || ""; } };
    }
    set className(v) { this.setAttribute("class", v); }
    get tabIndex() { const v = this.getAttribute("tabindex"); return v === null ? -1 : parseInt(v, 10); }
    focus() { focusElement(this); }
  }
  class SVGGraphicsElement extends SVGElement {
    getBBox() { return svg().svgBBox(this); }
    getCTM() { return new DOMMatrix(svg().svgTransform(this.getAttribute("transform"))); }
    getScreenCTM() {
      let m = new DOMMatrix();
      const chain = [];
      for (let el = this; el && el instanceof SVGElement; el = el.parentElement) chain.unshift(el);
      const root = chain[0];
      const r = root && root.parentElement ? clientRect(root) : new DOMRect();
      m = new DOMMatrix([1, 0, 0, 1, r.left, r.top]);
      for (const el of chain) if (el !== root) m = m.multiply(new DOMMatrix(svg().svgTransform(el.getAttribute("transform"))));
      return m;
    }
    get transform() {
      const el = this;
      return { baseVal: { consolidate() { const t = el.getAttribute("transform"); if (!t) return null; return { matrix: new DOMMatrix(svg().svgTransform(t)) }; }, get numberOfItems() { return el.getAttribute("transform") ? 1 : 0; } } };
    }
    getComputedTextLength() { return svg().textWidth(this); }
    getTotalLength() { return svg().pathLength(this); }
    getPointAtLength(d) { return svg().pointAtLength(this, d); }
    getNumberOfChars() { return this.textContent.length; }
    getSubStringLength(start, count) { return svg().measureSvgText(this, this.textContent.substr(start, count)); }
    isPointInFill() { return false; }
  }
  class SVGSVGElement extends SVGGraphicsElement {
    createSVGPoint() { return new DOMPoint(); }
    createSVGMatrix() { return new DOMMatrix(); }
    createSVGTransformFromMatrix(m) { return { matrix: m }; }
    get viewBox() {
      const el = this;
      const parts = () => (el.getAttribute("viewBox") || "").split(/[\s,]+/).map(Number);
      return { get baseVal() { const p = parts(); return p.length === 4 && p.every(isFinite) ? { x: p[0], y: p[1], width: p[2], height: p[3] } : null; } };
    }
    pauseAnimations() {}
    unpauseAnimations() {}
    suspendRedraw() { return 0; }
    unsuspendRedraw() {}
    forceRedraw() {}
  }
  for (const t of ["svg"]) SVG_CLASSES[t] = SVGSVGElement;
  class SVGTextContentElement extends SVGGraphicsElement {}
  function svgClass(tags, cls) {
    for (const tag of tags.split(" ")) SVG_CLASSES[tag] = cls;
    G[cls.name] = cls;
  }
  class SVGTextPositioningElement extends SVGTextContentElement {}
  G.SVGTextPositioningElement = SVGTextPositioningElement;
  svgClass("text", class SVGTextElement extends SVGTextPositioningElement {});
  svgClass("tspan", class SVGTSpanElement extends SVGTextPositioningElement {});
  svgClass("textPath", class SVGTextPathElement extends SVGTextContentElement {});
  class SVGGeometryElement extends SVGGraphicsElement {}
  G.SVGGeometryElement = SVGGeometryElement;
  svgClass("path", class SVGPathElement extends SVGGeometryElement {});
  svgClass("rect", class SVGRectElement extends SVGGeometryElement {});
  svgClass("circle", class SVGCircleElement extends SVGGeometryElement {});
  svgClass("ellipse", class SVGEllipseElement extends SVGGeometryElement {});
  svgClass("line", class SVGLineElement extends SVGGeometryElement {});
  svgClass("polyline", class SVGPolylineElement extends SVGGeometryElement {});
  svgClass("polygon", class SVGPolygonElement extends SVGGeometryElement {});
  svgClass("g", class SVGGElement extends SVGGraphicsElement {});
  svgClass("a", class SVGAElement extends SVGGraphicsElement {});
  svgClass("defs", class SVGDefsElement extends SVGGraphicsElement {});
  svgClass("use", class SVGUseElement extends SVGGraphicsElement {});
  svgClass("image", class SVGImageElement extends SVGGraphicsElement {});
  svgClass("switch", class SVGSwitchElement extends SVGGraphicsElement {});
  svgClass("symbol", class SVGSymbolElement extends SVGGraphicsElement {});
  class SVGGradientElement extends SVGElement {}
  G.SVGGradientElement = SVGGradientElement;
  svgClass("linearGradient", class SVGLinearGradientElement extends SVGGradientElement {});
  svgClass("radialGradient", class SVGRadialGradientElement extends SVGGradientElement {});
  svgClass("stop", class SVGStopElement extends SVGElement {});
  svgClass("clipPath", class SVGClipPathElement extends SVGElement {});
  svgClass("mask", class SVGMaskElement extends SVGElement {});
  svgClass("pattern", class SVGPatternElement extends SVGElement {});
  svgClass("marker", class SVGMarkerElement extends SVGElement {});
  svgClass("filter", class SVGFilterElement extends SVGElement {});
  svgClass("title", class SVGTitleElement extends SVGElement {});
  svgClass("desc", class SVGDescElement extends SVGElement {});
  svgClass("metadata", class SVGMetadataElement extends SVGElement {});
  svgClass("style", class SVGStyleElement extends SVGElement {});
  svgClass("script", class SVGScriptElement extends SVGElement {});
  class SVGForeignObjectElement extends SVGGraphicsElement {}
  SVG_CLASSES.foreignObject = SVGForeignObjectElement;

  let svgModule = null;
  const svg = () => svgModule || (svgModule = H.module("svg")(H, { ID, styleOf, splitDeclarations, DOMRect, DOMPoint, DOMMatrix, SVGElement }));
  class DOMPoint {
    constructor(x, y, z, w) { this.x = x || 0; this.y = y || 0; this.z = z || 0; this.w = w === undefined ? 1 : w; }
    matrixTransform(m) { return new DOMPoint(m.a * this.x + m.c * this.y + m.e, m.b * this.x + m.d * this.y + m.f); }
    static fromPoint(p) { return new DOMPoint(p.x, p.y, p.z, p.w); }
  }
  class DOMMatrix {
    constructor(init) {
      const v = Array.isArray(init) && init.length === 6 ? init : [1, 0, 0, 1, 0, 0];
      [this.a, this.b, this.c, this.d, this.e, this.f] = v.map(Number);
    }
    get m11() { return this.a; } get m12() { return this.b; } get m21() { return this.c; } get m22() { return this.d; } get m41() { return this.e; } get m42() { return this.f; }
    get is2D() { return true; }
    get isIdentity() { return this.a === 1 && this.b === 0 && this.c === 0 && this.d === 1 && this.e === 0 && this.f === 0; }
    multiply(o) { const a = this; return new DOMMatrix([a.a * o.a + a.c * o.b, a.b * o.a + a.d * o.b, a.a * o.c + a.c * o.d, a.b * o.c + a.d * o.d, a.a * o.e + a.c * o.f + a.e, a.b * o.e + a.d * o.f + a.f]); }
    inverse() {
      const det = this.a * this.d - this.b * this.c;
      if (!det) return new DOMMatrix([NaN, NaN, NaN, NaN, NaN, NaN]);
      return new DOMMatrix([this.d / det, -this.b / det, -this.c / det, this.a / det, (this.c * this.f - this.d * this.e) / det, (this.b * this.e - this.a * this.f) / det]);
    }
    translate(x, y) { return this.multiply(new DOMMatrix([1, 0, 0, 1, x || 0, y || 0])); }
    scale(x, y) { return this.multiply(new DOMMatrix([x, 0, 0, y === undefined ? x : y, 0, 0])); }
    rotate(deg) { const r = ((deg || 0) * Math.PI) / 180; return this.multiply(new DOMMatrix([Math.cos(r), Math.sin(r), -Math.sin(r), Math.cos(r), 0, 0])); }
    transformPoint(p) { return new DOMPoint(p.x, p.y).matrixTransform(this); }
    toString() { return "matrix(" + [this.a, this.b, this.c, this.d, this.e, this.f].join(", ") + ")"; }
  }

  // ---------- document ----------
  let activeId = -1;
  let currentScript = null;
  let writes = null;
  let parserScript = null;
  let readyState = "loading";
  let pageHidden = false;

  class DocumentFragment extends Node {
    constructor(id) {
      if (typeof id === "number") { super(id); return; }
      id = H.create("bmux-fragment");
      super(id);
      remember(id, this);
    }
    get nodeType() { return 11; }
    get nodeName() { return "#document-fragment"; }
    get children() { return childrenOf(this); }
    get childElementCount() { return elementIds(this).length; }
    get firstElementChild() { return edgeElement(this, false); }
    get lastElementChild() { return edgeElement(this, true); }
    querySelectorAll(sel) { return nodeList(H.qsa(this[ID], String(sel))); }
    querySelector(sel) { const id = H.qs(this[ID], String(sel)); return id < 0 ? null : wrap(id); }
    getElementById(id) { return this.querySelector("#" + CSS.escape(id)); }
    append(...nodes) {
      if (nodes.length === 1) this.appendChild(toNode(nodes[0]));
      else insertNodes(this, nodesOf(nodes), null);
    }
    prepend(...nodes) {
      nodes = nodesOf(nodes);
      let first = this.firstChild;
      while (first && nodes.includes(first)) first = first.nextSibling;
      insertNodes(this, nodes, first);
    }
    replaceChildren(...nodes) { replaceAll(this, nodes); }
  }

  // Constructable stylesheets: their text is what a shadow root adopts.
  const SHEET_TEXT = Symbol("sheetText");
  class CSSStyleSheet {
    constructor() { this[SHEET_TEXT] = ""; this.disabled = false; this.media = []; }
    replaceSync(text) { this[SHEET_TEXT] = String(text); adoptersChanged(this); }
    replace(text) { this.replaceSync(text); return Promise.resolve(this); }
    get cssRules() { return []; }
    insertRule(rule, index) { this[SHEET_TEXT] = String(rule) + "\n" + this[SHEET_TEXT]; adoptersChanged(this); return index || 0; }
    deleteRule() {}
  }
  function adoptersChanged(sheet) {
    for (const root of shadowRoots.values()) {
      if (root[ADOPTED].includes(sheet)) root.adoptedStyleSheets = root[ADOPTED];
    }
  }

  const ADOPTED = Symbol("adopted");
  // The object for the shadow root `id` of `host`, which may be from markup.
  function declaredShadowRoot(id, host) {
    const root = new ShadowRoot(id, host, H.names(id)[0]);
    shadowRoots.set(id, root);
    if (NATIVE_WRAPPERS) H.setWrapper(id, root);
    return root;
  }
  class ShadowRoot extends DocumentFragment {
    constructor(id, host, mode) {
      super(id);
      Object.defineProperty(this, "host", { value: host, enumerable: true });
      Object.defineProperty(this, "mode", { value: mode, enumerable: true });
      this[ADOPTED] = [];
    }
    get nodeName() { return "#document-fragment"; }
    get parentNode() { return null; }
    get innerHTML() { const out = []; for (const c of childIds(this)) serialize(c, out); return out.join(""); }
    set innerHTML(v) {
      setInnerHTML(this, trusted("TrustedHTML", v === null ? "" : v, "ShadowRoot innerHTML"));
    }
    getHTML() { return this.innerHTML; }
    setHTMLUnsafe(html) { setInnerHTML(this, trusted("TrustedHTML", html, "ShadowRoot setHTMLUnsafe"), true); }
    get adoptedStyleSheets() { return this[ADOPTED].slice(); }
    set adoptedStyleSheets(sheets) {
      const list = Array.from(sheets || []);
      for (const sheet of list) {
        if (!(sheet instanceof CSSStyleSheet)) throw new TypeError("adoptedStyleSheets takes CSSStyleSheet objects");
      }
      this[ADOPTED] = list;
      H.adoptSheets(this[ID], list.filter((sheet) => !sheet.disabled).map((sheet) => sheet[SHEET_TEXT]));
    }
    getElementById(id) { return this.querySelector("#" + CSS.escape(id)); }
    get activeElement() { return null; }
  }

  function firstTag(document, tag) {
    const id = H.qs(document[ID], tag);
    return id < 0 ? null : wrap(id);
  }
  function topElement(document, names) {
    const id = H.topElement(document[ID], names);
    return id < 0 ? null : wrap(id);
  }
  // (A name with a prefix is no selector, and XML has names in other cases.)
  function elementsByClassName(root, names) {
    const selector = names.trim().split(/\s+/).map((name) => name && "." + G.CSS.escape(name)).join("");
    return collection(() => selector ? H.qsa(root, selector) : [], false);
  }
  const elementsByTagName = (root, name) => collection(() => tagged(root, name));
  function tagged(root, name) {
    if (name === "*" || (!hasXml && /^[\w-]+$/.test(name))) return H.qsa(root, name);
    const lower = isXml(root) ? name : name.replace(/[A-Z]+/g, (letters) => letters.toLowerCase());
    return H.qsa(root, "*").filter((id) => qualifiedName(id) === (H.ns(id) === XHTML ? lower : name));
  }
  function elementsByTagNameNS(root, ns, name) {
    ns = ns === null || ns === undefined ? "" : String(ns);
    return collection(() => H.qsa(root, "*").filter((id) => (ns === "*" || H.ns(id) === ns) && (name === "*" || H.tag(id) === name)));
  }
  // A node just made belongs to the page's document: have it belong to `document`.
  function madeIn(document, id) {
    if (document[ID] !== mainDocument) H.adopt(id, document[ID]);
    return wrap(id);
  }

  // The elements in a document for a selector, in a list that it has.
  const LISTS = Symbol("lists");
  function elementsIn(document, selector, structure) {
    const lists = kept(document, LISTS, () => new Map());
    if (!lists.has(selector)) lists.set(selector, collection(() => H.qsa(document[ID], selector), structure));
    return lists.get(selector);
  }
  class Document extends Node {
    constructor(id) {
      if (typeof id === "number") { super(id); return; }
      id = H.newDocument(false);
      hasXml = true;
      if (B) B.xml();
      inertDocuments.set(id, { type: "application/xml", url: "about:blank" });
      super(id);
      remember(id, this);
    }
    get doctype() { const c = childIds(this).find((id) => H.kind(id) === 10); return c === undefined ? null : wrap(c); }
    get implementation() { return documents().implementationOf(this); }
    get documentElement() { return topElement(this, ""); }
    get head() { return topElement(this, "head"); }
    get body() { return topElement(this, "body frameset"); }
    set body(element) {
      const isBody = element instanceof HTMLElement && /^(body|frameset)$/.test(element.localName);
      if (!isBody) throw new DOMException("The body is a <body> or a <frameset>.", "HierarchyRequestError");
      const body = this.body, root = this.documentElement;
      if (body === element) return;
      if (!root) throw new DOMException("The document has no element for a body.", "HierarchyRequestError");
      if (body) body.parentNode.replaceChild(element, body); else root.appendChild(element);
    }
    get title() { const t = firstTag(this, "title"); return t ? t.textContent.replace(/\s+/g, " ").trim() : ""; }
    set title(v) { let t = firstTag(this, "title"); if (!t) { const h = this.head; if (!h) return; t = this.createElement("title"); h.appendChild(t); } t.textContent = v; }
    get readyState() { return this === G.document ? readyState : "complete"; }
    get children() { return childrenOf(this); }
    get childElementCount() { return elementIds(this).length; }
    get firstElementChild() { return edgeElement(this, false); }
    get lastElementChild() { return edgeElement(this, true); }
    get defaultView() { return this === G.document && !H.frameClosed() ? G : null; }
    get compatMode() { return this === G.document ? "CSS1Compat" : H.names(this[ID])[0]; }
    get characterSet() { return "UTF-8"; }
    get charset() { return "UTF-8"; }
    get inputEncoding() { return "UTF-8"; }
    get rootElement() { const root = this.documentElement; return root && H.tag(root[ID]) === "svg" && root.namespaceURI === SVGNS ? root : null; }
    get contentType() { return aboutDocument(this[ID]).type; }
    get URL() { return this === G.document ? locationHref : aboutDocument(this[ID]).url; }
    get documentURI() { return this.URL; }
    get location() { return this === G.document ? G.location : null; }
    get referrer() { return ""; }
    get cookie() { return ""; }
    set cookie(v) {}
    get domain() { return ""; }
    get visibilityState() { return this.hidden ? "hidden" : "visible"; }
    get hidden() { return pageHidden || this !== G.document; }
    get prerendering() { return false; }
    get wasDiscarded() { return false; }
    get activeElement() { return this === G.document && activeId >= 0 && H.connected(activeId) ? wrap(activeId) : this.body; }
    get currentScript() { return this === G.document ? currentScript : null; }
    get scrollingElement() { return this.documentElement; }
    get styleSheets() { return []; }
    get fonts() { return FONTS; }
    get forms() { return elementsIn(this, "form", true); }
    get images() { return elementsIn(this, "img", true); }
    get links() { return elementsIn(this, "a[href], area[href]", false); }
    get scripts() { return elementsIn(this, "script", true); }
    get embeds() { return elementsIn(this, "embed", true); }
    get anchors() { return elementsIn(this, "a[name]", false); }
    get dir() { const d = this.documentElement; return d ? d.getAttribute("dir") || "" : ""; }
    static parseHTMLUnsafe(html) { return documents().parseHTMLUnsafe(html); }
    hasFocus() { return this === G.document; }
    createElement(tag, options) {
      if (this !== G.document && G.document) return documents().createElement(this, String(tag));
      const name = String(tag).toLowerCase();
      const definition = ceDefinitions.get(name);
      if (definition) return new definition.ctor();
      const el = wrap(H.create(name));
      if (options && typeof options === "object" && options.is) H.setAttr(el[ID], "is", String(options.is));
      return el;
    }
    createElementNS(ns, tag) {
      tag = String(tag);
      if (this !== G.document) return documents().createElementNS(this, ns === null || ns === undefined ? "" : String(ns), tag);
      const colon = tag.indexOf(":");
      if (ns === null || ns === XHTML) return wrap(H.create(tag.slice(colon + 1).toLowerCase()));
      return wrap(H.createNS(String(ns), tag));
    }
    createTextNode(s) { return madeIn(this, H.createText(String(s))); }
    createComment(s) { return madeIn(this, H.createComment(String(s))); }
    createDocumentFragment() { return madeIn(this, H.create("bmux-fragment")); }
    createCDATASection(data) {
      if (!isXml(this[ID])) throw new DOMException("A document of HTML has no CDATA sections.", "NotSupportedError");
      return documents().createNode(this[ID], 4, "", String(data));
    }
    createProcessingInstruction(target, data) { return documents().createNode(this[ID], 7, String(target), String(data)); }
    createEvent(kind) {
      const k = String(kind).toLowerCase();
      const cls = k.startsWith("mouse") ? MouseEvent : k.startsWith("keyboard") ? KeyboardEvent : k.startsWith("custom") ? CustomEvent : k.startsWith("ui") ? UIEvent : Event;
      return new cls("");
    }
    createRange() { return new (ranges().Range)(this); }
    createTreeWalker(root, whatToShow, filter) { return traversal().createTreeWalker(arguments.length, root, whatToShow, filter); }
    createExpression(...given) { return xpath().functions.createExpression(...given); }
    createNSResolver(node) { return node; }
    evaluate(...given) { return xpath().functions.evaluate(...given); }
    createNodeIterator(root, whatToShow, filter) { return traversal().createNodeIterator(arguments.length, root, whatToShow, filter); }
    importNode(n, deep) {
      if (H.kind(idOf(n)) === 9 || n instanceof ShadowRoot) throw new DOMException("Documents and shadow roots cannot be imported.", "NotSupportedError");
      return cloneInto(n, !!deep, this[ID]);
    }
    adoptNode(n) {
      if (H.kind(idOf(n)) === 9) throw new DOMException("A document cannot be adopted.", "NotSupportedError");
      if (n instanceof ShadowRoot) throw new DOMException("A shadow root cannot be adopted.", "HierarchyRequestError");
      if (n.parentNode) removeNode(n);
      if (H.documentOf(n[ID]) !== this[ID]) H.adopt(n[ID], this[ID]);
      return n;
    }
    getElementById(id) {
      if (this === G.document) return wrap(H.byId(String(id)));
      return id === "" ? null : this.querySelector("#" + CSS.escape(String(id)));
    }
    querySelectorAll(sel) { return nodeList(H.qsa(this[ID], String(sel))); }
    querySelector(sel) { const id = H.qs(this[ID], String(sel)); return id < 0 ? null : wrap(id); }
    getElementsByTagName(t) { return elementsByTagName(this[ID], String(t)); }
    getElementsByTagNameNS(ns, t) { return elementsByTagNameNS(this[ID], ns, String(t)); }
    getElementsByClassName(c) { return elementsByClassName(this[ID], String(c)); }
    getElementsByName(n) {
      n = String(n);
      return liveList(NodeListKind, false, () => H.qsa(this[ID], "[name]").filter((id) => H.getAttr(id, "name") === n).map(wrap));
    }
    elementFromPoint(x, y) { const v = viewport(); const id = y < 0 ? -1 : H.hitTest(x / v.cw, H.shownY(y + viewTop()) / v.ch); return id >= 0 ? wrap(id) : null; }
    elementsFromPoint(x, y) { const e = this.elementFromPoint(x, y); const out = []; for (let el = e; el; el = el.parentElement) out.push(el); return out; }
    getSelection() { return G.getSelection(); }
    execCommand() { return false; }
    queryCommandSupported() { return false; }
    append(...nodes) {
      if (nodes.length === 1) this.appendChild(toNode(nodes[0]));
      else insertNodes(this, nodesOf(nodes), null);
    }
    prepend(...nodes) {
      nodes = nodesOf(nodes);
      let first = this.firstChild;
      while (first && nodes.includes(first)) first = first.nextSibling;
      insertNodes(this, nodes, first);
    }
    replaceChildren(...nodes) { replaceAll(this, nodes); }
    open() { return this; }
    close() {}
    // Scripts written after parsing run, unlike those of innerHTML.
    write(...text) { this._write(text, "Document write", ""); }
    writeln(...text) { this._write(text, "Document writeln", "\n"); }
    _write(text, sink, end) {
      const html = (ttRequired ? S().complyParts(text, sink) : text.join("")) + end;
      if (writes !== null && this[ID] === mainDocument) { writes += html; return; }
      const b = this.body;
      if (!b) return;
      const holder = this.createElement("div");
      htmlFragmentInto(holder, html);
      for (const id of childIds(holder)) b.appendChild(wrap(id));
    }
  }
  const FONTS = {
    ready: Promise.resolve(),
    status: "loaded",
    load() { return Promise.resolve([]); },
    check() { return true; },
    add() {},
    delete() { return false; },
    forEach() {},
    addEventListener() {},
    removeEventListener() {},
  };
  FONTS.ready = Promise.resolve(FONTS);

  // ---------- focus ----------
  // Script-initiated focus changes fire their own events and tell the
  // document; host-initiated ones arrive as dispatched focus events.
  function focusElement(el) {
    const next = el ? el[ID] : -1;
    if (next === activeId) return;
    const prev = activeId >= 0 ? wrap(activeId) : null;
    activeId = next;
    H.focus(next);
    if (prev && H.kind(prev[ID]) === 1) {
      fire(prev, new FocusEvent("blur", { relatedTarget: el }));
      fire(prev, new FocusEvent("focusout", { bubbles: true, relatedTarget: el }));
    }
    if (el) {
      fire(el, new FocusEvent("focus", { relatedTarget: prev }));
      fire(el, new FocusEvent("focusin", { bubbles: true, relatedTarget: prev }));
    }
  }

  // `element.click()`: checkboxes and radios change before listeners see the
  // click (and change back if it is cancelled); the default action (follow a
  // link, submit, toggle a disclosure, fire input/change) runs once the
  // current script returns.
  function activateElement(el) {
    if (el.disabled === true) return;
    const checkable = el instanceof HTMLInputElement && (el.type === "checkbox" || el.type === "radio");
    const before = checkable ? el.checked : false;
    if (checkable) el.checked = el.type === "radio" ? true : !before;
    const ok = fire(el, new MouseEvent("click", { bubbles: true, cancelable: true, view: G, detail: 0 }));
    if (!ok) {
      if (checkable) el.checked = before;
      return;
    }
    const link = linkOf(el);
    if (link && followSameDocument(link)) return;
    H.activate(el[ID], checkable && before !== el.checked);
  }

  // ---------- window ----------
  const timers = new Map(); // number -> timer
  // The same timers as a binary heap, the next due first. `place` is where a timer is in it.
  const timerQueue = [];
  let nextTimer = 1;
  // Of timers due at the same time, the one set first runs first.
  let timerOrder = 0;
  // The "timer nesting level" of what runs now: how many timers set one another up to it.
  let timerLevel = 0;
  // What time it was last, and whether it goes on while scripts run.
  let now = 0;
  let isLive = false;
  const time = () => isLive ? (now = Math.max(now, H.time())) : now;
  // How long tasks run in one tick that goes on by itself: then the host has its turn, which shows
  // what they did, before the next.
  const TASKS_MS = 12;
  let frames = [];
  // The time between two animation frames, and when the last ones ran.
  const FRAME_MS = 16;
  let lastFrame = -FRAME_MS;
  let nextFrame = 1;
  // A string handler compiles only where the CSP allows strings (HTML timer
  // initialization steps: otherwise the timer is not set).
  // A string handler (or TrustedScript) as the code the timer runs: Trusted Types first,
  // then CSP; `undefined` when the CSP refuses it (the timer is then not set).
  const timerCode = (fn, sink) => {
    const code = trusted("TrustedScript", fn, sink);
    return H.allowsEval(true) ? code : undefined;
  };
  // HTML: from the seventh timer of such a chain on, none waits for less than 4 ms.
  const waitOf = (ms) => timerLevel > 5 ? Math.max(4, ms) : ms;
  const isDueBefore = (a, b) => a.at < b.at || (a.at === b.at && a.seq < b.seq);
  // Puts `timer` where it belongs, from the free place `i` on.
  function placeTimer(timer, i) {
    const queue = timerQueue, size = queue.length;
    while (i > 0) {
      const above = queue[(i - 1) >> 1];
      if (!isDueBefore(timer, above)) break;
      queue[i] = above;
      const next = above.place;
      above.place = i;
      i = next;
    }
    for (let below = 2 * i + 1; below < size; below = 2 * i + 1) {
      if (below + 1 < size && isDueBefore(queue[below + 1], queue[below])) below++;
      const first = queue[below];
      if (!isDueBefore(first, timer)) break;
      queue[i] = first;
      first.place = i;
      i = below;
    }
    queue[i] = timer;
    timer.place = i;
  }
  function setTimer(id, fn, args, at, interval, level) {
    const timer = { id, fn, args, at, interval, level, seq: timerOrder++, place: timerQueue.length };
    timers.set(id, timer);
    timerQueue[timer.place] = timer;
    placeTimer(timer, timer.place);
    return id;
  }
  function clearTimer(id) {
    const timer = timers.get(id);
    if (timer === undefined) return;
    timers.delete(id);
    const last = timerQueue[timerQueue.length - 1];
    timerQueue.length--;
    if (last !== timer) placeTimer(last, timer.place);
  }
  const addTimer = (id, fn, args, delay, interval) =>
    setTimer(id, fn, args, time() + waitOf(delay), interval, timerLevel + 1);
  // A delay is a number of 32 bits: `Infinity` is 0, and so is what does not fit and turns negative.
  G.setTimeout = function (fn, ms, ...args) {
    ms |= 0;
    const id = nextTimer++;
    if (typeof fn !== "function" && (fn = timerCode(fn, "Window setTimeout")) === undefined) return id;
    return addTimer(id, fn, args, Math.max(0, ms), null);
  };
  G.setInterval = function (fn, ms, ...args) {
    ms |= 0;
    const id = nextTimer++;
    if (typeof fn !== "function" && (fn = timerCode(fn, "Window setInterval")) === undefined) return id;
    const delay = Math.max(1, ms);
    return addTimer(id, fn, args, delay, delay);
  };
  // Runs `fn` as a task of the browser, which is no timer of the page: it neither waits longer in
  // a chain nor makes one.
  function later(fn, ms) {
    return setTimer(nextTimer++, fn, [], time() + ms, null, 0);
  }
  G.clearTimeout = G.clearInterval = function (id) { clearTimer(id); };
  G.requestAnimationFrame = function (fn) { const id = nextFrame++; frames.push({ id, fn }); return id; };
  G.cancelAnimationFrame = function (id) { frames = frames.filter((f) => f.id !== id); };
  // ---------- what waits until there is nothing else to do ----------
  const IDLE_MS = 50;
  let idle = [], nextIdle = 1, lastIdle = -FRAME_MS;
  class IdleDeadline {
    constructor(until, didTimeout) { Object.defineProperty(this, "_until", { value: until }); this.didTimeout = didTimeout; }
    timeRemaining() { return Math.max(0, this._until - time()); }
  }
  G.IdleDeadline = IdleDeadline;
  G.requestIdleCallback = function requestIdleCallback(fn, options) {
    if (typeof fn !== "function") throw new TypeError("Failed to execute 'requestIdleCallback' on 'Window': parameter 1 is not of type 'Function'.");
    const timeout = options && Number(options.timeout);
    const id = nextIdle++;
    idle.push({ id, fn, due: timeout > 0 ? time() + timeout : Infinity });
    return id;
  };
  G.cancelIdleCallback = function cancelIdleCallback(id) { idle = idle.filter((entry) => entry.id !== id); };
  // When to look at them next: not before the document is there, and then as often as it draws.
  const idleWake = () => Math.min(readyState === "loading" ? Infinity : Math.max(now, lastIdle + FRAME_MS), ...idle.map((entry) => entry.due));
  function runIdle() {
    if (!idle.length || idleWake() > now) return;
    const isBusy = readyState === "loading" || (frames.length > 0 && !pageHidden) || (timerQueue.length > 0 && timerQueue[0].at <= time());
    const until = Math.min(time() + IDLE_MS, timerQueue.length > 0 ? timerQueue[0].at : Infinity);
    const all = idle;
    idle = [];
    if (!isBusy) lastIdle = now;
    for (let i = 0; i < all.length; i++) {
      const late = all[i].due <= time();
      if (!late && (isBusy || (i > 0 && time() >= until))) { idle.push(all[i]); continue; }
      try { callback(all[i].fn, G, [new IdleDeadline(late ? time() : until, late)]); } catch (e) { reportError(e); }
    }
  }
  G.queueMicrotask = function queueMicrotask(fn) {
    if (typeof fn !== "function") throw new TypeError("Failed to execute 'queueMicrotask': parameter 1 is not of type 'Function'.");
    // An exception in the callback is reported, as for any callback the event loop runs.
    H.queueMicrotask(function microtask() { try { fn(); } catch (e) { reportError(e); } });
  };
  G.reportError = function (e) {
    if (arguments.length === 0) throw new TypeError("Failed to execute 'reportError' on 'Window': 1 argument required, but only 0 present.");
    reportError(e);
  };

  // Wall-clock time follows document time, so animations timed with
  // Date.now() advance with ticks like those timed with performance.now().
  // ---------- performance (High Resolution Time, Performance Timeline, User Timing) ----------
  // Document time is the time origin's clock: the navigation starts at 0, and the fetch of
  // the document itself is not measured (its timing fields equal the time origin).
  // The time origin is the document's: taken when it attaches.
  const nativeDateNow = Date.now;
  let timeOrigin = 0;
  Date.now = () => Math.floor(timeOrigin + time());
  const ENTRY_TYPES = Object.freeze(["mark", "measure", "navigation", "paint", "resource"]);
  const timeline = []; // buffered entries in insertion order
  const MAX_RESOURCE_ENTRIES = 250;
  let resourceCount = 0;
  const milestones = { domInteractive: 0, domContentLoadedEventStart: 0, domContentLoadedEventEnd: 0, domComplete: 0, loadEventStart: 0, loadEventEnd: 0 };
  class PerformanceEntry {
    get [Symbol.toStringTag]() { return "PerformanceEntry"; }
    toJSON() { const o = {}; for (const k in this) if (typeof this[k] !== "function" && k[0] !== "_") o[k] = this[k]; o.name = this.name; o.entryType = this.entryType; o.startTime = this.startTime; o.duration = this.duration; return o; }
  }
  function entry(cls, fields) { return Object.assign(Object.create(cls.prototype), fields); }
  class PerformanceMark extends PerformanceEntry {
    constructor(name, options) {
      super();
      if (arguments.length === 0) throw new TypeError("Failed to construct 'PerformanceMark': 1 argument required, but only 0 present.");
      options = options || {};
      const startTime = options.startTime === undefined ? G.performance.now() : Number(options.startTime);
      if (!(startTime >= 0)) throw new TypeError("Failed to construct 'PerformanceMark': '" + options.startTime + "' cannot have a negative start time.");
      Object.assign(this, { name: String(name), entryType: "mark", startTime, duration: 0, detail: options.detail === undefined ? null : G.structuredClone(options.detail) });
    }
  }
  class PerformanceMeasure extends PerformanceEntry {}
  class PerformanceResourceTiming extends PerformanceEntry {}
  class PerformanceNavigationTiming extends PerformanceResourceTiming {
    get domInteractive() { return milestones.domInteractive; }
    get domContentLoadedEventStart() { return milestones.domContentLoadedEventStart; }
    get domContentLoadedEventEnd() { return milestones.domContentLoadedEventEnd; }
    get domComplete() { return milestones.domComplete; }
    get loadEventStart() { return milestones.loadEventStart; }
    get loadEventEnd() { return milestones.loadEventEnd; }
    get duration() { return milestones.loadEventEnd; }
    set duration(v) {}
  }
  class PerformancePaintTiming extends PerformanceEntry {}
  const resourceFields = (name, initiatorType, startTime, end, size) => ({
    name, entryType: "resource", startTime, duration: end - startTime, initiatorType, nextHopProtocol: "",
    workerStart: 0, redirectStart: 0, redirectEnd: 0, fetchStart: startTime, domainLookupStart: startTime,
    domainLookupEnd: startTime, connectStart: startTime, connectEnd: startTime, secureConnectionStart: 0,
    requestStart: startTime, responseStart: end, responseEnd: end, transferSize: size, encodedBodySize: size,
    decodedBodySize: size, responseStatus: 200, renderBlockingStatus: "non-blocking", serverTiming: [],
  });
  // The document's navigation entry, the timeline's first (made when it attaches).
  const navigationEntry = () => entry(PerformanceNavigationTiming, Object.assign(resourceFields(H.resolve(""), "navigation", 0, 0, 0), {
    entryType: "navigation", type: "navigate", redirectCount: 0, unloadEventStart: 0, unloadEventEnd: 0, activationStart: 0,
  }));
  function addEntry(e) {
    timeline.push(e);
    queuePerformanceEntry(e);
  }
  function recordResource(url, initiatorType, startTime, size) {
    if (resourceCount >= MAX_RESOURCE_ENTRIES) return;
    resourceCount++;
    addEntry(entry(PerformanceResourceTiming, resourceFields(String(url), initiatorType, startTime, time(), size)));
  }
  let painted = false;
  function recordPaint() {
    if (painted) return;
    painted = true;
    addEntry(entry(PerformancePaintTiming, { name: "first-paint", entryType: "paint", startTime: time(), duration: 0 }));
    addEntry(entry(PerformancePaintTiming, { name: "first-contentful-paint", entryType: "paint", startTime: time(), duration: 0 }));
  }
  const byStartTime = (list) => list.slice().sort((a, b) => a.startTime - b.startTime);
  function markTime(name, what) {
    if (typeof name === "number") return name;
    if (name === undefined) return undefined;
    name = String(name);
    const marks = timeline.filter((e) => e.entryType === "mark" && e.name === name);
    if (marks.length) return marks[marks.length - 1].startTime;
    if (name in PERFORMANCE_TIMING_FIELDS) {
      const t = G.performance.timing[name];
      if (name !== "navigationStart" && t === 0) throw new DOMException("Failed to execute 'measure' on 'Performance': '" + name + "' is empty: either the event hasn't happened yet, or it would provide cross-origin timing information.", "InvalidAccessError");
      return t === 0 ? 0 : t - timeOrigin;
    }
    throw new DOMException("Failed to execute '" + what + "' on 'Performance': The mark '" + name + "' does not exist.", "SyntaxError");
  }
  // Legacy Navigation Timing (`performance.timing`): epoch milliseconds, 0 until it happens.
  const PERFORMANCE_TIMING_FIELDS = {
    navigationStart: 0, unloadEventStart: -1, unloadEventEnd: -1, redirectStart: -1, redirectEnd: -1, fetchStart: 0,
    domainLookupStart: 0, domainLookupEnd: 0, connectStart: 0, connectEnd: 0, secureConnectionStart: -1, requestStart: 0,
    responseStart: 0, responseEnd: 0, domLoading: 0, domInteractive: "domInteractive",
    domContentLoadedEventStart: "domContentLoadedEventStart", domContentLoadedEventEnd: "domContentLoadedEventEnd",
    domComplete: "domComplete", loadEventStart: "loadEventStart", loadEventEnd: "loadEventEnd",
  };
  class PerformanceTiming {
    toJSON() { const o = {}; for (const k in PERFORMANCE_TIMING_FIELDS) o[k] = this[k]; return o; }
  }
  // The legacy timing accessors, defined on first use of `performance.timing`.
  let timingDefined = false;
  function timingFields() {
    if (timingDefined) return;
    timingDefined = true;
    for (const k of Object.keys(PERFORMANCE_TIMING_FIELDS)) defineTimingField(k, PERFORMANCE_TIMING_FIELDS[k]);
  }
  function defineTimingField(k, source) {
    Object.defineProperty(PerformanceTiming.prototype, k, {
      get() {
        if (source === -1) return 0;
        if (source === 0) return timeOrigin;
        const t = milestones[source];
        return t === 0 && !milestoneSet[source] ? 0 : Math.round(timeOrigin + t);
      },
      enumerable: true, configurable: true,
    });
  }
  const milestoneSet = {};
  function milestone(name) { milestones[name] = time(); milestoneSet[name] = true; }
  const PERFORMANCE_TIMING = new PerformanceTiming();
  class PerformanceNavigation { get type() { return 0; } get redirectCount() { return 0; } toJSON() { return { type: 0, redirectCount: 0 }; } }
  PerformanceNavigation.TYPE_NAVIGATE = 0; PerformanceNavigation.TYPE_RELOAD = 1; PerformanceNavigation.TYPE_BACK_FORWARD = 2; PerformanceNavigation.TYPE_RESERVED = 255;
  const PERFORMANCE_NAVIGATION = new PerformanceNavigation();
  class Performance extends EventTarget {
    now() { return time(); }
    get timeOrigin() { return timeOrigin; }
    get timing() { timingFields(); return PERFORMANCE_TIMING; }
    get navigation() { return PERFORMANCE_NAVIGATION; }
    get eventCounts() { return new Map(); }
    get interactionCount() { return 0; }
    getEntries() { return byStartTime(timeline); }
    getEntriesByType(type) { type = String(type); return byStartTime(timeline.filter((e) => e.entryType === type)); }
    getEntriesByName(name, type) { name = String(name); return byStartTime(timeline.filter((e) => e.name === name && (type === undefined || e.entryType === String(type)))); }
    mark(name, options) { const m = new PerformanceMark(name, options); addEntry(m); return m; }
    measure(name, startOrOptions, endMark) {
      name = String(name);
      let start, end, detail = null, duration;
      if (startOrOptions && typeof startOrOptions === "object") {
        const o = startOrOptions;
        if (endMark !== undefined) throw new TypeError("Failed to execute 'measure' on 'Performance': If a non-empty PerformanceMeasureOptions object was passed, |end_mark| must not be passed.");
        if (o.start === undefined && o.end === undefined && o.duration === undefined && o.detail === undefined) { /* empty: as if omitted */ }
        else if (o.start === undefined && o.end === undefined) throw new TypeError("Failed to execute 'measure' on 'Performance': If a non-empty PerformanceMeasureOptions object was passed, at least one of its 'start' or 'end' properties must be present.");
        if (o.start !== undefined && o.end !== undefined && o.duration !== undefined) throw new TypeError("Failed to execute 'measure' on 'Performance': If a non-empty PerformanceMeasureOptions object was passed, it must not have all of its 'start', 'duration', and 'end' properties defined");
        start = markTime(o.start, "measure"); end = markTime(o.end, "measure");
        duration = o.duration === undefined ? undefined : Number(o.duration);
        detail = o.detail === undefined ? null : G.structuredClone(o.detail);
      } else {
        start = markTime(startOrOptions, "measure");
        end = markTime(endMark, "measure");
      }
      if (end === undefined) end = start !== undefined && duration !== undefined ? start + duration : time();
      if (start === undefined) start = duration !== undefined ? end - duration : 0;
      const m = entry(PerformanceMeasure, { name, entryType: "measure", startTime: start, duration: end - start, detail });
      addEntry(m);
      return m;
    }
    clearMarks(name) { removeEntries("mark", name); }
    clearMeasures(name) { removeEntries("measure", name); }
    clearResourceTimings() { removeEntries("resource"); resourceCount = 0; }
    setResourceTimingBufferSize() {}
    toJSON() { timingFields(); return { timeOrigin, timing: PERFORMANCE_TIMING.toJSON(), navigation: PERFORMANCE_NAVIGATION.toJSON() }; }
    get [Symbol.toStringTag]() { return "Performance"; }
  }
  function removeEntries(type, name) {
    for (let i = timeline.length - 1; i >= 0; i--) {
      const e = timeline[i];
      if (e.entryType === type && (name === undefined || e.name === String(name))) timeline.splice(i, 1);
    }
  }
  G.performance = new Performance();

  // PerformanceObserver: entries are delivered in a task after they are queued.
  const performanceObservers = [];
  let performanceDeliveryQueued = false;
  function queuePerformanceEntry(e) {
    let any = false;
    for (const obs of performanceObservers) {
      if (!obs._types.has(e.entryType)) continue;
      obs._buffer.push(e);
      any = true;
    }
    if (any) queuePerformanceDelivery();
  }
  function queuePerformanceDelivery() {
    if (performanceDeliveryQueued) return;
    performanceDeliveryQueued = true;
    later(() => {
      performanceDeliveryQueued = false;
      for (const obs of performanceObservers.slice()) {
        if (!obs._buffer.length) continue;
        const list = new PerformanceObserverEntryList(obs._buffer.splice(0));
        const dropped = obs._dropped;
        obs._dropped = undefined;
        try { callback(obs._cb, obs, [list, obs, dropped === undefined ? {} : { droppedEntriesCount: dropped }]); } catch (err) { reportError(err); }
      }
    }, 0);
  }
  class PerformanceObserverEntryList {
    constructor(list) { this._list = byStartTime(list); }
    getEntries() { return this._list.slice(); }
    getEntriesByType(type) { return this._list.filter((e) => e.entryType === String(type)); }
    getEntriesByName(name, type) { return this._list.filter((e) => e.name === String(name) && (type === undefined || e.entryType === String(type))); }
  }
  class PerformanceObserver {
    constructor(cb) {
      if (typeof cb !== "function") throw new TypeError("Failed to construct 'PerformanceObserver': The callback provided as parameter 1 is not a function.");
      this._cb = cb; this._types = new Set(); this._buffer = []; this._mode = null;
    }
    static get supportedEntryTypes() { return ENTRY_TYPES; }
    observe(options) {
      options = options || {};
      const list = options.entryTypes !== undefined;
      if (list && options.type !== undefined) throw new TypeError("Failed to execute 'observe' on 'PerformanceObserver': An observe() call must not include both entryTypes and type arguments.");
      if (!list && options.type === undefined) throw new TypeError("Failed to execute 'observe' on 'PerformanceObserver': An observe() call must include either entryTypes or type arguments.");
      const mode = list ? "multiple" : "single";
      if (this._mode && this._mode !== mode) throw new DOMException("Failed to execute 'observe' on 'PerformanceObserver': This observer has performed observe({" + (this._mode === "multiple" ? "entryTypes" : "type") + "}) and therefore can no longer perform observe({" + (list ? "entryTypes" : "type") + "}).", "InvalidModificationError");
      this._mode = mode;
      if (list) {
        const types = Array.from(options.entryTypes, String).filter((t) => ENTRY_TYPES.includes(t));
        if (!types.length) return;
        this._types = new Set(types);
      } else {
        const type = String(options.type);
        if (!ENTRY_TYPES.includes(type)) return;
        this._types.add(type);
        if (options.buffered) {
          for (const e of timeline) if (e.entryType === type) this._buffer.push(e);
          if (this._buffer.length) queuePerformanceDelivery();
        }
      }
      if (!performanceObservers.includes(this)) performanceObservers.push(this);
    }
    disconnect() {
      const i = performanceObservers.indexOf(this);
      if (i >= 0) performanceObservers.splice(i, 1);
      this._buffer = []; this._types = new Set(); this._mode = null;
    }
    takeRecords() { return this._buffer.splice(0); }
  }

  // Runs the animation frames that wait; whether there were any.
  function runFrames() {
    // A hidden page's wait until it shows again.
    if (pageHidden || !frames.length) return false;
    // (All of one frame get the same time.)
    const at = lastFrame = now;
    const due = frames;
    frames = [];
    for (const f of due) {
      try { callback(f.fn, G, [at]); } catch (e) { reportError(e); }
    }
    return true;
  }
  function runTimers(limit) {
    // Timers that are due run in due order, until `limit`; intervals re-arm.
    for (let guard = 0; guard < 10000; guard++) {
      const t = timerQueue[0];
      if (t === undefined || t.at > time() || now > limit) return;
      if (t.interval) {
        t.at = Math.max(t.at + (t.level > 5 ? Math.max(4, t.interval) : t.interval), now);
        placeTimer(t, 0);
      } else clearTimer(t.id);
      timerLevel = t.level;
      try {
        if (typeof t.fn === "function") callback(t.fn, G, t.args);
        else callback(() => internalEval(String(t.fn)), G, []);
      } catch (e) {
        reportError(e);
      }
      timerLevel = 0;
      // An interval is set again after its callback: what that set for the same time runs first.
      if (t.interval && timers.get(t.id) === t) {
        t.level++;
        t.seq = timerOrder++;
        placeTimer(t, t.place);
      }
    }
  }

  const listenersWindow = EventTargetMethods;
  G.addEventListener = function (t, f, o) { return listenersWindow.addEventListener.call(G, t, f, o); };
  G.removeEventListener = function (t, f, o) { return listenersWindow.removeEventListener.call(G, t, f, o); };
  G.dispatchEvent = function (ev) { return listenersWindow.dispatchEvent.call(G, ev); };

  // ---------- location and session history ----------
  // The document's entries of the session history. Cross-document
  // navigations (and traversal past this document's entries) belong to the
  // host; same-document ones (fragments, pushState) happen here and are
  // reported to the host as URL changes.
  // The document's URL and first entry are set when it attaches.
  let locationHref = "";
  // The document base URL: the document URL, except in a `srcdoc` / `about:blank` frame,
  // whose base is its parent's.
  let inheritedBase = null;
  const baseHref = () => inheritedBase === null ? locationHref : inheritedBase;
  const entries = [];
  let entryIndex = 0;
  // How many entries of other documents come before and after them, and whether the host said so
  // yet.
  let entriesBefore = 0, entriesAfter = 0;
  let isPlaced = false;
  // States longer than this are not kept for when the document is gone.
  const MAX_SAVED_STATE = 1 << 20;
  // An entry for `url` after the current one, or in its place. (It scrolls as the current one.)
  function setEntry(url, state, replace) {
    const entry = { url, state, isManual: entries[entryIndex].isManual };
    if (replace) { entries[entryIndex] = entry; return; }
    entries.splice(entryIndex + 1);
    entries.push(entry);
    entryIndex++;
    entriesAfter = 0;
  }
  // The state of an entry. (One that was kept is read when it is asked for.)
  function entryState(entry) {
    if (entry.saved) {
      try { entry.state = W().deserializeMessage(entry.saved); } catch (e) { entry.state = null; }
      entry.saved = "";
    }
    return entry.state;
  }
  function savedState(index) {
    const entry = entries[index];
    if (!entry) return "";
    let text = entry.saved || "";
    if (!text && entry.state !== null) {
      try { text = W().serializeMessage(entry.state); } catch (e) { /* (It stays with the document.) */ }
      if (text.length > MAX_SAVED_STATE) text = "";
    }
    return (entry.isManual ? "m" : "a") + text;
  }
  const URL_PUSH = 0, URL_REPLACE = 1, URL_TRAVERSE = 2;

  function withoutFragment(href) { const i = href.indexOf("#"); return i < 0 ? href : href.slice(0, i); }
  function isFragmentNavigation(href) {
    return href.indexOf("#") >= 0 && withoutFragment(href) === withoutFragment(locationHref);
  }
  function setLocation(href, change) {
    locationHref = href;
    H.setDocumentUrl(href, change, entryIndex);
  }
  function queueHashChange(oldURL, newURL) {
    later(() => fire(G, new HashChangeEvent("hashchange", { oldURL, newURL })), 0);
  }
  function navigateFragment(href, replace) {
    const old = locationHref;
    setEntry(href, null, replace);
    setLocation(href, replace ? URL_REPLACE : URL_PUSH);
    const id = decodeURIComponent(href.slice(href.indexOf("#") + 1));
    if (id) { const target = G.document.getElementById(id); if (target) target.scrollIntoView(); }
    if (old !== href) queueHashChange(old, href);
  }
  function navigate(href, replace) {
    let url;
    try { url = new URL(String(href), baseHref()).href; } catch (e) {
      throw new DOMException("Failed to navigate: '" + href + "' is not a valid URL.", "SyntaxError");
    }
    if (isFragmentNavigation(url)) navigateFragment(url, replace);
    // (A page that goes on to another before it is there is not one to come back to.)
    else H.navigate(url, replace || readyState !== "complete");
  }
  function traverse(delta) {
    const target = entryIndex + delta;
    if (delta === 0) return;
    // (The entries before and after the document's are the host's.)
    if (target < 0 || target >= entries.length) { H.traverse(delta); return; }
    const old = locationHref;
    entryIndex = target;
    const entry = entries[target];
    setLocation(entry.url, URL_TRAVERSE);
    fire(G, new PopStateEvent("popstate", { state: entryState(entry) }));
    if (withoutFragment(old) === withoutFragment(entry.url) && old !== entry.url) queueHashChange(old, entry.url);
  }

  // The parsed location, kept until it changes (pages read its parts often).
  let locationUrl = null;
  let locationUrlHref = null;
  function urlPart(part) {
    if (locationUrlHref !== locationHref) {
      locationUrl = new URL(locationHref);
      locationUrlHref = locationHref;
    }
    return locationUrl[part];
  }
  function setPart(part, value) { const u = new URL(locationHref); u[part] = value; navigate(u.href, false); }
  const location = {
    get href() { return locationHref; },
    set href(v) { navigate(v, false); },
    get protocol() { return urlPart("protocol"); }, set protocol(v) { setPart("protocol", v); },
    get host() { return urlPart("host"); }, set host(v) { setPart("host", v); },
    get hostname() { return urlPart("hostname"); }, set hostname(v) { setPart("hostname", v); },
    get port() { return urlPart("port"); }, set port(v) { setPart("port", v); },
    get pathname() { return urlPart("pathname"); }, set pathname(v) { setPart("pathname", v); },
    get search() { return urlPart("search"); }, set search(v) { setPart("search", v); },
    get hash() { return urlPart("hash"); },
    set hash(v) {
      const u = new URL(locationHref);
      v = String(v);
      u.hash = v.startsWith("#") ? v.slice(1) : v;
      navigate(u.href.indexOf("#") < 0 ? u.href + "#" : u.href, false);
    },
    get origin() { const o = urlPart("origin"); return o === "null" ? H.frameOrigin() : o; },
    get ancestorOrigins() { return []; },
    assign(v) { navigate(v, false); },
    replace(v) { navigate(v, true); },
    reload() { H.navigate(locationHref, true); },
    toString() { return locationHref; },
    valueOf() { return this; },
  };
  Object.setPrototypeOf(location, kinds.Location);
  Object.defineProperty(G, "location", { get: () => location, set: (v) => navigate(v, false), configurable: false });

  const history = {
    get length() { return entriesBefore + entries.length + entriesAfter; },
    get state() { return entryState(entries[entryIndex]); },
    get scrollRestoration() { return entries[entryIndex].isManual ? "manual" : "auto"; },
    set scrollRestoration(v) {
      v = String(v);
      const entry = entries[entryIndex];
      if ((v !== "manual" && v !== "auto") || entry.isManual === (v === "manual")) return;
      entry.isManual = v === "manual";
      setLocation(locationHref, URL_REPLACE); // (The host keeps it with the entry.)
    },
    pushState(state, unused, url) { changeHistory(state, url, false); },
    replaceState(state, unused, url) { changeHistory(state, url, true); },
    back() { this.go(-1); },
    forward() { this.go(1); },
    go(delta) {
      delta = Math.trunc(Number(delta)) || 0;
      if (delta === 0) { H.navigate(locationHref, true); return; }
      // Traversal is a task: popstate fires after the calling script.
      later(() => traverse(delta), 0);
    },
  };
  function changeHistory(state, url, replace) {
    const serialized = state === undefined ? null : G.structuredClone(state);
    let href = locationHref;
    if (url !== undefined && url !== null) {
      let parsed;
      try { parsed = new URL(String(url), baseHref()); } catch (e) {
        throw new DOMException("Failed to execute '" + (replace ? "replaceState" : "pushState") + "' on 'History': '" + url + "' is not a valid URL.", "SyntaxError");
      }
      const current = new URL(locationHref);
      if (parsed.origin !== current.origin || (parsed.origin === "null" && withoutFragment(parsed.href).split("?")[0] !== withoutFragment(current.href).split("?")[0])) {
        throw new DOMException("Failed to execute '" + (replace ? "replaceState" : "pushState") + "' on 'History': a history state object with URL '" + parsed.href + "' cannot be created in a document with origin '" + current.origin + "'.", "SecurityError");
      }
      href = parsed.href;
    }
    setEntry(href, serialized, replace);
    setLocation(href, replace ? URL_REPLACE : URL_PUSH);
  }
  Object.setPrototypeOf(history, kinds.History);
  Object.defineProperty(G, "history", { get: () => history, configurable: true });
  G.navigator = {
    userAgent: "Mozilla/5.0 (BMUX; Terminal) bmux_html",
    appName: "Netscape", appVersion: "5.0", product: "Gecko", vendor: "", platform: "BMUX",
    language: "en-US", languages: ["en-US", "en"], onLine: true, cookieEnabled: false,
    hardwareConcurrency: 1, maxTouchPoints: 0, doNotTrack: "1", webdriver: false,
    userAgentData: { mobile: false, platform: "BMUX", brands: [] },
    clipboard: { writeText() { return Promise.reject(new DOMException("clipboard is unavailable", "NotAllowedError")); }, readText() { return Promise.reject(new DOMException("clipboard is unavailable", "NotAllowedError")); } },
    // Beacon: a keepalive POST queued through fetch (and so the page's network policy),
    // with credentials; true when queued. Bodies in flight are limited to 64 KiB.
    sendBeacon(url, data) {
      if (arguments.length === 0) throw new TypeError("Failed to execute 'sendBeacon' on 'Navigator': 1 argument required, but only 0 present.");
      let parsed;
      try { parsed = new URL(String(url), baseHref()); } catch (e) {
        throw new TypeError("Failed to execute 'sendBeacon' on 'Navigator': The URL argument is ill-formed or unsupported.");
      }
      if (parsed.protocol !== "http:" && parsed.protocol !== "https:") throw new TypeError("Failed to execute 'sendBeacon' on 'Navigator': Beacons are only supported over HTTP(S).");
      return network().sendBeacon(parsed.href, extractBody(data === undefined ? null : data));
    },
  };
  Object.setPrototypeOf(G.navigator, kinds.Navigator);
  Object.defineProperty(G, "innerWidth", { get: () => { if (H.frameClosed()) return 0; const v = viewport(); return v.cols * v.cw; } });
  Object.defineProperty(G, "innerHeight", { get: () => { if (H.frameClosed()) return 0; const v = viewport(); return v.rows * v.ch; } });
  Object.defineProperty(G, "outerWidth", { get: () => G.innerWidth });
  Object.defineProperty(G, "outerHeight", { get: () => G.innerHeight });
  Object.defineProperty(G, "screen", { get: () => ({ width: G.innerWidth, height: G.innerHeight, availWidth: G.innerWidth, availHeight: G.innerHeight, colorDepth: 24, pixelDepth: 24, orientation: { type: "landscape-primary", angle: 0, addEventListener() {} } }) });
  G.devicePixelRatio = 1;
  G.scrollX = G.pageXOffset = 0;
  for (const name of ["scrollY", "pageYOffset"]) Object.defineProperty(G, name, { configurable: true, enumerable: true, get: viewTop, set(v) { Object.defineProperty(G, name, { value: v, writable: true, enumerable: true, configurable: true }); } });
  G.scrollTo = G.scroll = function scrollTo(x, y) { scrollView(scrollTarget(x, y, 0, viewTop())[1]); };
  G.scrollBy = function scrollBy(x, y) { scrollView(viewTop() + scrollTarget(x, y, 0, 0)[1]); };
  G.focus = G.blur = function () {};
  G.print = function () {};
  G.stop = function () {};
  // A native, so it knows which realm (frame) called it: the message's source and origin.
  G.postMessage = H.postMessage;
  // Linked windows (cross-origin frames' restricted windows, other tabs' pages): compiled on
  // first use from windows.js, so pages that never reach one pay nothing.
  let windowsModule = null;
  const W = () => windowsModule || (windowsModule = H.module("windows")(G, H, { objectTag, isError, isStream, DOMException, Node, Blob, FormData }));
  Object.defineProperty(G, "opener", { configurable: true, get: () => windowsModule === null ? null : W().opener(), set(v) { if (v === null && windowsModule !== null) W().forgetOpener(); } });

  // `window.open(url, target, features)`: `_self` / `_parent` / `_top`, or a frame of this
  // page named `target`, navigate that context; anything else asks the host for a new
  // top-level context (a tab). The window of a new context lives in another page: without
  // `noopener` the result is a stand-in that reports it open.
  G.open = function (url, target, features) {
    if (H.frameClosed()) return null;
    url = url === undefined || url === null ? "" : String(url);
    target = target === undefined || target === null || String(target) === "" ? "_blank" : String(target);
    const flags = String(features === undefined ? "" : features).toLowerCase().split(/[\s,]+/).map((f) => f.split("=")[0]);
    const noopener = flags.includes("noopener") || flags.includes("noreferrer");
    const named = target.toLowerCase();
    const go = (w) => { if (url) w.location.href = url; return noopener ? null : w; };
    if (named === "_self") return go(G);
    if (named === "_parent") return go(G.parent);
    if (named === "_top") return go(G.top);
    if (named !== "_blank") {
      for (const frame of G.document.querySelectorAll("iframe")) {
        if (frame.getAttribute("name") === target) {
          const w = frame.contentWindow;
          if (url && w) w.location.href = new URL(url, baseHref()).href;
          return noopener ? null : frame.contentWindow;
        }
      }
    }
    if (noopener) { H.openWindow(url, target, true, 0); return null; }
    return W().openPageWindow(url, target);  };
  G.close = function () {};
  G.alert = function (msg) { H.log(1, "alert: " + String(msg)); };
  G.confirm = function (msg) { H.log(1, "confirm: " + String(msg)); return false; };
  G.prompt = function (msg) { H.log(1, "prompt: " + String(msg)); return null; };
  G.getSelection = function () { return { __proto__: kinds.Selection, rangeCount: 0, isCollapsed: true, type: "None", removeAllRanges() {}, addRange() {}, getRangeAt() { return G.document.createRange(); }, collapse() {}, toString() { return ""; } }; };
  G.window = G; G.self = G;
  Object.defineProperty(G, "parent", { configurable: true, get: () => H.parentWindow() });
  Object.defineProperty(G, "top", { configurable: true, get: () => H.topWindow() });
  Object.defineProperty(G, "frameElement", { configurable: true, get: () => H.frameElement() });
  Object.defineProperty(G, "closed", { configurable: true, get: () => H.frameClosed() });
  Object.defineProperty(G, "length", { configurable: true, get: () => H.frameCount() });
  // `frames[i]` (the window itself otherwise).
  const framesView = new Proxy(G, {
    get(target, key) {
      if (typeof key === "string" && /^(0|[1-9][0-9]*)$/.test(key)) return H.frameAt(Number(key));
      return Reflect.get(target, key, target);
    },
  });
  Object.defineProperty(G, "frames", { configurable: true, get: () => framesView });
  G.name = "";
  G.isSecureContext = true;
  G.origin = ""; // the document's, when it attaches

  function computedStyle(el, pseudo) {
    const id = el && el[ID];
    const read = (prop) => {
      if (id === undefined || H.kind(id) !== 1) return "";
      const v = H.computed(id, prop);
      // Used sizes: the host's resolved value, else the border box.
      if ((prop === "width" || prop === "height") && !pseudo && !(typeof v === "string" && v.endsWith("px"))) {
        const r = clientRect(el);
        if (r.width || r.height) return (prop === "width" ? r.width : r.height) + "px";
      }
      return v === undefined || v === null ? "" : v;
    };
    return new Proxy({}, {
      get(_, p) {
        if (p === "getPropertyValue") return (q) => read(String(q).toLowerCase());
        if (p === "getPropertyPriority") return () => "";
        if (p === "item") return () => "";
        if (p === "length") return 0;
        if (p === "cssText") return "";
        if (typeof p !== "string") return undefined;
        if (/^\d+$/.test(p)) return undefined;
        return read(kebab(p));
      },
      has() { return true; },
    });
  }
  G.getComputedStyle = computedStyle;

  function evalMedia(query) {
    const known = H.matchesMedia(String(query));
    if (known >= 0) return known === 1;
    const v = viewport();
    const width = v.cols * v.cw, height = v.rows * v.ch;
    const one = (q) => {
      q = q.trim().toLowerCase();
      if (!q || q === "all" || q === "screen") return true;
      if (q === "print" || q === "speech") return false;
      let not = false;
      if (q.startsWith("not ")) { not = true; q = q.slice(4); }
      const parts = q.split(/\s+and\s+/);
      let ok = true;
      for (let part of parts) {
        part = part.trim();
        if (part === "screen" || part === "all" || part === "only screen") continue;
        const m = /^\(\s*([a-z-]+)\s*(?::\s*([^)]+))?\)$/.exec(part);
        if (!m) { ok = false; continue; }
        const [, feature, raw] = m;
        const value = raw === undefined ? null : raw.trim();
        const px = (s) => { const n = parseFloat(s); return /em$/.test(s) ? n * 16 : n; };
        switch (feature) {
          case "prefers-color-scheme": ok = ok && value === (v.dark ? "dark" : "light"); break;
          case "prefers-reduced-motion": ok = ok && value === "no-preference"; break;
          case "prefers-contrast": ok = ok && value === "no-preference"; break;
          case "min-width": ok = ok && width >= px(value); break;
          case "max-width": ok = ok && width <= px(value); break;
          case "min-height": ok = ok && height >= px(value); break;
          case "max-height": ok = ok && height <= px(value); break;
          case "width": ok = ok && width === px(value); break;
          case "orientation": ok = ok && value === (width >= height ? "landscape" : "portrait"); break;
          case "hover": ok = ok && value === "hover"; break;
          case "pointer": ok = ok && value === "fine"; break;
          case "any-hover": ok = ok && value === "hover"; break;
          case "any-pointer": ok = ok && value === "fine"; break;
          case "color": ok = ok && true; break;
          case "min-resolution": case "max-resolution": case "resolution": ok = ok && (feature !== "min-resolution" || px(value) <= 1); break;
          case "-webkit-min-device-pixel-ratio": case "min-device-pixel-ratio": ok = ok && parseFloat(value) <= 1; break;
          default: ok = false;
        }
      }
      return not ? !ok : ok;
    };
    return String(query).split(",").some(one);
  }
  const mediaLists = [];
  class MediaQueryList extends EventTarget {}
  defineHandlers(MediaQueryList, "change");
  G.matchMedia = function (query) {
    const mql = new MediaQueryList();
    mql.media = String(query);
    mql._matches = evalMedia(query);
    Object.defineProperty(mql, "matches", { get() { return evalMedia(this.media); } });
    mql.addListener = (fn) => mql.addEventListener("change", fn);
    mql.removeListener = (fn) => mql.removeEventListener("change", fn);
    mediaLists.push(new WeakRef(mql));
    return mql;
  };
  function notifyMedia() {
    for (let i = mediaLists.length - 1; i >= 0; i--) {
      const mql = mediaLists[i].deref();
      if (!mql) { mediaLists.splice(i, 1); continue; }
      const m = evalMedia(mql.media);
      if (m !== mql._matches) {
        mql._matches = m;
        fire(mql, new (interfaces().MediaQueryListEvent)("change", { matches: m, media: mql.media }));
      }
    }
  }

  // ---------- observers of layout ----------
  const resizeObservers = new Set();
  class ResizeObserver {
    constructor(cb) { this._cb = cb; this._targets = new Map(); }
    observe(target) { this._targets.set(target, null); resizeObservers.add(this); }
    unobserve(target) { this._targets.delete(target); }
    disconnect() { this._targets.clear(); resizeObservers.delete(this); }
  }
  function deliverResizes() {
    for (const obs of Array.from(resizeObservers)) {
      const entries = [];
      for (const [target, last] of obs._targets) {
        if (!H.connected(target[ID])) continue;
        const r = clientRect(target);
        if (last && last.width === r.width && last.height === r.height) continue;
        obs._targets.set(target, { width: r.width, height: r.height });
        const size = [{ inlineSize: r.width, blockSize: r.height }];
        entries.push({ __proto__: kinds.ResizeObserverEntry, target, contentRect: new DOMRect(0, 0, r.width, r.height), borderBoxSize: size, contentBoxSize: size, devicePixelContentBoxSize: size });
      }
      if (entries.length) {
        try { obs._cb.call(obs, entries, obs); } catch (e) { reportError(e); }
      }
    }
  }
  // What is in view is looked at after each layout and scroll, in a task of its own.
  const intersectionObservers = new Set();
  let intersectionsDue = false;
  function scheduleIntersections() {
    if (intersectionsDue || !intersectionObservers.size) return;
    intersectionsDue = true;
    later(() => {
      intersectionsDue = false;
      for (const observer of Array.from(intersectionObservers)) observer._look();
    }, 0);
  }
  // `10px 5%`: for top, right, bottom and left, each a length and whether it is in percent.
  function rootMargins(value) {
    const sides = String(value === undefined ? "0px" : value).trim().split(/\s+/).map((side) => {
      const m = /^([+-]?(?:\d+\.?\d*|\.\d+))(px|%)$/i.exec(side) || (/^[+-]?0+$/.test(side) ? [side, "0", "px"] : null);
      if (!m) throw new DOMException("Failed to construct 'IntersectionObserver': rootMargin must be specified in pixels or percent.", "SyntaxError");
      return { size: Number(m[1]), percent: m[2] === "%" };
    });
    if (sides.length > 4) throw new DOMException("Failed to construct 'IntersectionObserver': Extra text found at the end of rootMargin.", "SyntaxError");
    const [top, right = top, bottom = top, left = right] = sides;
    return [top, right, bottom, left];
  }
  class IntersectionObserver {
    constructor(callback, options) {
      if (typeof callback !== "function") throw new TypeError("Failed to construct 'IntersectionObserver': parameter 1 is not of type 'Function'.");
      const o = options || {};
      this._cb = callback;
      this.root = o.root || null;
      this._margins = rootMargins(o.rootMargin);
      this.rootMargin = this._margins.map((side) => side.size + (side.percent ? "%" : "px")).join(" ");
      const thresholds = (o.threshold === undefined ? [0] : Array.isArray(o.threshold) ? o.threshold : [o.threshold]).map(Number);
      if (thresholds.some((t) => !(t >= 0 && t <= 1))) throw new RangeError("Failed to construct 'IntersectionObserver': Threshold values must be numbers between 0 and 1");
      this.thresholds = Object.freeze(thresholds.length ? thresholds.sort((a, b) => a - b) : [0]);
      // Each target with how many thresholds it was past when it was last told (-1: never).
      this._targets = new Map();
    }
    observe(target) {
      if (!(target instanceof Element)) throw new TypeError("Failed to execute 'observe' on 'IntersectionObserver': parameter 1 is not of type 'Element'.");
      if (this._targets.has(target)) return;
      this._targets.set(target, -1);
      intersectionObservers.add(this);
      scheduleIntersections();
    }
    unobserve(target) { this._targets.delete(target); if (!this._targets.size) intersectionObservers.delete(this); }
    disconnect() { this._targets.clear(); intersectionObservers.delete(this); }
    takeRecords() { return []; }
    _look() {
      const root = this.root instanceof Element ? this.root : null;
      const entries = [];
      for (const [target, last] of this._targets) {
        const entry = intersection(target, root, this._margins);
        const ratio = entry.intersectionRatio;
        let past = 0;
        if (entry.isIntersecting) while (past < this.thresholds.length && this.thresholds[past] <= ratio) past++;
        entry.isIntersecting = past > 0;
        if (past === last) continue;
        this._targets.set(target, past);
        entries.push(entry);
      }
      if (entries.length) {
        try { this._cb.call(this, entries, this); } catch (e) { reportError(e); }
      }
    }
  }
  // How much of `target` is in view, within `root` if that is given.
  function intersection(target, root, margins) {
    const entry = { __proto__: kinds.IntersectionObserverEntry, target, isIntersecting: false, intersectionRatio: 0, boundingClientRect: null, intersectionRect: null, rootBounds: null, time: time() };
    // The target's box, what its scroll containers show of it, and the root's box.
    const seen = target[ID] !== undefined && H.connected(target[ID]) ? H.seen(target[ID], root ? root[ID] : -1) : null;
    const nowhere = new DOMRect(0, 0, 0, 0);
    if (!seen) { entry.boundingClientRect = entry.intersectionRect = nowhere; return entry; }
    const [x, y, width, height] = seen;
    entry.boundingClientRect = new DOMRect(x, y - viewTop(), width, height);
    let [, , , , left, top, right, bottom] = seen;
    const clip = (x0, y0, x1, y1) => { left = Math.max(left, x0); top = Math.max(top, y0); right = Math.min(right, x1); bottom = Math.min(bottom, y1); };
    if (hasView || root) {
      const box = root ? seen.slice(8) : [0, viewTop(), G.innerWidth, viewBottom() - viewTop()];
      const side = (at, length) => margins[at].size * (margins[at].percent ? length / 100 : 1);
      const x0 = box[0] - side(3, box[2]), y0 = box[1] - side(0, box[3]);
      const x1 = box[0] + box[2] + side(1, box[2]), y1 = box[1] + box[3] + side(2, box[3]);
      entry.rootBounds = new DOMRect(x0, y0 - viewTop(), x1 - x0, y1 - y0);
      clip(x0, y0, x1, y1);
      // (The root may be out of view itself.)
      if (root && hasView) clip(0, viewTop(), G.innerWidth, viewBottom());
    }
    if (right < left || bottom < top) { entry.intersectionRect = nowhere; return entry; }
    entry.isIntersecting = true;
    entry.intersectionRect = new DOMRect(left, top - viewTop(), right - left, bottom - top);
    entry.intersectionRatio = width * height > 0 ? Math.min(1, (right - left) * (bottom - top) / (width * height)) : 1;
    return entry;
  }

  // ---------- streams ----------
  // What pages do with streams, transfers and bytes in pieces (streaming.js), and the Streams
  // Standard, which `bmux js` shares (bmux_web_scripts): each compiled on first use. The globals
  // of the standard are getters until then.
  let streamingModule = null;
  const streaming = () => streamingModule || (streamingModule = H.module("streaming")(H, {
    Promise: NativePromise, then: nativeThen, TextEncoder, TextDecoder, AbortController, AbortSignal,
    DOMException, clone, objectTag, decodeWhole, bodyBytes, network,
  }));
  const isStream = (v) => streamingModule !== null && streamingModule.isStream(v);
  function lazyGlobal(name, make) {
    const set = (value) => { Object.defineProperty(G, name, { value, writable: true, configurable: true }); };
    Object.defineProperty(G, name, { configurable: true, set, get() { const made = make(); set(made); return made; } });
  }
  for (const name of H.streams("classes")) lazyGlobal(name, () => streaming().classes()[name]);

  // ---------- data and text ----------
  // The structured clone of `value` into this realm. Built-in types are recognized by their
  // internal slots (class tags), so a value from another frame's realm clones too.
  const objectTag = (v) => Object.prototype.toString.call(v).slice(8, -1);
  // What the engine does not know of what it copies.
  const copyOwn = (v) => {
    if (v instanceof Node || (typeof v.nodeType === "number" && typeof v.cloneNode === "function") || v instanceof FormData || isStream(v)) throw refuseCopy();
    return v instanceof Blob ? cloneBlob(v) : v instanceof DOMException ? new DOMException(v.message, v.name) : undefined;
  };
  const refuseCopy = () => new DOMException("value could not be cloned", "DataCloneError");
  const cloneBlob = (v) => (v instanceof File ? Object.assign(makeBlob(File, v[BYTES], v.type), { _name: v.name, _lastModified: v.lastModified }) : makeBlob(Blob, v[BYTES], v.type));
  // (Not every engine copies.)
  const clone = (value) => (typeof value === "object" && value !== null && H.copy(value, copyOwn, refuseCopy)) || cloneWith(value, new Map());
  const isError = Error.isError || ((v) => v instanceof Error);
  function cloneWith(value, seen) {
    if (value === null || typeof value !== "object") {
      if (typeof value === "function" || typeof value === "symbol") throw refuseCopy();
      return value;
    }
    if (seen.has(value)) return seen.get(value);
    let out;
    const tag = objectTag(value);
    if (tag === "Date") out = new Date(Date.prototype.getTime.call(value));
    else if (tag === "RegExp") out = new RegExp(value.source, value.flags);
    else if (tag === "Map") { out = new Map(); seen.set(value, out); Map.prototype.forEach.call(value, (v, k) => out.set(cloneWith(k, seen), cloneWith(v, seen))); return out; }
    else if (tag === "Set") { out = new Set(); seen.set(value, out); Set.prototype.forEach.call(value, (v) => out.add(cloneWith(v, seen))); return out; }
    else if (ArrayBuffer.isView(value)) out = tag === "DataView" ? new DataView(cloneWith(value.buffer, seen), value.byteOffset, value.byteLength) : new G[tag](value);
    else if (tag === "ArrayBuffer") out = ArrayBuffer.prototype.slice.call(value, 0);
    else if (isError(value)) { const C = typeof G[value.name] === "function" && G[value.name].prototype instanceof Error ? G[value.name] : Error; out = new C(value.message); out.name = value.name; }
    else if (value instanceof Node || (typeof value.nodeType === "number" && typeof value.cloneNode === "function")) throw new DOMException("value could not be cloned", "DataCloneError");
    else if (value instanceof Blob) out = cloneBlob(value);
    else if (value instanceof FormData) throw new DOMException("FormData object could not be cloned", "DataCloneError");
    else if (isStream(value)) throw new DOMException(tag + " object could not be cloned", "DataCloneError");
    else if (Array.isArray(value)) { out = []; seen.set(value, out); for (let i = 0; i < value.length; i++) out[i] = cloneWith(value[i], seen); return out; }
    else { out = {}; seen.set(value, out); for (const k of Object.keys(value)) out[k] = cloneWith(value[k], seen); return out; }
    seen.set(value, out);
    return out;
  }
  const cloneAndTransfer = (v, options) => (options === undefined || options === null ? clone(v) : streaming().transfer(v, options));
  G.structuredClone = (v, options) => cloneAndTransfer(v, options);

  const B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  G.btoa = function (s) {
    s = String(s);
    let out = "";
    for (let i = 0; i < s.length; i += 3) {
      const a = s.charCodeAt(i), b = s.charCodeAt(i + 1), c = s.charCodeAt(i + 2);
      if (a > 255 || b > 255 || c > 255) throw new DOMException("string contains characters outside Latin1", "InvalidCharacterError");
      const n = (a << 16) | ((b || 0) << 8) | (c || 0);
      out += B64[(n >> 18) & 63] + B64[(n >> 12) & 63] + (i + 1 < s.length ? B64[(n >> 6) & 63] : "=") + (i + 2 < s.length ? B64[n & 63] : "=");
    }
    return out;
  };
  G.atob = function (s) {
    s = String(s).replace(/[\s=]/g, "");
    let out = "", bits = 0, acc = 0;
    for (const ch of s) {
      const v = B64.indexOf(ch);
      if (v < 0) throw new DOMException("invalid base64", "InvalidCharacterError");
      acc = (acc << 6) | v; bits += 6;
      if (bits >= 8) { bits -= 8; out += String.fromCharCode((acc >> bits) & 255); }
    }
    return out;
  };
  // UTF-8 per the Encoding Standard: lone surrogates encode as U+FFFD and
  // invalid sequences decode as U+FFFD (or throw when `fatal`).
  function utf8Encode(str) {
    const out = [];
    for (let i = 0; i < str.length; i++) {
      let c = str.charCodeAt(i);
      if (c >= 0xd800 && c <= 0xdbff && i + 1 < str.length) {
        const d = str.charCodeAt(i + 1);
        if (d >= 0xdc00 && d <= 0xdfff) { c = 0x10000 + ((c - 0xd800) << 10) + (d - 0xdc00); i++; }
        else c = 0xfffd;
      } else if (c >= 0xd800 && c <= 0xdfff) c = 0xfffd;
      if (c < 0x80) out.push(c);
      else if (c < 0x800) out.push(0xc0 | (c >> 6), 0x80 | (c & 63));
      else if (c < 0x10000) out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
      else out.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 63), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
    }
    return out;
  }
  function utf8Decode(bytes, fatal) {
    let out = "";
    const push = (cp) => { out += cp < 0x10000 ? String.fromCharCode(cp) : String.fromCharCode(0xd800 + ((cp - 0x10000) >> 10), 0xdc00 + ((cp - 0x10000) & 0x3ff)); };
    const bad = () => { if (fatal) throw new TypeError("The encoded data was not valid for encoding utf-8"); push(0xfffd); };
    let i = 0;
    const n = bytes.length;
    while (i < n) {
      const b = bytes[i];
      if (b < 0x80) { out += String.fromCharCode(b); i++; continue; }
      let need, cp, lower = 0x80, upper = 0xbf;
      if (b >= 0xc2 && b <= 0xdf) { need = 1; cp = b & 0x1f; }
      else if (b >= 0xe0 && b <= 0xef) { need = 2; cp = b & 0xf; if (b === 0xe0) lower = 0xa0; if (b === 0xed) upper = 0x9f; }
      else if (b >= 0xf0 && b <= 0xf4) { need = 3; cp = b & 0x7; if (b === 0xf0) lower = 0x90; if (b === 0xf4) upper = 0x8f; }
      else { bad(); i++; continue; }
      let j = 1;
      for (; j <= need; j++) {
        const c = bytes[i + j];
        if (c === undefined || c < lower || c > upper) break;
        lower = 0x80; upper = 0xbf;
        cp = (cp << 6) | (c & 0x3f);
      }
      if (j <= need) { bad(); i += j; continue; }
      push(cp);
      i += need + 1;
    }
    return out;
  }
  function bytesOf(input) {
    if (input === undefined || input === null) return new Uint8Array(0);
    const isView = ArrayBuffer.isView(input);
    if ((isView ? input.buffer : input).detached) return new Uint8Array(0);
    if (input instanceof ArrayBuffer) return new Uint8Array(input);
    if (isView) return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
    throw new TypeError("The provided value is not of type '(ArrayBuffer or ArrayBufferView)'");
  }
  // The label table, made on first use.
  let encodingLabels = null;
  const encodingLabelTable = () => encodingLabels || (encodingLabels = {
    "utf-8": ["unicode-1-1-utf-8", "unicode11utf8", "unicode20utf8", "utf-8", "utf8", "x-unicode20utf8"],
    "utf-16le": ["csunicode", "iso-10646-ucs-2", "ucs-2", "unicode", "unicodefeff", "utf-16", "utf-16le"],
    "utf-16be": ["unicodefffe", "utf-16be"],
    "windows-1252": ["ansi_x3.4-1968", "ascii", "cp1252", "cp819", "csisolatin1", "ibm819", "iso-8859-1", "iso-ir-100", "iso8859-1", "iso88591", "iso_8859-1", "iso_8859-1:1987", "l1", "latin1", "us-ascii", "windows-1252", "x-cp1252"],
  });
  const W1252 = [0x20ac, 0x81, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160, 0x2039, 0x152, 0x8d, 0x17d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014, 0x2dc, 0x2122, 0x161, 0x203a, 0x153, 0x9d, 0x17e, 0x178];
  function encodingFor(label) {
    const l = String(label).trim().toLowerCase();
    const labels = encodingLabelTable();
    for (const name in labels) if (labels[name].includes(l)) return name;
    return null;
  }
  class TextEncoder {
    get encoding() { return "utf-8"; }
    encode(s) { return new Uint8Array(utf8Encode(String(s === undefined ? "" : s))); }
    encodeInto(s, dest) {
      s = String(s);
      let read = 0, written = 0;
      for (let i = 0; i < s.length; i++) {
        const c = s.charCodeAt(i);
        const pair = c >= 0xd800 && c <= 0xdbff && i + 1 < s.length && s.charCodeAt(i + 1) >= 0xdc00 && s.charCodeAt(i + 1) <= 0xdfff;
        const bytes = utf8Encode(pair ? s.slice(i, i + 2) : s[i]);
        if (written + bytes.length > dest.length) break;
        for (const b of bytes) dest[written++] = b;
        read += pair ? 2 : 1;
        if (pair) i++;
      }
      return { read, written };
    }
  }
  // The text of `bytes`, with nothing before or after them.
  function decodeWhole(decoder, bytes, ignoreBOM) {
    if (decoder._encoding === "utf-8") {
      if (!ignoreBOM && bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf) bytes = bytes.subarray(3);
      // (The native one would remove a mark.)
      return decoder._fatal || bytes[0] === 0xef ? utf8Decode(bytes, decoder._fatal) : H.utf8Decode(bytes);
    }
    if (decoder._encoding === "windows-1252") {
      let out = "";
      for (const b of bytes) out += String.fromCharCode(b >= 0x80 && b < 0xa0 ? W1252[b - 0x80] : b);
      return out;
    }
    const le = decoder._encoding === "utf-16le";
    let start = 0;
    if (!ignoreBOM && bytes.length >= 2 && ((le && bytes[0] === 0xff && bytes[1] === 0xfe) || (!le && bytes[0] === 0xfe && bytes[1] === 0xff))) start = 2;
    let out = "";
    for (let i = start; i + 1 < bytes.length; i += 2) out += String.fromCharCode(le ? bytes[i] | (bytes[i + 1] << 8) : (bytes[i] << 8) | bytes[i + 1]);
    if ((bytes.length - start) % 2) {
      if (decoder._fatal) throw new TypeError("The encoded data was not valid for encoding " + decoder._encoding);
      out += "�";
    }
    if (out.isWellFormed()) return out;
    if (decoder._fatal) throw new TypeError("The encoded data was not valid for encoding " + decoder._encoding);
    return out.toWellFormed();
  }
  class TextDecoder {
    constructor(label, options) {
      const encoding = encodingFor(label === undefined ? "utf-8" : label);
      if (!encoding) throw new RangeError("Failed to construct 'TextDecoder': The encoding label provided ('" + label + "') is invalid.");
      this._encoding = encoding;
      this._fatal = !!(options && options.fatal);
      this._ignoreBOM = !!(options && options.ignoreBOM);
      this._started = null; // of a text in pieces: see streaming.js
    }
    get encoding() { return this._encoding; }
    get fatal() { return this._fatal; }
    get ignoreBOM() { return this._ignoreBOM; }
    decode(input, options) {
      const bytes = bytesOf(input);
      const more = !!(options && options.stream);
      return more || this._started !== null ? streaming().decode(this, bytes, more) : decodeWhole(this, bytes, this._ignoreBOM);
    }
  }

  // ---------- message channels ----------
  class MessagePort extends EventTarget {
    constructor() { super(); this._other = null; this._closed = false; }
    postMessage(message, options) {
      const other = this._other;
      if (!other || this._closed) return;
      const data = cloneAndTransfer(message, Array.isArray(options) ? { transfer: options } : options);
      later(() => { if (!other._closed) fire(other, new MessageEvent("message", { data })); }, 0);
    }
    start() {}
    close() { this._closed = true; }
  }
  defineHandlers(MessagePort, "message messageerror");
  class MessageChannel {
    constructor() {
      this.port1 = new MessagePort();
      this.port2 = new MessagePort();
      this.port1._other = this.port2;
      this.port2._other = this.port1;
    }
  }

  // URL parsing, setters and application/x-www-form-urlencoded are native
  // (switchy_url, the WHATWG URL Standard).
  const pairsOf = (flat) => { const out = []; for (let i = 0; i + 1 < flat.length; i += 2) out.push([flat[i], flat[i + 1]]); return out; };
  const usv = (v) => String(v);
  class URLSearchParams {
    constructor(init) {
      this._list = [];
      this._url = null;
      if (init === undefined || init === null) return;
      if (init instanceof URLSearchParams) {
        this._list = init._list.map((e) => [e[0], e[1]]);
      } else if (typeof init === "object" || typeof init === "function") {
        if (typeof init[Symbol.iterator] === "function") {
          for (const pair of init) {
            const p = Array.from(pair);
            if (p.length !== 2) throw new TypeError("Failed to construct 'URLSearchParams': each pair must have exactly two items");
            this._list.push([usv(p[0]), usv(p[1])]);
          }
        } else {
          for (const k of Object.keys(init)) this._list.push([usv(k), usv(init[k])]);
        }
      } else {
        this._list = pairsOf(H.formParse(usv(init)));
      }
    }
    _changed() {
      if (!this._url) return;
      const s = this.toString();
      this._url._replace("search", s === "" ? "" : "?" + s, true);
    }
    _reset(search) { this._list = pairsOf(H.formParse(search)); }
    append(k, v) { this._list.push([usv(k), usv(v)]); this._changed(); }
    delete(k, v) { k = usv(k); this._list = this._list.filter((e) => e[0] !== k || (v !== undefined && e[1] !== usv(v))); this._changed(); }
    get(k) { k = usv(k); const e = this._list.find((x) => x[0] === k); return e ? e[1] : null; }
    getAll(k) { k = usv(k); return this._list.filter((x) => x[0] === k).map((x) => x[1]); }
    has(k, v) { k = usv(k); return this._list.some((x) => x[0] === k && (v === undefined || x[1] === usv(v))); }
    set(k, v) {
      k = usv(k); v = usv(v);
      const i = this._list.findIndex((x) => x[0] === k);
      if (i < 0) this._list.push([k, v]);
      else { this._list[i][1] = v; this._list = this._list.filter((x, j) => j <= i || x[0] !== k); }
      this._changed();
    }
    sort() {
      // Stable, by UTF-16 code units.
      const indexed = this._list.map((e, i) => [e, i]);
      indexed.sort((a, b) => (a[0][0] < b[0][0] ? -1 : a[0][0] > b[0][0] ? 1 : a[1] - b[1]));
      this._list = indexed.map((x) => x[0]);
      this._changed();
    }
    forEach(cb, thisArg) { for (let i = 0; i < this._list.length; i++) { const [k, v] = this._list[i]; cb.call(thisArg, v, k, this); } }
    keys() { return this._list.map((e) => e[0])[Symbol.iterator](); }
    values() { return this._list.map((e) => e[1])[Symbol.iterator](); }
    entries() { return this._list.map((e) => [e[0], e[1]])[Symbol.iterator](); }
    [Symbol.iterator]() { return this.entries(); }
    get size() { return this._list.length; }
    toString() { const flat = []; for (const [k, v] of this._list) flat.push(k, v); return H.formSerialize(flat); }
    get [Symbol.toStringTag]() { return "URLSearchParams"; }
  }
  class URL {
    constructor(url, base) {
      if (arguments.length === 0) throw new TypeError("Failed to construct 'URL': 1 argument required");
      const parts = H.parseUrl(usv(url), base === undefined ? null : usv(base));
      if (!parts) throw new TypeError("Failed to construct 'URL': Invalid URL");
      // `searchParams` is made on first use.
      this._params = null;
      this._set(parts);
    }
    _set(p) {
      this._href = p[0]; this._protocol = p[1]; this._username = p[2]; this._password = p[3];
      this._host = p[4]; this._hostname = p[5]; this._port = p[6]; this._pathname = p[7];
      this._search = p[8]; this._hash = p[9]; this._origin = p[10];
      if (this._params) this._params._reset(this._search);
    }
    _replace(part, value, fromParams) {
      const p = H.setUrl(this._href, part, usv(value));
      if (!p) return false;
      const params = this._params;
      if (fromParams) this._params = null;
      this._set(p);
      this._params = params;
      return true;
    }
    get href() { return this._href; }
    set href(v) { if (!this._replace("href", v)) throw new TypeError("Failed to set 'href' on 'URL': Invalid URL"); }
    get protocol() { return this._protocol; } set protocol(v) { this._replace("protocol", v); }
    get username() { return this._username; } set username(v) { this._replace("username", v); }
    get password() { return this._password; } set password(v) { this._replace("password", v); }
    get host() { return this._host; } set host(v) { this._replace("host", v); }
    get hostname() { return this._hostname; } set hostname(v) { this._replace("hostname", v); }
    get port() { return this._port; } set port(v) { this._replace("port", v); }
    get pathname() { return this._pathname; } set pathname(v) { this._replace("pathname", v); }
    get search() { return this._search; } set search(v) { this._replace("search", v); }
    get hash() { return this._hash; } set hash(v) { this._replace("hash", v); }
    get origin() { return this._origin; }
    get searchParams() {
      if (!this._params) {
        const params = new URLSearchParams();
        params._url = this;
        params._reset(this._search);
        this._params = params;
      }
      return this._params;
    }
    toString() { return this._href; }
    toJSON() { return this._href; }
    get [Symbol.toStringTag]() { return "URL"; }
    static canParse(u, b) { return !!H.parseUrl(usv(u), b === undefined ? null : usv(b)); }
    static parse(u, b) { try { return new URL(u, b); } catch (e) { return null; } }
    static createObjectURL(obj) {
      if (!(obj instanceof Blob)) throw new TypeError("Failed to execute 'createObjectURL' on 'URL': Overload resolution failed.");
      const url = "blob:" + location.origin + "/" + G.crypto.randomUUID();
      blobUrls.set(url, obj);
      H.blobRegister(url, obj[BYTES], obj.type);
      return url;
    }
    static revokeObjectURL(url) {
      url = withoutHash(String(url));
      if (blobUrls.delete(url)) H.blobRevoke(url);
    }
  }

  // ---------- Blob, File, FileReader, FormData (File API, XHR Standard) ----------
  // The one Blob implementation: canvas toBlob, fetch / XHR bodies and blob URLs all use it.
  // A blob's bytes are an immutable Uint8Array; slices and clones share nothing mutable.
  const BYTES = Symbol("bytes");
  const utf8 = (s) => H.utf8Encode(String(s));
  const fromUtf8 = (bytes) => H.utf8Decode(bytes);
  function blobType(t) {
    // The type is lower-cased, or empty when it has characters outside U+0020 to U+007E.
    t = t === undefined ? "" : String(t);
    return /^[\x20-\x7e]*$/.test(t) ? t.toLowerCase() : "";
  }
  function viewBytes(v) {
    if (v instanceof ArrayBuffer) return new Uint8Array(v.slice(0));
    return new Uint8Array(v.buffer.slice(v.byteOffset, v.byteOffset + v.byteLength));
  }
  function blobParts(parts, endings) {
    if (parts === undefined) return new Uint8Array(0);
    if (parts === null || typeof parts !== "object" || typeof parts[Symbol.iterator] !== "function") {
      throw new TypeError("Failed to construct 'Blob': The provided value cannot be converted to a sequence.");
    }
    const chunks = [];
    let size = 0;
    for (const part of parts) {
      let bytes;
      if (part instanceof Blob) bytes = part[BYTES];
      else if (part instanceof ArrayBuffer || ArrayBuffer.isView(part)) bytes = viewBytes(part);
      else {
        let text = String(part);
        if (endings === "native") text = text.replace(/\r\n|\r/g, "\n");
        bytes = utf8(text);
      }
      chunks.push(bytes);
      size += bytes.length;
    }
    // Blob bytes are never mutated, so a single part's bytes are shared.
    if (chunks.length === 1) return chunks[0];
    const out = new Uint8Array(size);
    let at = 0;
    for (const c of chunks) { out.set(c, at); at += c.length; }
    return out;
  }
  function makeBlob(cls, bytes, type) {
    const blob = Object.create(cls.prototype);
    blob[BYTES] = bytes;
    blob._type = type;
    return blob;
  }
  class Blob {
    constructor(parts, options) {
      options = options || {};
      const endings = options.endings === undefined ? "transparent" : String(options.endings);
      if (endings !== "transparent" && endings !== "native") throw new TypeError("Failed to construct 'Blob': The provided value '" + endings + "' is not a valid enum value of type EndingType.");
      this[BYTES] = blobParts(parts, endings);
      this._type = blobType(options.type);
    }
    get size() { return this[BYTES].length; }
    get type() { return this._type; }
    slice(start, end, contentType) {
      const size = this.size;
      const rel = (v, d) => { if (v === undefined) return d; v = Math.trunc(Number(v)) || 0; return v < 0 ? Math.max(size + v, 0) : Math.min(v, size); };
      const from = rel(start, 0), to = rel(end, size);
      return makeBlob(Blob, this[BYTES].slice(from, Math.max(from, to)), blobType(contentType));
    }
    text() { return Promise.resolve(fromUtf8(this[BYTES])); }
    arrayBuffer() { return Promise.resolve(this[BYTES].slice().buffer); }
    bytes() { return Promise.resolve(this[BYTES].slice()); }
    stream() { return streaming().ofBytes(this[BYTES]); }
    get [Symbol.toStringTag]() { return "Blob"; }
  }
  class File extends Blob {
    constructor(bits, name, options) {
      if (arguments.length < 2) throw new TypeError("Failed to construct 'File': 2 arguments required, but only " + arguments.length + " present.");
      super(bits, options);
      this._name = String(name);
      this._lastModified = options && options.lastModified !== undefined ? Math.trunc(Number(options.lastModified)) || 0 : Date.now();
    }
    get name() { return this._name; }
    get lastModified() { return this._lastModified; }
    get webkitRelativePath() { return ""; }
    get [Symbol.toStringTag]() { return "File"; }
  }
  function latin1(bytes) {
    let out = "";
    for (let i = 0; i < bytes.length; i += 8192) out += String.fromCharCode.apply(null, bytes.subarray(i, i + 8192));
    return out;
  }
  function bytesToBase64(bytes) {
    let out = "";
    for (let i = 0; i < bytes.length; i += 3) {
      const a = bytes[i], b = bytes[i + 1], c = bytes[i + 2];
      const n = (a << 16) | ((b || 0) << 8) | (c || 0);
      out += B64[(n >> 18) & 63] + B64[(n >> 12) & 63] + (i + 1 < bytes.length ? B64[(n >> 6) & 63] : "=") + (i + 2 < bytes.length ? B64[n & 63] : "=");
    }
    return out;
  }
  class FileReader extends EventTarget {
    constructor() {
      super();
      this.readyState = 0; this.result = null; this.error = null;
      this._read = 0;
    }
    _start(blob, as, encoding) {
      if (!(blob instanceof Blob)) throw new TypeError("Failed to execute on 'FileReader': parameter 1 is not of type 'Blob'.");
      if (this.readyState === 1) throw new DOMException("The object is already busy reading Blobs.", "InvalidStateError");
      this.readyState = 1; this.result = null; this.error = null;
      const read = ++this._read;
      const bytes = blob[BYTES];
      later(() => {
        if (read !== this._read) return;
        fire(this, new ProgressEvent("loadstart", { lengthComputable: true, loaded: 0, total: bytes.length }));
        if (read !== this._read) return;
        if (as === "text") {
          let label = encoding === undefined ? "utf-8" : encodingFor(encoding) || "utf-8";
          this.result = label === "utf-8" ? fromUtf8(bytes) : new TextDecoder(label).decode(bytes);
        } else if (as === "buffer") this.result = bytes.slice().buffer;
        else if (as === "binary") this.result = latin1(bytes);
        else this.result = "data:" + (blob.type || "application/octet-stream") + ";base64," + bytesToBase64(bytes);
        this.readyState = 2;
        fire(this, new ProgressEvent("progress", { lengthComputable: true, loaded: bytes.length, total: bytes.length }));
        fire(this, new ProgressEvent("load", { lengthComputable: true, loaded: bytes.length, total: bytes.length }));
        if (this.readyState !== 1) fire(this, new ProgressEvent("loadend", { lengthComputable: true, loaded: bytes.length, total: bytes.length }));
      }, 0);
    }
    readAsText(blob, encoding) { this._start(blob, "text", encoding); }
    readAsArrayBuffer(blob) { this._start(blob, "buffer"); }
    readAsBinaryString(blob) { this._start(blob, "binary"); }
    readAsDataURL(blob) { this._start(blob, "url"); }
    abort() {
      if (this.readyState === 0 || this.readyState === 2) { this.result = null; return; }
      this._read++;
      this.readyState = 2; this.result = null;
      fire(this, new ProgressEvent("abort"));
      if (this.readyState !== 1) fire(this, new ProgressEvent("loadend"));
    }
  }
  defineHandlers(FileReader, "loadstart progress load abort error loadend");
  FileReader.EMPTY = 0; FileReader.LOADING = 1; FileReader.DONE = 2;

  // A form data entry's value is a string or a File (a Blob becomes a File named "blob").
  function entryValue(value, filename) {
    if (value instanceof Blob) {
      if (!(value instanceof File) || filename !== undefined) {
        return Object.assign(makeBlob(File, value[BYTES], value.type), { _name: filename === undefined ? (value instanceof File ? value.name : "blob") : String(filename), _lastModified: value instanceof File ? value.lastModified : Date.now() });
      }
      return value;
    }
    return String(value);
  }
  class FormData {
    constructor(form, submitter) {
      this._list = [];
      if (form === undefined || form === null) return;
      if (!(form instanceof HTMLFormElement)) throw new TypeError("Failed to construct 'FormData': parameter 1 is not of type 'HTMLFormElement'.");
      for (const [name, value] of formEntries(form, submitter || null)) this._list.push([name, value]);
    }
    append(name, value, filename) { this._list.push([String(name), entryValue(value, filename)]); }
    delete(name) { name = String(name); this._list = this._list.filter((e) => e[0] !== name); }
    get(name) { name = String(name); const e = this._list.find((x) => x[0] === name); return e ? e[1] : null; }
    getAll(name) { name = String(name); return this._list.filter((e) => e[0] === name).map((e) => e[1]); }
    has(name) { name = String(name); return this._list.some((e) => e[0] === name); }
    set(name, value, filename) {
      name = String(name);
      const entry = [name, entryValue(value, filename)];
      const i = this._list.findIndex((e) => e[0] === name);
      if (i < 0) this._list.push(entry);
      else { this._list[i] = entry; this._list = this._list.filter((e, j) => j <= i || e[0] !== name); }
    }
    forEach(cb, thisArg) { for (const [k, v] of this._list.slice()) cb.call(thisArg, v, k, this); }
    keys() { return this._list.map((e) => e[0])[Symbol.iterator](); }
    values() { return this._list.map((e) => e[1])[Symbol.iterator](); }
    entries() { return this._list.map((e) => [e[0], e[1]])[Symbol.iterator](); }
    [Symbol.iterator]() { return this.entries(); }
    get [Symbol.toStringTag]() { return "FormData"; }
  }
  // The form's entry list (HTML "constructing the entry list"), for the controls scripts see.
  function formEntries(form, submitter) {
    const out = [];
    for (const el of form.querySelectorAll("input, select, textarea, button")) {
      const name = el.getAttribute("name");
      if (!name || el.disabled || el.closest("datalist")) continue;
      const tag = el.localName;
      const type = (el.getAttribute("type") || "").toLowerCase();
      if (tag === "button" || (tag === "input" && (type === "submit" || type === "image" || type === "button" || type === "reset"))) {
        if (el === submitter && type !== "reset" && type !== "button") out.push([name, el.value]);
        continue;
      }
      if (tag === "input" && (type === "checkbox" || type === "radio")) { if (el.checked) out.push([name, el.getAttribute("value") === null ? "on" : el.value]); continue; }
      if (tag === "input" && type === "file") { out.push([name, entryValue(new Blob([], { type: "application/octet-stream" }), "")]); continue; }
      if (tag === "select") { for (const o of el.querySelectorAll("option")) if (o.selected && !o.disabled) out.push([name, o.value]); continue; }
      out.push([name, el.value]);
    }
    return out;
  }
  // The document's blob URL store: `blob:<origin>/<uuid>` URLs for blobs (fetch and XHR read
  // it here; the host also gets each entry, for documents' own loads such as images).
  const blobUrls = new Map();
  const withoutHash = (u) => { const i = u.indexOf("#"); return i < 0 ? u : u.slice(0, i); };
  function blobUrlEntry(url) { return blobUrls.get(withoutHash(String(url))); }

  // ---------- network (policy-gated natively) ----------
  // What is needed once a page sends a request (requests.js), compiled then.
  let networkModule = null;
  const network = () => networkModule || (networkModule = H.module("requests")(H, {
    EventTarget, Event, ProgressEvent, DOMException, URL, Request, Response, Blob, File, FormData, BYTES, fire, streaming,
    baseHref, extractBody, bodyBytes, blobParts, blobUrlEntry, makeBlob, blobType, fromUtf8, latin1, B64, recordResource, later, defineHandlers,
    clearLater: clearTimer, clock: time,
  }));
  lazyGlobal("XMLHttpRequest", () => network().XMLHttpRequest);
  lazyGlobal("EventSource", () => H.module("event_source")(H, {
    EventTarget, Event, MessageEvent, DOMException, URL, fire, defineHandlers, baseHref, later,
    clearLater: clearTimer, clock: time, network,
  }));
  let socketModule = null;
  const sockets = () => socketModule || (socketModule = H.module("web_socket")(H, {
    EventTarget, Event, MessageEvent, DOMException, URL, Blob, BYTES, TOKEN, fire, defineHandlers, baseHref, later, viewBytes, makeBlob, network,
  }));
  lazyGlobal("WebSocket", () => sockets().WebSocket);
  let traversalModule = null;
  const traversal = () => traversalModule || (traversalModule = H.module("traversal")(H, { ID, Node, wrap, DOMException }));
  for (const name of ["NodeFilter", "NodeIterator", "TreeWalker"]) lazyGlobal(name, () => traversal()[name]);
  for (const name of ["CanvasRenderingContext2D", "CanvasGradient", "CanvasPattern", "Path2D"]) lazyGlobal(name, () => canvas()[name]);
  for (const name of ["ToggleEvent", "CommandEvent"]) lazyGlobal(name, () => topLayer()[name]);
  let rangesModule = null;
  const ranges = () => rangesModule || (rangesModule = H.module("range")(H, {
    G, ID, Node, Document, DocumentFragment, DocumentType, DOMException, DOMRect, wrap, trusted, insertNode, removeNode,
    hasData, isXml, parseFragment, replaceData, parseXmlInside: (element, text) => documents().parseInside(element, text, true),
    isShadowRoot: (node) => node instanceof ShadowRoot,
  }));
  for (const name of ["AbstractRange", "Range", "StaticRange"]) lazyGlobal(name, () => ranges()[name]);
  let xpathModule = null;
  const xpath = () => xpathModule || (xpathModule = H.module("xpath")(H, { ID, XHTML, Node, DOMException, wrap, hasData, isXml, reportError }));
  for (const name of ["XPathEvaluator", "XPathExpression", "XPathResult"]) lazyGlobal(name, () => xpath()[name]);
  let documentsModule = null;
  const documents = () => documentsModule || (documentsModule = H.module("documents")(H, {
    ID, XHTML, Node, Document, DocumentType, DOMException, wrap, trusted, contentsOf,
    pageUrl: () => locationHref,
    // Notes a document that a script made.
    noted(id, about) {
      if (about.type !== "text/html") { hasXml = true; if (B) B.xml(); }
      inertDocuments.set(id, about);
      return id;
    },
    about: aboutDocument, isXml, qualifiedName,
    started: markScriptsStarted,
  }));
  for (const name of ["DOMParser", "XMLSerializer", "XMLDocument", "DOMImplementation"]) lazyGlobal(name, () => documents()[name]);
  lazyGlobal("CloseEvent", () => sockets().CloseEvent);
  const TOKEN = /^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/;
  class Headers {
    constructor(init) {
      this._map = new Map();
      if (init === undefined || init === null) return;
      if (init instanceof Headers) { for (const [k, v] of init._map) this._map.set(k, v); return; }
      if (typeof init !== "object") throw new TypeError("Failed to construct 'Headers': The provided value is not of type 'HeadersInit'.");
      if (typeof init[Symbol.iterator] === "function") {
        for (const pair of init) {
          const p = Array.from(pair);
          if (p.length !== 2) throw new TypeError("Failed to construct 'Headers': Invalid value");
          this.append(p[0], p[1]);
        }
      } else for (const k of Object.keys(init)) this.append(k, init[k]);
    }
    _name(k) { k = String(k); if (!TOKEN.test(k)) throw new TypeError("Invalid header name: '" + k + "'"); return k.toLowerCase(); }
    append(k, v) { k = this._name(k); v = String(v).replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, ""); const old = this._map.get(k); this._map.set(k, old === undefined ? v : old + ", " + v); }
    set(k, v) { this._map.set(this._name(k), String(v).replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, "")); }
    get(k) { const v = this._map.get(this._name(k)); return v === undefined ? null : v; }
    getSetCookie() { return []; }
    has(k) { return this._map.has(this._name(k)); }
    delete(k) { this._map.delete(this._name(k)); }
    _sorted() { return Array.from(this._map).sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0)); }
    forEach(cb, t) { for (const [k, v] of this._sorted()) cb.call(t, v, k, this); }
    entries() { return this._sorted()[Symbol.iterator](); }
    keys() { return this._sorted().map((e) => e[0])[Symbol.iterator](); }
    values() { return this._sorted().map((e) => e[1])[Symbol.iterator](); }
    [Symbol.iterator]() { return this.entries(); }
    get [Symbol.toStringTag]() { return "Headers"; }
  }

  // Bodies are held as a string or bytes (a Uint8Array) in `_body` until a script asks for
  // `body`, or gives a stream: then `_stream` has them. `_remote` is a body still in the network.
  // "Extract a body": the body and the Content-Type it implies.
  function extractBody(body) {
    if (body === undefined || body === null) return { body: null, type: null };
    if (typeof body === "string") return { body, type: "text/plain;charset=UTF-8" };
    if (body instanceof URLSearchParams) return { body: body.toString(), type: "application/x-www-form-urlencoded;charset=UTF-8" };
    if (body instanceof Blob) return { body: body[BYTES], type: body.type || null };
    if (body instanceof FormData) { const m = network().multipart(body); return { body: m.bytes, type: m.type }; }
    if (body instanceof ArrayBuffer || ArrayBuffer.isView(body)) return { body: viewBytes(body), type: null };
    return { body: String(body), type: "text/plain;charset=UTF-8" };
  }
  const bodyBytes = (b) => (b === null ? new Uint8Array(0) : typeof b === "string" ? utf8(b) : b);
  const bodyString = (b) => (b === null ? "" : typeof b === "string" ? b : fromUtf8(b));
  const bodyTaken = () => new TypeError("Failed to execute: body stream already read");
  // Sets the body of a new Request or Response, and the Content-Type if it implies one.
  function setBody(holder, body) {
    holder._used = false;
    holder._stream = null;
    holder._remote = null;
    if (isStream(body) && streaming().setBody(holder, body)) return;
    const extracted = extractBody(body);
    holder._body = extracted.body;
    if (extracted.type !== null && !holder.headers.has("content-type")) holder.headers.set("content-type", extracted.type);
  }
  // (Objects by `Object.create` or for errors have no body.)
  const BodyAccessors = {
    get body() { return this._stream || (this._remote ? streaming().openRemote(this) : this._body === null || this._body === undefined ? null : streaming().open(this)); },
    get bodyUsed() { return this._stream ? streaming().isUsed(this) : !!this._used; },
  };
  const BodyMethods = {
    _take() {
      if (this._stream) return streaming().take(this);
      if (this._used) return Promise.reject(bodyTaken());
      if (this._remote) return network().takeRemote(this);
      if (this._body === null || this._body === undefined) return Promise.resolve(null);
      this._used = true;
      return Promise.resolve(this._body);
    },
    text() { return this._take().then(bodyString); },
    json() { return this._take().then((b) => JSON.parse(bodyString(b))); },
    arrayBuffer() { return this._take().then((b) => bodyBytes(b).slice().buffer); },
    bytes() { return this._take().then((b) => bodyBytes(b).slice()); },
    blob() {
      const type = this.headers.get("content-type");
      return this._take().then((b) => makeBlob(Blob, bodyBytes(b), blobType(type === null ? "" : type)));
    },
    formData() {
      const type = this.headers.get("content-type") || "";
      return this._take().then((b) => {
        if (/^multipart\/form-data/i.test(type)) return network().parseMultipart(bodyBytes(b), type);
        if (/^application\/x-www-form-urlencoded/i.test(type)) {
          const fd = new FormData();
          for (const [k, v] of new URLSearchParams(bodyString(b))) fd.append(k, v);
          return fd;
        }
        throw new TypeError("Failed to execute 'formData': the body is not form data");
      });
    },
  };
  class Response {
    constructor(body, init) {
      init = init || {};
      const status = init.status === undefined ? 200 : Number(init.status);
      if (!(status >= 200 && status <= 599)) throw new RangeError("Failed to construct 'Response': The status provided (" + status + ") is outside the range [200, 599].");
      this.status = status;
      this.statusText = init.statusText === undefined ? "" : String(init.statusText);
      this.headers = new Headers(init.headers);
      setBody(this, body);
      this.url = init.url || "";
      this.redirected = false;
      this.type = init._type || "default";
    }
    get ok() { return this.status >= 200 && this.status < 300; }
    clone() {
      if (this.bodyUsed) throw new TypeError("Failed to execute 'clone' on 'Response': Response body is already used");
      const r = new Response(null, { status: this.status, statusText: this.statusText, headers: this.headers, url: this.url, _type: this.type });
      if (this._stream) streaming().tee(this, r);
      else if (this._remote) (r._remote = this._remote).holders++;
      else r._body = this._body;
      r.redirected = this.redirected;
      return r;
    }
    static json(data, init) {
      const r = new Response(JSON.stringify(data), init);
      r.headers.set("content-type", "application/json");
      return r;
    }
    static error() { const r = new Response(null, { status: 200 }); r.status = 0; r.type = "error"; return r; }
    static redirect(url, status) { const r = new Response(null, { status: status || 302 }); r.headers.set("location", new URL(url, baseHref()).href); return r; }
  }
  Object.assign(Response.prototype, BodyMethods);
  Object.defineProperties(Response.prototype, Object.getOwnPropertyDescriptors(BodyAccessors));
  class Request {
    constructor(input, init) {
      init = init || {};
      const base = input instanceof Request ? input : null;
      this.url = base ? base.url : new URL(String(input), baseHref()).href;
      this.method = String(init.method || (base ? base.method : "GET")).toUpperCase();
      this.headers = new Headers(init.headers || (base ? base.headers : undefined));
      this.signal = init.signal || (base ? base.signal : null) || new AbortController().signal;
      this.mode = init.mode || (base ? base.mode : "cors");
      this.credentials = init.credentials || (base ? base.credentials : "same-origin");
      this.cache = init.cache || (base ? base.cache : "default");
      this.redirect = init.redirect || (base ? base.redirect : "follow");
      this.referrer = "about:client";
      this.integrity = init.integrity || "";
      const own = init.body !== undefined;
      if (!own && base && base.bodyUsed) throw new TypeError("Failed to construct 'Request': Cannot construct a Request with a Request object that has already been used.");
      const body = own ? init.body : base ? base._stream || base._body : null;
      if (body !== null && body !== undefined && (this.method === "GET" || this.method === "HEAD")) throw new TypeError("Failed to construct 'Request': Request with GET/HEAD method cannot have body.");
      this.keepalive = !!(init.keepalive !== undefined ? init.keepalive : base && base.keepalive);
      if (own) {
        setBody(this, body);
        if (this._stream !== null) streaming().checkRequest(this, init);
      } else if (base && base._stream) streaming().move(base, this);
      else {
        this._body = body === undefined ? null : body;
        this._stream = null;
        this._used = false;
      }
    }
    clone() {
      if (this.bodyUsed) throw new TypeError("Failed to execute 'clone' on 'Request': Request body is already used");
      return this._stream ? streaming().cloneRequest(this, Request) : new Request(this);
    }
  }
  Object.assign(Request.prototype, BodyMethods);
  Object.defineProperties(Request.prototype, Object.getOwnPropertyDescriptors(BodyAccessors));
  G.fetch = function (input, init) { return network().fetch(input, init); };

  // ---------- storage ----------
  const storages = [];
  function makeStorage(name, isSession) {
    const get = (k) => H.storageGet(isSession, k), keys = () => H.storageKeys(isSession);
    const remove = (k) => H.storageRemove(isSession, k);
    const set = (k, v) => {
      if (!H.storageSet(isSession, k, v)) throw new DOMException("Failed to execute 'setItem' on 'Storage': Setting the value of '" + k + "' exceeded the quota.", "QuotaExceededError");
    };
    const api = {
      getItem(k) { const v = get(String(k)); return v === undefined || v === null ? null : v; },
      setItem(k, v) { set(String(k), String(v)); },
      removeItem(k) { remove(String(k)); },
      clear() { H.storageClear(isSession); },
      key(i) { const key = keys()[i]; return key === undefined ? null : key; },
      get length() { return H.storageLength(isSession); },
    };
    Object.setPrototypeOf(api, kinds.Storage);
    const storage = new Proxy(api, {
      get(t, p) { if (typeof p !== "string" || p in t) return Reflect.get(t, p); const v = get(p); return v === null ? undefined : v; },
      set(t, p, v) { if (typeof p !== "string" || p in t) return false; set(p, String(v)); return true; },
      has(t, p) { return p in t || (typeof p === "string" && typeof get(p) === "string"); },
      deleteProperty(t, p) { if (typeof p === "string") remove(p); return true; },
      defineProperty(t, p, d) { if (typeof p !== "string" || !("value" in d)) return false; set(p, String(d.value)); return true; },
      ownKeys() { return keys(); },
      getOwnPropertyDescriptor(t, p) { const v = get(String(p)); return v === undefined || v === null ? undefined : { value: v, enumerable: true, configurable: true, writable: true }; },
    });
    storages.push({ area: api, storage });
    Object.defineProperty(G, name, {
      configurable: true, enumerable: true,
      get() {
        // A document that is shown no more has none.
        if (H.frameClosed()) return null;
        if (!H.hasStorage()) throw new DOMException("Failed to read the '" + name + "' property from 'Window': Access is denied for this document.", "SecurityError");
        return storage;
      },
    });
    return storage;
  }
  const localArea = makeStorage("localStorage", false), sessionArea = makeStorage("sessionStorage", true);

  // ---------- classes of what scripts do not make ----------
  let interfacesModule = null;
  const interfaces = () => interfacesModule || (interfacesModule = H.module("interfaces")({
    kinds, Event, UIEvent, MouseEvent, history, navigator: platformNavigator, storages,
  }));
  for (const name of Object.keys(kinds).concat("AnimationEvent", "TransitionEvent", "MediaQueryListEvent", "ClipboardEvent", "DragEvent", "TextEvent", "BeforeUnloadEvent")) {
    lazyGlobal(name, () => interfaces()[name]);
  }
  const platformNavigator = G.navigator;

  // ---------- console ----------
  function format(args) {
    // printf-style substitutions in a leading format string
    if (typeof args[0] === "string" && args.length > 1 && /%[sdifoOjc%]/.test(args[0])) {
      const rest = args.slice(1);
      const head = args[0].replace(/%([sdifoOjc%])/g, (m, k) => {
        if (k === "%") return "%";
        if (!rest.length) return m;
        const v = rest.shift();
        if (k === "s") return typeof v === "string" ? v : format([v]);
        if (k === "d" || k === "i") return typeof v === "symbol" ? "NaN" : String(parseInt(v, 10));
        if (k === "f") return typeof v === "symbol" ? "NaN" : String(parseFloat(v));
        if (k === "c") return "";
        return format([v]);
      });
      args = [head, ...rest];
    }
    return args.map((a) => {
      if (typeof a === "string") return a;
      if (a instanceof Error) return errorText(a);
      if (a instanceof Node) return "<" + (a.nodeName || "node").toLowerCase() + ">";
      try { const s = JSON.stringify(a); return s === undefined ? String(a) : s; } catch (e) { return String(a); }
    }).join(" ");
  }
  const counts = new Map();
  const timersConsole = new Map();
  G.console = {
    debug: (...a) => H.log(0, format(a)),
    log: (...a) => H.log(1, format(a)),
    info: (...a) => H.log(1, format(a)),
    warn: (...a) => H.log(2, format(a)),
    error: (...a) => H.log(3, format(a)),
    trace: (...a) => H.log(0, format(a)),
    dir: (...a) => H.log(1, format(a)),
    table: (...a) => H.log(1, format(a)),
    assert: (c, ...a) => { if (!c) H.log(3, "Assertion failed: " + format(a)); },
    count: (l) => { l = l || "default"; counts.set(l, (counts.get(l) || 0) + 1); H.log(1, l + ": " + counts.get(l)); },
    countReset: (l) => counts.delete(l || "default"),
    time: (l) => timersConsole.set(l || "default", time()),
    timeEnd: (l) => { l = l || "default"; H.log(1, l + ": " + (time() - (timersConsole.get(l) || time())) + "ms"); timersConsole.delete(l); },
    timeLog: (l) => { l = l || "default"; H.log(1, l + ": " + (time() - (timersConsole.get(l) || time())) + "ms"); },
    group: (...a) => { if (a.length) H.log(1, format(a)); },
    groupCollapsed: (...a) => { if (a.length) H.log(1, format(a)); },
    groupEnd: () => {},
    clear: () => {},
  };

  // ---------- Intl subset (the engine has no Intl) ----------
  // Only engines without Intl build the subset. An `in` test, not a read: an engine that
  // creates `Intl` on first access (bmux_js) keeps it uncreated on pages that never use it.
  if (!("Intl" in G)) H.module("intl")(G);

  // ---------- misc globals ----------
  G.CSS = {
    supports(property, value) {
      if (!arguments.length) throw new TypeError("CSS.supports needs a condition, or a property and a value");
      if (arguments.length === 1) return H.supportsCss("", String(property)) === 1;
      property = String(property);
      return property !== "" && H.supportsCss(property, String(value)) === 1;
    },
    escape(s) { return String(s).replace(/([^\w-])/g, "\\$1").replace(/^(\d)/, "\\3$1 "); },
  };
  G.crypto = {
    // Integer typed arrays only, at most 65536 bytes (Web Crypto), filled from the operating
    // system's cryptographically secure source (the run's seeded generator in a simulation).
    getRandomValues(arr) {
      const tag = ArrayBuffer.isView(arr) ? Object.prototype.toString.call(arr).slice(8, -1) : "";
      if (!/^(Int8|Uint8|Uint8Clamped|Int16|Uint16|Int32|Uint32|BigInt64|BigUint64)Array$/.test(tag)) {
        throw new DOMException("Failed to execute 'getRandomValues' on 'Crypto': The provided ArrayBufferView is of type '" + (tag || typeof arr) + "', which is not an integer array type.", "TypeMismatchError");
      }
      if (arr.byteLength > 65536) throw new DOMException("Failed to execute 'getRandomValues' on 'Crypto': The ArrayBufferView's byte length (" + arr.byteLength + ") exceeds the number of bytes of entropy available via this API (65536).", "QuotaExceededError");
      new Uint8Array(arr.buffer, arr.byteOffset, arr.byteLength).set(H.randomBytes(arr.byteLength));
      return arr;
    },
    // A version 4 UUID (RFC 9562) from 16 secure random bytes.
    randomUUID() {
      const b = H.randomBytes(16);
      b[6] = (b[6] & 0x0f) | 0x40;
      b[8] = (b[8] & 0x3f) | 0x80;
      let hex = "";
      for (let i = 0; i < 16; i++) {
        hex += (b[i] < 16 ? "0" : "") + b[i].toString(16);
        if (i === 3 || i === 5 || i === 7 || i === 9) hex += "-";
      }
      return hex;
    },
    subtle: {},
  };
  // ---------- custom elements ----------
  // The ids of the elements at and below `rootId` that have a definition, those in shadow
  // trees too, in tree order.
  function customIds(rootId) {
    // (The host looks for names with a hyphen: all that can be defined have one.)
    const out = [];
    for (const id of H.hyphenated(rootId)) if (ceDefinitions.has(H.tag(id))) out.push(id);
    return out;
  }
  // The custom elements there: what leaves the document.
  function customIn(rootId) {
    return customIds(rootId).map(cached).filter((el) => el && el[CE]);
  }
  function disconnected(elements) {
    for (const el of elements) { ceInstances.delete(el[ID]); ceReaction(el, "disconnectedCallback", []); }
  }
  function connectCustom(rootId) {
    for (const id of customIds(rootId)) {
      // (What a callback before took out again waits until it is back.)
      if (!H.connected(id)) continue;
      const el = cached(id);
      // (Or a callback before reached it, and it knows.)
      if (el && ceInstances.get(id) === el) continue;
      if (el && el[CE]) { ceInstances.set(id, el); ceReaction(el, "connectedCallback", []); }
      else {
        const made = wrap(id); // (That upgrades it, unless it had a wrapper.)
        if (!made[CE]) upgradeElement(made, ceDefinitions.get(H.tag(id)));
      }
    }
  }
  function ceReaction(el, name, args) {
    const fn = el[name];
    if (typeof fn !== "function") return;
    try { fn.apply(el, args); } catch (e) { reportError(e); }
  }
  function attributeChanged(el, name, old, value) {
    const definition = el[CE];
    if (definition && definition.observed.includes(name)) ceReaction(el, "attributeChangedCallback", [name, old, value, null]);
  }
  // Without a table of wrappers, one that nobody holds is gone with its state: an element just
  // made stays for the rest of the turn.
  const ceFresh = [];
  function upgradeElement(el, definition) {
    if (el[CE]) return;
    if (!NATIVE_WRAPPERS && ceFresh.push(el) === 1) Promise.resolve().then(() => { ceFresh.length = 0; });
    ceUpgrading = el;
    try {
      const made = new definition.ctor();
      if (made !== el) throw new TypeError("custom element constructors must call super() first and return nothing");
    } catch (e) {
      ceUpgrading = null;
      reportError(e);
      return;
    } finally {
      ceUpgrading = null;
    }
    Object.defineProperty(el, CE, { value: definition, configurable: true });
    for (const name of definition.observed) {
      const v = H.getAttr(el[ID], name);
      if (v !== undefined && v !== null) ceReaction(el, "attributeChangedCallback", [name, null, v, null]);
    }
    if (H.connected(el[ID])) {
      ceInstances.set(el[ID], el);
      ceReaction(el, "connectedCallback", []);
    }
  }
  const VALID_CE = /^[a-z][.0-9_a-z\u00b7\u00c0-\u00d6\u00d8-\u00f6\u00f8-\u037d\u037f-\u1fff\u200c\u200d\u203f\u2040\u2070-\u218f\u2c00-\u2fef\u3001-\ud7ff\uf900-\ufdcf\ufdf0-\ufffd-]*-[.0-9_a-z\u00b7\u00c0-\u00d6\u00d8-\u00f6\u00f8-\u037d\u037f-\u1fff\u200c\u200d\u203f\u2040\u2070-\u218f\u2c00-\u2fef\u3001-\ud7ff\uf900-\ufdcf\ufdf0-\ufffd-]*$/;
  const RESERVED_CE = new Set(["annotation-xml", "color-profile", "font-face", "font-face-src", "font-face-uri", "font-face-format", "font-face-name", "missing-glyph"]);
  const ceWaiting = new Map();
  G.customElements = {
    define(name, ctor, options) {
      name = String(name);
      if (typeof ctor !== "function") throw new TypeError("Failed to execute 'define' on 'CustomElementRegistry': parameter 2 is not a constructor.");
      if (!VALID_CE.test(name) || RESERVED_CE.has(name)) throw new DOMException("Failed to execute 'define' on 'CustomElementRegistry': \"" + name + "\" is not a valid custom element name", "SyntaxError");
      if (ceDefinitions.has(name)) throw new DOMException("Failed to execute 'define' on 'CustomElementRegistry': the name \"" + name + "\" has already been used with this registry", "NotSupportedError");
      if (ceByConstructor.has(ctor)) throw new DOMException("Failed to execute 'define' on 'CustomElementRegistry': this constructor has already been used with this registry", "NotSupportedError");
      const observed = ctor.observedAttributes ? Array.from(ctor.observedAttributes, (a) => String(a).toLowerCase()) : [];
      const definition = { name, ctor, observed, extends: options && options.extends ? String(options.extends) : null };
      ceDefinitions.set(name, definition);
      syncSlow();
      ceByConstructor.set(ctor, definition);
      for (const id of customIds(G.document[ID])) {
        if (H.tag(id) !== name) continue;
        const el = wrap(id);
        if (el && !el[CE]) upgradeElement(el, definition);
      }
      const waiting = ceWaiting.get(name);
      if (waiting) { ceWaiting.delete(name); waiting.resolve(ctor); }
    },
    get(name) { const d = ceDefinitions.get(String(name)); return d ? d.ctor : undefined; },
    getName(ctor) { const d = ceByConstructor.get(ctor); return d ? d.name : null; },
    whenDefined(name) {
      name = String(name);
      if (!VALID_CE.test(name)) return Promise.reject(new DOMException("\"" + name + "\" is not a valid custom element name", "SyntaxError"));
      const d = ceDefinitions.get(name);
      if (d) return Promise.resolve(d.ctor);
      let waiting = ceWaiting.get(name);
      if (!waiting) {
        let resolve;
        const promise = new Promise((r) => { resolve = r; });
        waiting = { promise, resolve };
        ceWaiting.set(name, waiting);
      }
      return waiting.promise;
    },
    upgrade(root) {
      if (!root || root[ID] === undefined) return;
      if (H.documentOf(root[ID]) !== mainDocument) return;
      for (const id of customIds(root[ID])) {
        const el = wrap(id);
        if (!el[CE]) upgradeElement(el, ceDefinitions.get(H.tag(id)));
      }
    },
  };
  G.CustomElementRegistry = function CustomElementRegistry() { throw new TypeError("Illegal constructor"); };

  // Host bridge objects, configured by the host (see HostBridge), defined when the document
  // attaches.
  function defineBridges() {
    for (const entry of H.bridges()) {
      const global = entry[0];
      const methods = entry.slice(1);
      const api = {};
      for (const m of methods) {
        api[m] = function (value) {
          const payload = value === undefined ? "null" : JSON.stringify(value);
          const reply = H.bridge(global, m, payload === undefined ? "null" : payload);
          return reply === undefined || reply === null ? undefined : JSON.parse(reply);
        };
      }
      Object.freeze(api);
      Object.defineProperty(G, global, { value: api, enumerable: true, configurable: false, writable: false });
    }
  }

  function Window() { throw new TypeError("Illegal constructor"); }
  Object.defineProperty(Window, Symbol.hasInstance, { value: (v) => typeof v === "object" && v !== null && v.window === v });
  Object.assign(G, {
    EventTarget, Event, CustomEvent, UIEvent, MouseEvent, PointerEvent, WheelEvent, KeyboardEvent, FocusEvent,
    InputEvent, SubmitEvent, ErrorEvent, ProgressEvent, PopStateEvent, HashChangeEvent, PageTransitionEvent,
    MessageEvent, CompositionEvent, StorageEvent, AbortController, AbortSignal, DOMException,
    Node, CharacterData, Text, Comment, CDATASection, ProcessingInstruction, DocumentType, Element, HTMLElement, SVGElement, SVGGraphicsElement, SVGSVGElement,
    SVGTextContentElement, SVGForeignObjectElement, Document, HTMLDocument: Document, DocumentFragment,
    ShadowRoot, CSSStyleSheet,
    CSSStyleDeclaration, DOMTokenList, DOMRect, DOMRectReadOnly, DOMPoint, DOMMatrix, SVGMatrix: DOMMatrix,
    WebKitCSSMatrix: DOMMatrix, ImageData,
    MutationObserver, ResizeObserver, IntersectionObserver, TextEncoder, TextDecoder, URL, URLSearchParams,
    Headers, Request, Response, MessageChannel, MessagePort, Window,
    PromiseRejectionEvent, ContentVisibilityAutoStateChangeEvent, Blob, File, FileReader, FormData, Performance, PerformanceEntry, PerformanceMark,
    PerformanceMeasure, PerformanceResourceTiming, PerformanceNavigationTiming, PerformancePaintTiming,
    PerformanceTiming, PerformanceNavigation, PerformanceObserver, PerformanceObserverEntryList,
  });
  // The security API's globals are plain functions and an object (accessor globals would
  // slow every global lookup); the module compiled on first use gives them behaviour.
  function SecurityPolicyViolationEvent(type, init) {
    if (new.target === undefined) throw new TypeError("Failed to construct 'SecurityPolicyViolationEvent': Please use the 'new' operator.");
    return S().constructViolationEvent(new.target, type, init);
  }
  Object.setPrototypeOf(SecurityPolicyViolationEvent.prototype, Event.prototype);
  Object.setPrototypeOf(SecurityPolicyViolationEvent, Event);
  const securityClasses = {};
  for (const name of ["TrustedHTML", "TrustedScript", "TrustedScriptURL", "TrustedTypePolicy", "TrustedTypePolicyFactory"]) {
    securityClasses[name] = { [name]: function () { throw new TypeError("Illegal constructor"); } }[name];
  }
  // `trustedTypes` loads the module on its first use; the module defines the factory's
  // members on its prototype.
  securityClasses.trustedTypes = new Proxy(Object.create(securityClasses.TrustedTypePolicyFactory.prototype), {
    get(target, key, receiver) { S(); return Reflect.get(target, key, receiver); },
  });
  // Interface objects, as WebIDL defines them: writable, configurable, not enumerable.
  for (const name of Object.keys(securityClasses)) {
    Object.defineProperty(G, name, { value: securityClasses[name], writable: true, configurable: true });
  }
  Object.defineProperty(G, "SecurityPolicyViolationEvent", { value: SecurityPolicyViolationEvent, writable: true, configurable: true });

  G.document = null; // the document's wrapper, when it attaches
  Object.defineProperty(G, "event", { value: undefined, writable: true });

  // ---------- named access on the window ----------
  // `<p id=out>` is also the global `out`. The window's prototype answers for such names, so
  // only a name that is no property of the window gets here. (Not on QuickJS: with a proxy there,
  // its unknown globals would be `undefined` instead of a ReferenceError.)
  function namedObject(key) {
    if (typeof key !== "string" || mainDocument < 0) return undefined;
    const found = [];
    for (const id of H.named(key)) {
      // A frame's name stands for its window, before any element.
      if (H.tag(id) === "iframe" && H.getAttr(id, "name") === key) {
        const frame = H.frameWindow(id);
        if (frame) return frame;
        if (H.getAttr(id, "id") !== key) continue;
      }
      found.push(id);
    }
    return found.length > 1 ? fixedList(CollectionKind, found.map(wrap), nameOf) : found.length ? wrap(found[0]) : undefined;
  }
  if (NATIVE_WRAPPERS) Object.setPrototypeOf(G, new Proxy(Object.create(Object.prototype), {
    has: (target, key) => key in target || namedObject(key) !== undefined,
    get: (target, key, receiver) => key in target ? Reflect.get(target, key, receiver) : namedObject(key),
    getOwnPropertyDescriptor(target, key) {
      const own = Reflect.getOwnPropertyDescriptor(target, key);
      if (own || key in target) return own;
      const value = namedObject(key);
      return value && { value, writable: true, enumerable: false, configurable: true };
    },
  }));

  // ---------- unhandled promise rejections ----------
  // HTML's "notify about rejected promises": the engine reports promises rejected without a
  // handler (and handlers added to them later) once the microtask checkpoint is done; each
  // still unhandled gets a cancelable `unhandledrejection` event at the window and, unless a
  // listener canceled it, a console error. A handler added after that fires
  // `rejectionhandled` as a task.
  const notifiedRejections = new WeakSet();
  function notifyRejections(list) {
    const pending = new Map();
    for (let i = 0; i + 3 <= list.length; i += 3) {
      const promise = list[i], reason = list[i + 1], handled = list[i + 2];
      if (!handled) { pending.set(promise, reason); continue; }
      if (pending.delete(promise)) continue;
      if (notifiedRejections.has(promise)) {
        notifiedRejections.delete(promise);
        later(() => fire(G, new PromiseRejectionEvent("rejectionhandled", { promise, reason })), 0);
      }
    }
    for (const [promise, reason] of pending) {
      let canceled = false;
      try {
        const ev = new PromiseRejectionEvent("unhandledrejection", { cancelable: true, promise, reason });
        ev.isTrusted = true;
        canceled = !fire(G, ev);
      } catch (e) {}
      notifiedRejections.add(promise);
      if (canceled) continue;
      let text;
      try {
        text = errorText(reason);
      } catch (e) {
        text = "unprintable rejection";
      }
      const where = errorLocation(reason);
      H.log(3, "Uncaught (in promise) " + text, where.filename, where.lineno);
    }
  }

  // ---------- engine entry points ----------
  // offsetX / offsetY need the target's box: computed when read, so a pointer event does not
  // lay the document out unless a listener asks.
  function lazyOffsets(ev, target, x, y) {
    let rect = null;
    const box = () => rect || (rect = clientRect(target));
    Object.defineProperty(ev, "offsetX", { get: () => x - box().left, set(v) { Object.defineProperty(ev, "offsetX", { value: v, writable: true, configurable: true }); }, configurable: true });
    Object.defineProperty(ev, "offsetY", { get: () => y - box().top, set(v) { Object.defineProperty(ev, "offsetY", { value: v, writable: true, configurable: true }); }, configurable: true });
  }
  function hostEvent(type, target, bubbles, cancelable, detail) {
    let ev;
    const d = detail || {};
    if (shownTop > 0 && d.y !== undefined) d.y -= shownTop;
    const mods = { ctrlKey: !!d.ctrl, shiftKey: !!d.shift, altKey: !!d.alt, metaKey: !!d.meta };
    if (d.kind === "mouse") {
      const init = Object.assign({ bubbles, cancelable, clientX: d.x, clientY: d.y, button: d.button, buttons: d.buttons, view: G, detail: 1 }, mods);
      ev = type.startsWith("pointer") ? new PointerEvent(type, init) : new MouseEvent(type, init);
      lazyOffsets(ev, target, d.x, d.y);
    } else if (d.kind === "wheel") {
      const init = Object.assign({ bubbles, cancelable, clientX: d.x, clientY: d.y, deltaX: d.dx, deltaY: d.dy, view: G }, mods);
      ev = new WheelEvent(type, init);
      lazyOffsets(ev, target, d.x, d.y);
    } else if (d.kind === "key") {
      ev = new KeyboardEvent(type, Object.assign({ bubbles, cancelable, key: d.key, code: d.code, view: G }, mods));
    } else if (d.kind === "input") {
      ev = new InputEvent(type, { bubbles, cancelable, data: d.data, inputType: d.inputType });
    } else if (d.kind === "focus") {
      ev = new FocusEvent(type, { bubbles, cancelable, relatedTarget: wrap(d.related) });
    } else if (d.kind === "csp") {
      ev = new SecurityPolicyViolationEvent(type, Object.assign({ bubbles, cancelable, violatedDirective: d.effectiveDirective }, d));
    } else if (d.kind === "cv") {
      ev = new ContentVisibilityAutoStateChangeEvent(type, { bubbles, cancelable, skipped: d.skipped });
    } else if (d.kind === "toggle") {
      if (type === "toggle") topLayer().forgetToggle(target);
      ev = new (topLayer().ToggleEvent)(type, {
        bubbles, cancelable, oldState: d.opens ? "closed" : "open", newState: d.opens ? "open" : "closed",
      });
    } else if (d.kind === "command") {
      ev = new (topLayer().CommandEvent)(type, { bubbles, cancelable, command: d.command, source: wrap(d.source) });
    } else if (type === "submit") {
      ev = new SubmitEvent(type, { bubbles, cancelable, submitter: wrap(d.submitter) });
    } else {
      ev = new Event(type, { bubbles, cancelable });
    }
    // User-agent UI events cross shadow boundaries (UI Events: mouse, wheel, keyboard,
    // input, focus events are composed); form, load and lifecycle events do not.
    ev.composed = d.kind === "mouse" || d.kind === "wheel" || d.kind === "key" || d.kind === "input"
      || d.kind === "focus" || d.kind === "csp" || type === "click" || type === "input" || type === "beforeinput";
    ev.isTrusted = true;
    return ev;
  }

  // The link (or image map area) a click on `target` follows, if any.
  function linkOf(target) {
    if (B && target[ID] !== undefined) return wrap(B.linkOf(target[ID]));
    for (let el = target; el && el[ID] !== undefined; el = el.parentElement) {
      if (H.kind(el[ID]) !== 1) continue;
      const tag = H.tag(el[ID]);
      if ((tag === "a" || tag === "area") && H.getAttr(el[ID], "href") !== undefined) return el;
    }
    return null;
  }

  // Follow a fragment link within the document (the host is told the URL
  // changed); returns false when the link leaves the document, which the
  // host's default action then follows.
  function followSameDocument(link) {
    const t = H.getAttr(link[ID], "target");
    if (t && t.toLowerCase() !== "_self") return false;
    if (H.getAttr(link[ID], "download") !== undefined) return false;
    let url;
    try { url = new URL(H.getAttr(link[ID], "href"), baseHref()); } catch (e) { return false; }
    if (!isFragmentNavigation(url.href)) return false;
    navigateFragment(url.href, false);
    return true;
  }

  // ---------- native bindings ----------
  // The bound members replace the script ones, which stay as their slow paths.
  const scripts = {};
  if (B) {
    B.install(Node.prototype, Element.prototype, CharacterData.prototype, Document.prototype, scripts, HOSTED);
    B.classes({ html: HTML_CLASSES, svg: SVG_CLASSES, Document, Text, Comment, Node, DocumentFragment, HTMLElement, SVGGraphicsElement });
    nativeWrap = true;
  }

  scripts.fireHosted = fireHostedScript;

  // ---------- attaching the document ----------
  // Everything above defines the platform alike for every document of the process (a realm
  // image may capture it once) and reads nothing of the document. What the document decides
  // is read here, once: the host calls `attach` right after the definitions (or after
  // restoring them). In the order the definitions used to read them.
  let attached = false;
  function attach() {
    if (attached) return;
    attached = true;
    isLive = H.time() >= 0;
    timeOrigin = nativeDateNow() - time();
    timeline.unshift(navigationEntry());
    locationHref = H.documentUrl();
    inheritedBase = H.inheritedBase();
    entries.push({ url: locationHref, state: null, isManual: false });
    G.origin = H.frameOrigin();
    defineBridges();
    refreshEvalGuard();
    // Made as before the bindings were installed (the script path).
    mainDocument = H.document();
    G.document = wrapScript(mainDocument);
  }

  // `DOMContentLoaded`, once (before `load` at the latest).
  function contentLoaded() {
    if (readyState === "loading") {
      readyState = "interactive";
      milestone("domInteractive");
      fire(G.document, new Event("readystatechange"));
    }
    expectImagesIn(G.document[ID]);
    for (const id of H.qsa(G.document[ID], "details[open]")) {
      const el = wrap(id);
      if (!toldDetails.has(el)) tellDetails(el, true);
    }
    milestone("domContentLoadedEventStart");
    fire(G.document, new Event("DOMContentLoaded", { bubbles: true }));
    milestone("domContentLoadedEventEnd");
  }
  const engine = {
    attach,
    scripts,
    repinRemoved,
    wrap,
    wrapScript,
    registerHandler,
    // The bindings' listener hooks (bindings.rs).
    handlerAttribute,
    attributeChanged: watchedAttribute,
    expectImage,
    listenNode: listen,
    listenersGone(node) { if (!hasHandlers(node)) pinned.delete(node); },
    removeOnAbort(signal, node, id) { signal.addEventListener("abort", () => B.removeListener(node, id)); },
    callFunction(node, fn, ev, passive) { callListener(node, { fn }, ev, passive); },
    // One step of a hosted dispatch (bindings.rs `dispatchRun`): listener `id` (0: the
    // event handler) of `node`.
    runStep(node, id, ev, passive) {
      if (id === 0) { runHandler(node, ev); return; }
      const l = node[LSID] && node[LSID].get(id);
      if (!l || l.removed) return;
      if (l.once) removeListener(node, ev.type, l);
      callListener(node, l, ev, passive);
    },
    // `postMessage` to this window: the message is cloned into this realm now and delivered
    // in a task (frames.rs checked the target origin).
    receiveMessage(message, origin, source) {
      const data = clone(message);
      later(() => fire(G, new MessageEvent("message", { data, origin, source })), 0);
    },
    remoteWindow(id) { return W().remoteWindow(id); },
    nodeWrapper(id) { return wrap(id) || null; },
    // This page was opened by another: `window.opener`.
    opened() { W().opened(); },
    // A link with rel=opener opens a context: a window for it, by handle.
    linkWindow(href) { return W().linkPageWindow(href); },
    // A message from a linked page (see windows.js).
    windowMessage(handle, data, origin, targetOrigin) {
      const ours = location.origin;
      let wanted = targetOrigin;
      if (wanted !== "*" && wanted !== "/") { try { wanted = new URL(wanted).origin; } catch (e) { return; } }
      if (wanted !== "*" && wanted !== ours && !(wanted === "/" && origin === ours)) return;
      fire(G, new MessageEvent("message", { data: W().deserializeMessage(data), origin, source: W().pageWindowFor(handle) }));
    },
    windowClosed(handle) { if (windowsModule !== null) W().closed(handle); },
    // Another document changed a storage that this one watches.
    storageChanged: hostEntry(function (isSession, key, oldValue, newValue, url) {
      const storageArea = isSession ? sessionArea : localArea;
      fire(G, new StorageEvent("storage", { key, oldValue, newValue, url, storageArea }));
    }),
    // A frame finished loading: `load` at its `<iframe>`.
    frameLoaded(id) { const el = wrap(id); if (el) fire(el, new Event("load")); },
    // `built`: the trusted event the host made (bindings.rs `trusted_event`), if it did.
    dispatch: hostEntry(function (type, id, bubbles, cancelable, detail, built) {
      const target = wrap(id);
      if (!target) return true;
      if (type === "focus") activeId = id;
      if (type === "blur" && activeId === id) activeId = -1;
      let ev = built;
      if (ev) ev.timeStamp = time();
      else ev = hostEvent(type, target, bubbles, cancelable, detail);
      G.event = ev;
      let ok = fire(target, ev);
      G.event = undefined;
      if (ok && type === "click") {
        const link = linkOf(target);
        if (link && followSameDocument(link)) ok = false;
      }
      return ok;
    }),
    tick: hostEntry(function (ms) {
      now = Math.max(now, ms);
      // Frames that wait come before the tasks: a page draws between two of them, however many
      // there are. What the tasks ask for is drawn after them, if nothing was before.
      const drew = runFrames();
      runTimers(isLive ? now + TASKS_MS : now);
      if (!drew) runFrames();
      runIdle();
    }),
    // Something came for a request (`H.fetchAnswer`).
    answer: hostEntry(function (ms) {
      now = Math.max(now, ms);
      network().onAnswer(H.fetchAnswer());
    }),
    laidOut: hostEntry(function (resized) {
      recordPaint();
      if (resized) {
        fire(G, new UIEvent("resize", { view: G }));
        notifyMedia();
      }
      forgetView();
      deliverResizes();
      scheduleIntersections();
    }),
    // The host's view starts at `top` in the document as it is shown (-1: it shows all of it).
    viewMoved: hostEntry(function (top, moved) {
      hasView = top >= 0;
      shownTop = Math.max(0, top);
      viewStart = shownTop > 0 ? NaN : 0;
      viewEnd = NaN;
      if (moved) viewScrolled();
      else scheduleIntersections();
    }),
    interactive: hostEntry(function () {
      readyState = "interactive";
      milestone("domInteractive");
      fire(G.document, new Event("readystatechange"));
    }),
    contentLoaded: hostEntry(contentLoaded),
    // These slots got or lost nodes.
    slotsChanged: hostEntry(function (ids) {
      for (const id of ids) {
        const slot = wrap(id);
        if (slot) fire(slot, new Event("slotchange", { bubbles: true }));
      }
    }),
    runArrived: hostEntry(runArrived),
    // The frames are there, too.
    loaded: hostEntry(function () {
      tellReadyImages();
      readyState = "complete";
      milestone("domComplete");
      fire(G.document, new Event("readystatechange"));
      milestone("loadEventStart");
      fire(G, new Event("load"));
      milestone("loadEventEnd");
      fire(G, new PageTransitionEvent("pageshow", { persisted: false }));
    }),
    // The page became hidden or visible (a background tab, a minimised terminal).
    setVisibility: hostEntry(function (hidden) {
      hidden = !!hidden;
      if (hidden === pageHidden) return;
      pageHidden = hidden;
      fire(G.document, new Event("visibilitychange", { bubbles: true }));
    }),
    // Another document takes the place of this one, which the host may keep to come back to if
    // `persisted`. Whether it still may.
    leave: hostEntry(function (persisted) {
      // (Who listens for `unload` expects that the page ends.)
      const all = G[LS] && G[LS].get("unload");
      const unloads = all && all.length > 0 || handlerGet.call(G, "unload") !== null;
      // (And the pages in windows that this one is linked with expect that it answers.)
      persisted = persisted && !unloads && readyState === "complete" && windowsModule === null;
      fire(G, new PageTransitionEvent("pagehide", { persisted }));
      if (!pageHidden) {
        pageHidden = true;
        fire(G.document, new Event("visibilitychange", { bubbles: true }));
      }
      if (!persisted) fire(G, new Event("unload"));
      return persisted;
    }),
    // The host came back to the document it kept.
    comeBack: hostEntry(function () {
      if (pageHidden) {
        pageHidden = false;
        fire(G.document, new Event("visibilitychange", { bubbles: true }));
      }
      fire(G, new PageTransitionEvent("pageshow", { persisted: true }));
    }),
    traverse: hostEntry(traverse),
    savedState,
    setHistory(before, after, saved, restoresScroll) {
      entriesBefore = before;
      entriesAfter = after;
      // (A document that is come back to has what it kept itself.)
      if (isPlaced) return;
      isPlaced = true;
      Object.assign(entries[0], { saved, isManual: !restoresScroll });
    },
    nextWake() {
      const task = timerQueue.length > 0 ? timerQueue[0].at : -1;
      const quiet = idle.length > 0 ? idleWake() : Infinity;
      const timer = quiet === Infinity ? task : task < 0 ? quiet : Math.min(task, quiet);
      if (!frames.length || pageHidden) return timer;
      const frame = Math.max(now, lastFrame + FRAME_MS);
      return timer < 0 ? frame : Math.min(frame, timer);
    },
    // What the script the parser waits for writes goes to the parser.
    startWrites() { writes = ""; },
    takeWrites() { const text = writes; writes = null; parserScript = null; return text || ""; },
    setCurrentScript(id) { currentScript = id < 0 ? null : wrap(id); },
    // Keeps the script the parser waits for, which may leave the document.
    parserWaits(id) { parserScript = wrap(id); },
    // Marks a script started; whether it already was.
    markRun(id) { const was = ran.has(id); ran.add(id); return was; },
    scriptDone(id, ok, external) {
      const script = wrap(id);
      if (script && external) later(() => fire(script, new Event(ok ? "load" : "error")), 0);
    },
    rejections: hostEntry(notifyRejections),
    reportException: hostEntry(reportError),
    nodeId(node) { return node && node[ID] !== undefined ? node[ID] : -1; },
    listenedCount() { return listened.size; },
    refreshEvalGuard,
    compileStrings,
    releaseWrappers: hostEntry(releaseWrappers),
  };
  Object.defineProperty(G, "__bmux", { value: Object.freeze(engine), enumerable: false, configurable: false, writable: false });
})(globalThis);
