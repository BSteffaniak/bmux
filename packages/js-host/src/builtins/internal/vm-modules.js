// The modules of `vm`, and what answers `import()` in what `vm` runs. Only with Node's option
// `--experimental-vm-modules`. The engine knows a module by a number: see contexts/modules.rs.
(function (natives, require) {
  "use strict";
  const { described, fail, invalidType, invalidValue, wantString, wantFunction, wantBoolean, wantInteger } = require("internal/errors");
  const engine = natives.vm();
  const { isArray } = Array;

  const status = (rule) => fail(Error, "ERR_VM_MODULE_STATUS", `Module status must ${rule}`);
  const noModule = () => fail(Error, "ERR_VM_MODULE_NOT_MODULE", "Provided module is not an instance of Module");
  const unlinkable = (why) => fail(Error, "ERR_VM_MODULE_LINK_FAILURE", why);

  // What scripts, functions and modules said about their imports, by the names under which the
  // engine asks. What belongs to a context goes with it: its global object is the key.
  const known = new WeakMap();
  let unnamed = 0;
  const OWN = "bmux:vm/own/";
  // Scripts of one name share theirs, so that a script that was compiled is found again.
  const named = (name) => `${OWN}=${name}`;
  const unique = () => `${OWN}${unnamed++}`;

  // `own` is `{ target, how, meta }`. False if the name is taken by another there.
  function claim(context, referrer, own) {
    const global = engine.globalOf(context);
    let all = known.get(global);
    if (all === undefined) known.set(global, all = new Map());
    const other = all.get(referrer);
    if (other !== undefined && other.target !== own.target) return false;
    all.set(referrer, own);
    return true;
  }

  function pairs(list) {
    const all = { __proto__: null };
    for (let at = 0; at < list.length; at += 2) all[list[at]] = list[at + 1];
    return all;
  }

  engine.setImport(async (global, referrer, specifier, attributes) => {
    const own = known.get(global)?.get(referrer);
    if (own?.how === undefined) {
      throw fail(TypeError, "ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING", "A dynamic import callback was not specified.");
    }
    const { how, target } = own;
    const module = await how(specifier, target, pairs(attributes), "evaluation");
    if (require("util").types.isModuleNamespaceObject(module)) return module;
    if (!isModule(module)) throw noModule();
    if (module.status === "errored") throw module.error;
    return module.namespace;
  });
  engine.fillMeta = (global, referrer, meta) => {
    const own = known.get(global)?.get(referrer);
    own?.meta?.(meta, own.target);
  };

  function wantOptions(options) {
    if (options === null || typeof options !== "object") throw invalidType("options", "object", options);
  }

  function wantNear(module, other) {
    if (other.context !== module.context) throw fail(Error, "ERR_VM_MODULE_DIFFERENT_CONTEXT", "Linked modules must use the same context");
  }

  // What the classes below do with the private fields of modules.
  let isModule, numberOf, setNumber, isConnected, connect, linkAll, instantiate;
  let nameless = 0;

  class Module {
    #number;
    #identifier;
    #context;
    // It said what it imports.
    #isConnected = false;
    #isLinking = false;
    // `{ error }` if it could not be linked.
    #failure;

    static {
      isModule = (value) => value !== null && typeof value === "object" && #number in value;
      numberOf = (module) => module.#number;
      setNumber = (module, number) => {
        module.#number = number;
      };
      isConnected = (module) => module.#isConnected;
      connect = (module, imported) => {
        engine.connect(module.#number, imported.map(numberOf));
        module.#isConnected = true;
      };
      linkAll = async (module, linker) => {
        module.#isLinking = true;
        const asked = module.moduleRequests.map(({ specifier, attributes }) => linker(specifier, module, { attributes, assert: attributes }));
        try {
          connect(module, await Promise.all(asked.map(async (one, at) => {
            one = await one;
            if (!isModule(one)) throw noModule();
            wantNear(module, one);
            const { status } = one;
            if (status === "errored") {
              const error = unlinkable(`request for '${module.moduleRequests[at].specifier}' resolved to an errored module`);
              error.cause = one.error;
              throw error;
            }
            if (status === "unlinked") await linkAll(one, linker);
            return one;
          })));
        } catch (error) {
          module.#failure = { error };
          throw error;
        }
      };
      instantiate = (module) => {
        const missing = engine.unconnected(module.#number);
        if (missing) throw unlinkable(`request for '${missing[0]}' can not be resolved on module '${missing[1]}' that is not linked`);
        module.#isLinking = false;
        engine.instantiate(module.#number);
      };
    }

    // `check` looks at the other options before the module gets a name.
    constructor(options, check = undefined) {
      if (new.target === Module) throw new TypeError("Module is not a constructor");
      wantOptions(options);
      const { context, identifier } = options;
      if (context !== undefined) {
        if (context === null || typeof context !== "object") throw invalidType("context", "object", context);
        if (!engine.isContext(context)) throw invalidType("options.context", "vm.Context", context);
      }
      if (identifier !== undefined) wantString(identifier, "options.identifier");
      check?.();
      this.#context = context;
      this.#identifier = identifier ?? `vm:module(${nameless++})`;
    }

    get identifier() {
      return this.#identifier;
    }
    get context() {
      return this.#context;
    }
    get namespace() {
      if (["unlinked", "linking"].includes(this.status) || this.#failure) throw status("not be unlinked or linking");
      return engine.namespace(this.#number);
    }
    get status() {
      if (this.#failure) return "errored";
      const [status] = engine.state(this.#number);
      return status === "unlinked" && this.#isLinking ? "linking" : status;
    }
    get error() {
      if (this.status !== "errored") throw status("be errored");
      return this.#failure ? this.#failure.error : engine.state(this.#number)[1];
    }

    async link(linker) {
      wantFunction(linker, "linker");
      const now = this.status;
      if (now === "linked") throw fail(Error, "ERR_VM_MODULE_ALREADY_LINKED", "Module has already been linked");
      if (now !== "unlinked") throw status("be unlinked");
      await linkAll(this, linker);
      instantiate(this);
    }

    // The same promise each time that it runs or ran.
    evaluate(options = {}) {
      try {
        wantOptions(options);
        const { timeout, breakOnSigint } = options;
        if (timeout !== undefined) wantInteger(timeout, "options.timeout", 1, 2 ** 32 - 1);
        if (breakOnSigint !== undefined) wantBoolean(breakOnSigint, "options.breakOnSigint");
        if (!["linked", "evaluated", "errored"].includes(this.status) || this.#failure) {
          throw status("be one of linked, evaluated, or errored");
        }
        return engine.evaluate(this.#number, timeout);
      } catch (error) {
        return Promise.reject(error);
      }
    }

    [Symbol.for("nodejs.util.inspect.custom")](depth, options, inspect) {
      const Class = this.constructor;
      if (typeof depth === "number" && depth < 0) return `[${Class.name}]`;
      const { status, identifier, context } = this;
      return inspect({ __proto__: Class.prototype, status, identifier, context }, { ...options, customInspect: false });
    }
  }

  class SourceTextModule extends Module {
    #requests;

    constructor(sourceText, options = {}) {
      wantString(sourceText, "sourceText");
      wantOptions(options);
      const { lineOffset = 0, columnOffset = 0, initializeImportMeta: meta, importModuleDynamically: how, cachedData } = options;
      super(options, () => {
        wantInteger(lineOffset, "options.lineOffset", -(2 ** 31), 2 ** 31 - 1);
        wantInteger(columnOffset, "options.columnOffset", -(2 ** 31), 2 ** 31 - 1);
        if (meta !== undefined) wantFunction(meta, "options.initializeImportMeta");
        if (how !== undefined) wantFunction(how, "options.importModuleDynamically");
        if (cachedData !== undefined && !ArrayBuffer.isView(cachedData)) {
          throw invalidType("options.cachedData", ["Buffer", "TypedArray", "DataView"], cachedData);
        }
      });
      const { context, identifier } = this;
      const referrer = unique();
      const number = engine.sourceModule(sourceText, identifier, lineOffset, columnOffset, referrer, context);
      setNumber(this, number);
      claim(context, referrer, { target: this, how, meta });
      const list = engine.requests(number);
      const requests = [];
      for (let at = 0; at < list.length; at += 2) {
        requests.push(Object.freeze({ __proto__: null, specifier: list[at], attributes: Object.freeze(pairs(list[at + 1])), phase: "evaluation" }));
      }
      this.#requests = Object.freeze(requests);
    }

    get moduleRequests() {
      return this.#requests;
    }
    #specifiers;
    get dependencySpecifiers() {
      return this.#specifiers ??= Object.freeze(this.#requests.map(({ specifier }) => specifier));
    }

    linkRequests(modules) {
      if (this.status !== "unlinked") throw status("be unlinked");
      if (!isArray(modules)) throw invalidType("modules", "Array", modules);
      const { length } = this.#requests;
      if (modules.length !== length) {
        throw fail(TypeError, "ERR_MODULE_LINK_MISMATCH", `Expected ${length} modules, got ${modules.length}`);
      }
      for (const one of modules) {
        if (!isModule(one)) throw noModule();
        wantNear(this, one);
      }
      connect(this, modules);
    }

    instantiate() {
      if (this.status !== "unlinked") throw status("be unlinked");
      if (!isConnected(this)) throw unlinkable("module is not linked");
      instantiate(this);
    }

    hasTopLevelAwait() {
      return engine.awaits(numberOf(this));
    }
    hasAsyncGraph() {
      if (["unlinked", "linking"].includes(this.status)) throw status("be instantiated");
      return engine.graphAwaits(numberOf(this));
    }

    // Compiled code is not given away: see `Script`.
    createCachedData() {
      if (["evaluating", "evaluated", "errored"].includes(this.status)) {
        throw fail(Error, "ERR_VM_MODULE_CANNOT_CREATE_CACHED_DATA", "Cached data cannot be created for a module which has been evaluated");
      }
      return Buffer.alloc(0);
    }
  }

  class SyntheticModule extends Module {
    constructor(exportNames, evaluateCallback, options = {}) {
      if (!isArray(exportNames) || exportNames.some((name) => typeof name !== "string")) {
        throw fail(TypeError, "ERR_INVALID_ARG_TYPE", `The "exportNames" argument must be an Array of unique strings. Received ${described(exportNames)}`);
      }
      const seen = new Set();
      for (const name of exportNames) {
        if (seen.has(name)) throw invalidValue(`exportNames.${name}`, name, "is duplicated");
        seen.add(name);
      }
      wantFunction(evaluateCallback, "evaluateCallback");
      super(options);
      const steps = () => {
        Reflect.apply(evaluateCallback, this, []);
      };
      setNumber(this, engine.syntheticModule(exportNames, this.identifier, steps, this.context));
    }

    // It imports nothing.
    link() {}

    setExport(name, value) {
      wantString(name, "name");
      if (!engine.setExport(numberOf(this), name, value)) throw new ReferenceError(`Export '${name}' is not defined in module`);
    }
  }

  return { claim, named, unique, classes: { Module, SourceTextModule, SyntheticModule } };
})
