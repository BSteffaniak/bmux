// `registerHooks` of Node's `module`: functions that a script puts between the names of modules
// and their sources, in the thread that loads them. The host (hooks.rs) and `commonjs.js` ask here
// only while there are any.
(function (natives, require, process) {
  "use strict";
  const { fail, described, invalidType } = require("internal/errors");
  const { Buffer } = require("buffer");
  const { assign, defineProperty, getOwnPropertyDescriptor, hasOwn, keys } = Object;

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
      unused();
    }
  }

  // Nobody is asked any more if there is nobody left.
  function unused() {
    if (registered.size === 0 && mocks.size === 0 && thread === undefined) natives.setModuleHooks(undefined);
  }

  function registerHooks(hooks) {
    const { resolve, load } = hooks;
    if (resolve !== undefined && typeof resolve !== "function") throw invalidType("hooks.resolve", "function", resolve);
    if (load !== undefined && typeof load !== "function") throw invalidType("hooks.load", "function", load);
    const one = new ModuleHooks(resolve, load);
    registered.set(one, 0);
    natives.setModuleHooks(asked);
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

  const forImport = () => ["node", "import", "module-sync", "node-addons", ...natives.conditions()];
  const forRequire = () => ["require", "node", "node-addons", ...natives.conditions(), "module-sync"];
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
    return run("resolve", name, context, placeInThread, checkedPlace);
  }
  function placeByHost(name, { parentURL, conditions }) {
    const [url, format] = natives.resolveImport(`${name}`, `${parentURL ?? "[main]"}`, changed(conditions, forImport));
    return { __proto__: null, url, format: formatted(url, format), importAttributes: undefined };
  }

  function loaded(url, { format, importAttributes }) {
    const context = new ModuleLoadContext(format, importAttributes, forImport());
    const result = run("load", url, context, sourceInThread, checkedSource);
    return [result.format, result.source == null ? "" : asText(result.source)];
  }

  function sourceByHost(url, { format, importAttributes }) {
    const [text, kind] = read(natives.readImport(url, format ?? undefined), natives.urlToPath(url) ?? url);
    natives.checkAttributes(url, kind === "json", keys(importAttributes ?? {}).flatMap((key) => [key, `${importAttributes[key]}`]));
    return { __proto__: null, format: kind, responseURL: url, source: text === null ? null : Buffer.from(text) };
  }

  // --- Hooks in a thread of their own (hooks-thread.js) ------------------------------------------

  let thread;
  function started() {
    if (thread !== undefined) return thread;
    const { MessageChannel, Worker } = require("worker_threads");
    const { port1, port2 } = new MessageChannel();
    const state = new Int32Array(new SharedArrayBuffer(4));
    const worker = new Worker(natives.hooksThread, { workerData: { port: port2, state }, transferList: [port2], execArgv: natives.conditions().map((one) => `--conditions=${one}`) });
    // Nobody waits for its end.
    worker.unref();
    thread = { port: port1, state, worker, asked: 0 };
    natives.setModuleHooks(asked);
    return thread;
  }

  // Asks the thread and waits for its answer.
  function ask(question, moved = []) {
    const { receiveMessageOnPort } = require("worker_threads");
    const { port, state, worker } = started();
    port.postMessage([++thread.asked, ...question], moved);
    for (let isOver = false; ;) {
      const seen = Atomics.load(state, 0);
      const letter = receiveMessageOnPort(port);
      if (letter !== undefined) {
        worker[natives.hooksThread]();
        const [kind, value] = letter.message;
        if (kind === "exit") process.exit(value);
        if (kind) return value;
        throw require("internal/sent-errors").told(value);
      }
      if (isOver) throw fail(Error, "ERR_WORKER_NOT_RUNNING", "The thread of the module hooks has ended");
      isOver = Atomics.wait(state, 0, seen, 200) === "timed-out" && worker[natives.hooksThread]();
    }
  }

  function placeInThread(name, context) {
    if (thread === undefined) return placeByHost(name, context);
    const { parentURL, importAttributes, conditions } = context;
    return { __proto__: null, ...ask(["resolve", `${name}`, { conditions, importAttributes: { ...importAttributes }, parentURL }]) };
  }
  function sourceInThread(url, context) {
    if (thread === undefined) return sourceByHost(url, context);
    const { format, importAttributes } = context;
    const result = ask(["load", url, { format, importAttributes: { ...importAttributes } }]);
    if (result.source == null && result.format === "commonjs") return sourceByHost(url, result);
    if (result.source == null && result.format !== "builtin") throw wrong("string, array buffer, or typed array", "load", "source", result.source);
    return { __proto__: null, format: result.format, responseURL: url, source: result.source };
  }

  function register(name, parentURL = undefined, options = undefined) {
    if (parentURL !== null && typeof parentURL === "object" && !(parentURL instanceof URL)) [options, parentURL] = [parentURL, parentURL.parentURL];
    ask(["register", `${name}`, `${parentURL ?? "data:"}`, options?.data], options?.transferList);
  }

  // --- Mocks of `node:test` ----------------------------------------------------------------------

  // By the URLs of what they stand for.
  const mocks = new Map();
  // The key of the global function that gives a mocked module its values, by its URL.
  const VALUES = Symbol.for("bmux.js.mocked");
  const mocked = new Map();

  class ModuleMock {
    // `named` has the exports with names, and `hasDefault` says whether `byDefault` is one, too.
    constructor(url, isModule, { named, hasDefault, byDefault, isCached }) {
      assign(this, { url, isModule, named, hasDefault, byDefault, isCached, uses: 0 });
      mocks.set(url, this);
      natives.setModuleHooks(asked);
    }
    restore() {
      if (mocks.get(this.url) !== this) return;
      mocks.delete(this.url);
      unused();
    }
    // The URL for the next `import`.
    next() {
      const url = new URL(this.url);
      url.searchParams.set("node-test-mock", `${this.id ??= ModuleMock.made++}${this.isCached ? "" : `-${this.uses++}`}`);
      mocked.set(url.href, this);
      return url.href;
    }
    // What `require` gives.
    exports() {
      if (this.isCached && this.required) return this.required.exports;
      const exports = this.hasDefault ? this.byDefault : {};
      const names = keys(this.named);
      if (names.length > 0 && (exports === null || typeof exports !== "object")) throw new Error("Cannot create mock because named exports cannot be applied to the provided default export.");
      for (const name of names) defineProperty(exports, name, getOwnPropertyDescriptor(this.named, name));
      this.required = { exports };
      return exports;
    }
    // The code for `import`.
    source(url) {
      const names = keys(this.named).filter((name) => name !== "default");
      if (this.hasDefault || !this.isModule) names.push("default");
      if (!this.isModule) names.push("module.exports");
      if (!hasOwn(globalThis, VALUES)) {
        const value = (url) => {
          const mock = mocked.get(url);
          mocked.delete(url);
          return mock.values();
        };
        defineProperty(globalThis, VALUES, { value, configurable: true });
      }
      const all = names.map((name, at) => [`v${at}`, JSON.stringify(name)]);
      return `const all = globalThis[Symbol.for("bmux.js.mocked")](${JSON.stringify(url)});
${all.map(([own, name]) => `const ${own} = all[${name}];\n`).join("")}export { ${all.map((pair) => pair.join(" as ")).join(", ")} };`;
    }
    values() {
      const values = { __proto__: null };
      const from = this.isModule ? this.named : this.exports();
      for (const name of keys(this.named)) values[name] = from[name];
      if (this.isModule) values.default = this.byDefault;
      else values.default = values["module.exports"] = from;
      return values;
    }
  }
  ModuleMock.made = 0;

  // `parentURL` is the script that names the module.
  function mockModule(name, parentURL, how) {
    const { url, format } = placeByHost(name, { parentURL });
    if (mocks.has(url)) throw fail(Error, "ERR_INVALID_STATE", `Invalid state: Cannot mock '${url}'. The module is already mocked.`);
    const kind = url.startsWith("node:") ? "builtin" : format ?? natives.readImport(url, undefined)?.[1];
    return new ModuleMock(url, !["builtin", "commonjs", "commonjs-typescript", "json"].includes(kind), how);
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
      const mock = mocks.get(url);
      if (mock !== undefined) return [mock.next(), ""];
      const type = importAttributes?.type;
      return [url, type === undefined || type === "json" ? "" : `${type}`];
    },
    load(url) {
      if (mocked.has(url)) return ["module", mocked.get(url).source(url)];
      const [format, text] = loaded(url, found);
      if (!["builtin", "commonjs", "commonjs-typescript", "json", "module", "module-typescript"].includes(format)) {
        throw fail(RangeError, "ERR_UNKNOWN_MODULE_FORMAT", `Unknown module format: ${format} for URL ${url}`);
      }
      return [format, text];
    },
    // For `import.meta.resolve`.
    where(name, parentURL) {
      try {
        const { url } = place(name, parentURL, { __proto__: null });
        return mocks.get(url)?.next() ?? url;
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
      return { url, format, filename: natives.urlToPath(url) ?? url, mock: mocks.get(url) };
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
        const place = run("resolve", url, { parentURL: undefined, importAttributes: { __proto__: null }, conditions: forImport() }, placeInThread, checkedPlace);
        const [format, text] = loaded(place.url, { importAttributes: { __proto__: null }, ...place });
        return [natives.urlToPath(place.url) ?? place.url, place.url, format, text];
      }
      const place = asked.required(filename, undefined, (name) => name);
      const { format, text } = asked.loadRequired(place);
      return [place.filename, place.url, format, text];
    },
  };

  const crossing = () => require("internal/messages").cross();
  return { crossing, isBytes, mockModule, placeByHost, register, registerHooks, sourceByHost };
})
