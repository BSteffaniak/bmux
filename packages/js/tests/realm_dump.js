// A canonical dump of everything reachable from the global object (see
// bmux_web_api's fuzz_differential REALM_DUMP): per object, named by the first path that
// reaches it breadth first, its prototype, extensibility and each own property's key,
// attributes and value. Two realms built alike dump alike.
(() => {
  const names = new Map();
  const queue = [];
  const out = [];
  const ref = (v, path) => {
    if (v === null) return "null";
    const t = typeof v;
    if (t !== "object" && t !== "function") {
      if (t === "symbol") return "symbol(" + String(v.description) + ")";
      if (t === "number" && Object.is(v, -0)) return "number:-0";
      return t + ":" + String(v);
    }
    if (!names.has(v)) { names.set(v, path); queue.push(v); }
    return "@" + names.get(v);
  };
  const keyText = (k) => typeof k === "symbol" ? "[" + String(k.description) + "]" : k;
  ref(globalThis, "globalThis");
  for (let i = 0; i < queue.length; i++) {
    const o = queue[i];
    const path = names.get(o);
    out.push(path + " " + typeof o + " proto=" + ref(Object.getPrototypeOf(o), path + ".__proto__")
      + (Object.isExtensible(o) ? "" : " sealed"));
    for (const k of Reflect.ownKeys(o)) {
      const d = Object.getOwnPropertyDescriptor(o, k);
      const at = path + "." + keyText(k);
      const flags = (d.enumerable ? "e" : "-") + (d.configurable ? "c" : "-")
        + ("value" in d ? (d.writable ? "w" : "-") : "a");
      const value = "value" in d ? ref(d.value, at)
        : "get=" + ref(d.get, at + "<get>") + " set=" + ref(d.set, at + "<set>");
      out.push("  " + keyText(k) + " " + flags + " " + value);
    }
  }
  return out.join("\n");
})()
