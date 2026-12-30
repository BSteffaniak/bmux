// Linked windows, compiled the first time a page reaches one (see prelude.js `W()`):
// restricted windows of cross-origin frames, and windows of other top-level contexts (tabs)
// this page opened or was opened by.
(function (G, H, env) {
  "use strict";
  const { objectTag, isError, isStream, DOMException, Node, Blob, FormData } = env;
  // Windows of cross-origin frames as this realm sees them: only what HTML lets another
  // origin reach (CrossOriginProperties); anything else is a SecurityError.
  const remoteWindows = new Map();
  function remoteWindow(id) {
    let w = remoteWindows.get(id);
    if (w) return w;
    const navigateTo = (v) => H.remoteNavigate(id, String(v));
    const location = Object.freeze(Object.create(null, {
      href: { set: navigateTo, enumerable: true },
      replace: { value: navigateTo, enumerable: true },
    }));
    const allowed = {
      postMessage(message, options) { H.remotePost(id, message, options); },
      close() {}, focus() {}, blur() {},
      get closed() { return H.remoteClosed(id); },
      get frames() { return this.window; }, get self() { return this.window; }, get window() { return H.remoteClosed(id) ? null : w; },
      get length() { return H.remoteFrames(id); },
      get parent() { return H.remoteParent(id); },
      get top() { return H.remoteTop(id); },
      get opener() { return null; },
      get location() { return location; },
    };
    const blocked = (key) => new DOMException("Blocked a frame from accessing a cross-origin frame (" + String(key) + ").", "SecurityError");
    // Promise resolution and conversions look these up: they read as undefined.
    const quiet = new Set(["then", Symbol.toStringTag, Symbol.hasInstance, Symbol.isConcatSpreadable, Symbol.toPrimitive]);
    w = new Proxy(Object.create(null), {
      get(t, key) {
        if (Object.prototype.hasOwnProperty.call(allowed, key)) return allowed[key];
        if (quiet.has(key)) return undefined;
        throw blocked(key);
      },
      set(t, key, value) {
        if (key === "location") { navigateTo(value); return true; }
        throw blocked(key);
      },
      has(t, key) { return Object.prototype.hasOwnProperty.call(allowed, key); },
      ownKeys() { return []; },
      getOwnPropertyDescriptor(t, key) { throw blocked(key); },
      defineProperty(t, key) { throw blocked(key); },
      deleteProperty(t, key) { throw blocked(key); },
      getPrototypeOf() { return null; },
      setPrototypeOf() { return false; },
    });
    remoteWindows.set(id, w);
    return w;
  }

  // Windows of other top-level contexts (tabs) linked with this page: the ones it opened
  // (handles from 1) and its opener (handle 0). They live in other pages, so messages go
  // through the host serialized (`serializeMessage`), and what they expose is what a
  // cross-origin window does.
  const pageWindows = new Map();
  let nextPageWindow = 1;
  function pageWindow(handle, href) {
    let closed = false;
    const w = {
      postMessage(message, options) {
        const targetOrigin = options && typeof options === "object" ? options.targetOrigin : options;
        H.postToWindow(handle, serializeMessage(message), targetOrigin === undefined ? "/" : String(targetOrigin));
      },
      close() { if (handle !== 0 && !closed) { closed = true; H.closeWindow(handle); } },
      focus() {}, blur() {},
      get closed() { return closed; },
      get location() { return { href }; },
      set location(v) { href = String(v); },
      get opener() { return null; },
    };
    w.window = w.self = w.frames = w.top = w.parent = w;
    pageWindows.set(handle, { window: w, close() { closed = true; } });
    return w;
  }
  // The structured serialization of a message for another page: JSON with tagged values.
  function serializeMessage(value) {
    const ids = new Map();
    const encode = (v) => {
      if (v === undefined) return { u: 1 };
      if (typeof v === "number") return Number.isFinite(v) && !Object.is(v, -0) ? v : { n: Object.is(v, -0) ? "-0" : String(v) };
      if (typeof v === "bigint") return { b: String(v) };
      if (v === null || typeof v === "string" || typeof v === "boolean") return v;
      if (typeof v !== "object") throw new DOMException("value could not be cloned", "DataCloneError");
      if (ids.has(v)) return { r: ids.get(v) };
      const i = ids.size;
      ids.set(v, i);
      const tag = objectTag(v);
      if (tag === "Date") return { i, d: Date.prototype.getTime.call(v) };
      if (tag === "RegExp") return { i, x: [v.source, v.flags] };
      if (tag === "Map") { const m = []; Map.prototype.forEach.call(v, (val, k) => m.push([encode(k), encode(val)])); return { i, m }; }
      if (tag === "Set") { const s = []; Set.prototype.forEach.call(v, (val) => s.push(encode(val))); return { i, s }; }
      if (tag === "ArrayBuffer") return { i, ab: Array.from(new Uint8Array(v)) };
      if (ArrayBuffer.isView(v)) return { i, t: tag, ab: Array.from(new Uint8Array(v.buffer, v.byteOffset, v.byteLength)) };
      if (isError(v)) return { i, e: [String(v.name), String(v.message)] };
      if (v instanceof Node || v instanceof Blob || v instanceof FormData || isStream(v) || (typeof v.nodeType === "number" && typeof v.cloneNode === "function")) throw new DOMException("value could not be cloned", "DataCloneError");
      if (Array.isArray(v)) return { i, a: Array.from(v, encode) };
      const o = {};
      for (const k of Object.keys(v)) o[k] = encode(v[k]);
      return { i, o };
    };
    return JSON.stringify(encode(value));
  }
  function deserializeMessage(text) {
    const refs = [];
    const decode = (x) => {
      if (x === null || typeof x !== "object") return x;
      if ("u" in x) return undefined;
      if ("n" in x) return Number(x.n);
      if ("b" in x) return BigInt(x.b);
      if ("r" in x) return refs[x.r];
      let out;
      if ("d" in x) out = new Date(x.d);
      else if ("x" in x) out = new RegExp(x.x[0], x.x[1]);
      else if ("m" in x) { out = new Map(); refs[x.i] = out; for (const [k, v] of x.m) out.set(decode(k), decode(v)); return out; }
      else if ("s" in x) { out = new Set(); refs[x.i] = out; for (const v of x.s) out.add(decode(v)); return out; }
      else if ("t" in x) { const buffer = new Uint8Array(x.ab).buffer; out = x.t === "DataView" ? new DataView(buffer) : new G[x.t](buffer); }
      else if ("ab" in x) out = new Uint8Array(x.ab).buffer;
      else if ("e" in x) { const C = typeof G[x.e[0]] === "function" && G[x.e[0]].prototype instanceof Error ? G[x.e[0]] : Error; out = new C(x.e[1]); out.name = x.e[0]; }
      else if ("a" in x) { out = []; refs[x.i] = out; for (const v of x.a) out.push(decode(v)); return out; }
      else { out = {}; refs[x.i] = out; for (const k of Object.keys(x.o)) out[k] = decode(x.o[k]); return out; }
      refs[x.i] = out;
      return out;
    };
    return decode(JSON.parse(text));
  }

  return {
    remoteWindow,
    openPageWindow(url, target) {
      const handle = nextPageWindow++;
      H.openWindow(url, target, false, handle);
      return pageWindow(handle, url || "about:blank");
    },
    opened() { pageWindow(0, ""); },
    linkPageWindow(href) { const handle = nextPageWindow++; pageWindow(handle, href); return handle; },
    opener() { const w = pageWindows.get(0); return w ? w.window : null; },
    forgetOpener() { pageWindows.delete(0); },
    pageWindowFor(handle) { const entry = pageWindows.get(handle); return entry ? entry.window : null; },
    closed(handle) { const entry = pageWindows.get(handle); if (entry) entry.close(); },
    serializeMessage,
    deserializeMessage,
  };
})
