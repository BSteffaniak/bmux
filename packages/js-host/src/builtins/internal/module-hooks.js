// `registerHooks` of Node's `module`: functions that a script puts between the names of modules
// and their sources, in the thread that loads them. The host (hooks.rs) and `commonjs.js` ask here
// only while there are any.
(function (natives, require) {
  "use strict";
  const { fail, described, invalidType } = require("internal/errors");
  const { Buffer } = require("buffer");
  const { assign, keys } = Object;

  const ids = Symbol("kModuleHooksIdKey");
  let made = 0;
  // How often each of the registered ones runs now, in the order of their registration.
  let registered = new Map();

  class ModuleHooks {
    constructor(resolve, load) {
      this.resolve = resolve;
      this.load = load;
      this[ids] = Symbol(`module-hook-${made++}`);
    }
    deregister() {
      registered.delete(this);
      if (registered.size === 0) natives.setModuleHooks(undefined);
    }
  }

  function registerHooks(hooks) {
    const { resolve, load } = hooks;
    if (resolve !== undefined && typeof resolve !== "function") throw invalidType("hooks.resolve", "function", resolve);
    if (load !== undefined && typeof load !== "function") throw invalidType("hooks.load", "function", load);
    const one = new ModuleHooks(resolve, load);
    registered.set(one, 0);
    if (registered.size === 1) natives.setModuleHooks(asked);
    return one;
  }

  const wrong = (expected, hook, property, value) =>
    fail(TypeError, "ERR_INVALID_RETURN_PROPERTY_VALUE", `Expected ${expected} to be returned for the "${property}" from the "${hook}" hook but got ${described(value)}.`);

  // Calls the hooks of a kind, the last registered first, and `last` after them. One that runs
  // already is left out: what it loads for itself does not wait for it.
  function run(kind, argument, context, last, checked) {
    const chain = [];
    for (const [one, running] of registered) if (one[kind] !== undefined && running === 0) chain.push(one);
    let reached;
    const step = (at) => (value, changes) => {
      reached = at;
      if (changes && changes !== context) assign(context, changes);
      if (at === 0) return last(value, context);
      const one = chain[at - 1];
      const again = (by) => { if (registered.has(one)) registered.set(one, registered.get(one) + by); };
      let result;
      again(1);
      try {
        result = one[kind](value, context, step(at - 1));
      } finally {
        again(-1);
      }
      if (!result.shortCircuit && reached === at) throw wrong("true", kind, "shortCircuit", result.shortCircuit);
      return checked(result);
    };
    return step(chain.length)(argument);
  }

  function checkedPlace(result) {
    const { url, format, importAttributes } = result;
    if (typeof url !== "string") throw wrong("a URL string", "resolve", "url", url);
    if (format && typeof format !== "string") throw wrong("a string", "resolve", "format", format);
    return { __proto__: null, url, format, importAttributes };
  }

  function checkedSource(result) {
    const { source, format } = result;
    if (format === "builtin") return result;
    if (format !== undefined && typeof format !== "string") throw wrong("a string", "load", "format", format);
    if (typeof source !== "string" && !isBytes(source)) throw wrong("a string, an ArrayBuffer, or a TypedArray", "load", "source", source);
    return result;
  }

  const isBytes = (value) => ArrayBuffer.isView(value) || value instanceof ArrayBuffer || value instanceof SharedArrayBuffer;
  const decoder = new TextDecoder();
  const asText = (source) => (typeof source === "string" ? source : decoder.decode(source));

  class ModuleLoadContext {
    constructor(format, importAttributes, conditions) {
      this.format = format;
      this.importAttributes = importAttributes;
      this.conditions = conditions;
    }
  }

  const forImport = () => ["node", "import", "module-sync", "node-addons"];
  const forRequire = () => ["require", "node", "node-addons", "module-sync"];
  // Those that a hook asks for instead, if it does.
  const changed = (conditions, usual) => (Array.isArray(conditions) && `${conditions}` !== `${usual()}` ? conditions.map(String) : undefined);

  function read(found, path) {
    // Says that it is not there as `fs` does.
    return found ?? [require("fs").readFileSync(path, "utf8"), undefined];
  }

  // The format of what has to be read for that is `null`.
  const formatted = (url, format) => format ?? (/^(?:node|data):/.test(url) ? undefined : null);

  // What was found last for an `import`, which is loaded next.
  let found;

  function place(name, parentURL, importAttributes) {
    const context = { parentURL, importAttributes, conditions: forImport() };
    return run("resolve", name, context, (name, { parentURL, conditions }) => {
      const [url, format] = natives.resolveImport(`${name}`, `${parentURL}`, changed(conditions, forImport));
      return { __proto__: null, url, format: formatted(url, format), importAttributes: undefined };
    }, checkedPlace);
  }

  function loaded(url, { format, importAttributes }) {
    const context = new ModuleLoadContext(format, importAttributes, forImport());
    const result = run("load", url, context, (url, { format, importAttributes }) => {
      const [text, kind] = read(natives.readImport(url, format ?? undefined), natives.urlToPath(url) ?? url);
      natives.checkAttributes(url, kind === "json", keys(importAttributes ?? {}).flatMap((key) => [key, `${importAttributes[key]}`]));
      return { __proto__: null, format: kind, responseURL: url, source: text === null ? null : Buffer.from(text) };
    }, checkedSource);
    return [result.format, result.source == null ? "" : asText(result.source)];
  }

  // How the host and `commonjs.js` ask.
  const asked = {
    // `attributes`: names and values in turn. What a module is known by, if its URL is not enough.
    resolve(name, parentURL, attributes) {
      const wanted = { __proto__: null };
      for (let i = 0; i < attributes.length; i += 2) wanted[attributes[i]] = attributes[i + 1];
      const { url, format, importAttributes = wanted } = place(name, parentURL, wanted);
      if (!URL.canParse(url)) throw assign(fail(TypeError, "ERR_INVALID_URL", "Invalid URL"), { input: url });
      found = { url, format, importAttributes };
      const type = importAttributes?.type;
      return [url, type === undefined || type === "json" ? "" : `${type}`];
    },
    load(url) {
      const [format, text] = loaded(url, found);
      if (!["builtin", "commonjs", "commonjs-typescript", "json", "module", "module-typescript"].includes(format)) {
        throw fail(RangeError, "ERR_UNKNOWN_MODULE_FORMAT", `Unknown module format: ${format} for URL ${url}`);
      }
      return [format, text];
    },
    // For `import.meta.resolve`.
    where(name, parentURL) {
      try {
        return place(name, parentURL, { __proto__: null }).url;
      } catch (error) {
        // It need not be there.
        if (error?.code === "ERR_MODULE_NOT_FOUND" && typeof error.url === "string") return error.url;
        throw error;
      }
    },
    // `find(name, conditions)` is Node's own way: a file or a module of Node.
    required(name, parentURL, find) {
      const context = { parentURL, importAttributes: undefined, conditions: forRequire() };
      const { url, format } = run("resolve", name, context, (name, { conditions }) => {
        const [url, format] = natives.placeOf(find(name, changed(conditions, forRequire)));
        return { __proto__: null, url, format, importAttributes: undefined };
      }, checkedPlace);
      return { url, format, filename: natives.urlToPath(url) ?? url };
    },
    loadRequired({ url, format, filename }) {
      const context = new ModuleLoadContext(format ?? natives.formatOf(filename), undefined, forRequire());
      const result = run("load", url, context, (url, { format }) => {
        if (format === "builtin") return { __proto__: null, source: null, format };
        const path = natives.urlToPath(url) ?? url;
        const [source] = read(natives.readRequired(path), path);
        return { __proto__: null, source, format };
      }, checkedSource);
      return { url, format: result.format, text: result.source == null ? "" : asText(result.source) };
    },
    // The main file: `[filename, url, format, text]`.
    main(filename, url, isImport) {
      if (isImport) {
        const place = run("resolve", url, { parentURL: undefined, importAttributes: { __proto__: null }, conditions: forImport() }, (name) => {
          const [url, format] = natives.resolveImport(`${name}`, "[main]", undefined);
          return { __proto__: null, url, format: formatted(url, format), importAttributes: undefined };
        }, checkedPlace);
        const [format, text] = loaded(place.url, { importAttributes: { __proto__: null }, ...place });
        return [natives.urlToPath(place.url) ?? place.url, place.url, format, text];
      }
      const place = asked.required(filename, undefined, (name) => name);
      const { format, text } = asked.loadRequired(place);
      return [place.filename, place.url, format, text];
    },
  };

  return { registerHooks };
})
