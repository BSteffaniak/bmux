// Node's `vm`: other sets of globals, and scripts that run in them. It protects nobody from a
// script: whatever a context gets from outside leads out of it.
(function (natives, require) {
  "use strict";
  const { refusing, unavailable } = require("internal/stand-ins");
  const { fail, invalidType, described, wantString, wantBoolean, wantInteger, wantObject, wantOneOf } = require("internal/errors");
  const { create, isContext: isKnown, script, function: compile, sourceModule } = natives.vm();
  // With Node's option for modules, `import()` can be answered.
  const modules = sourceModule === undefined ? undefined : require("internal/vm-modules");
  const { isArray } = Array;

  const constants = Object.freeze({
    __proto__: null,
    USE_MAIN_CONTEXT_DEFAULT_LOADER: Symbol("vm_dynamic_import_main_context_default"),
    DONT_CONTEXTIFY: Symbol("vm_context_no_contextify"),
  });
  const { USE_MAIN_CONTEXT_DEFAULT_LOADER, DONT_CONTEXTIFY } = constants;
  const UNNAMED = "evalmachine.<anonymous>";

  function wantOptions(options) {
    if (options === null || typeof options !== "object") throw invalidType("options", "Object", options);
  }
  function wantObjectOf(value) {
    if (value === null || typeof value !== "object") throw invalidType("object", "object", value);
  }
  const optional = (check) => function (options, name, ...rest) {
    if (options[name] !== undefined) check(options[name], `options.${name}`, ...rest);
  };
  const [mayBeString, mayBeBoolean, mayBeInteger] = [wantString, wantBoolean, wantInteger].map(optional);

  // What the loader of modules is told in place of the script's name: see contexts.rs.
  function referrer({ importModuleDynamically: how }, filename) {
    if (how === undefined) return "bmux:vm/imports-nothing";
    if (how === USE_MAIN_CONTEXT_DEFAULT_LOADER) return /^file:/.test(filename) ? filename : require("path").resolve(filename);
    if (typeof how !== "function") throw invalidType("options.importModuleDynamically", "function", how);
    return modules === undefined ? "bmux:vm/imports-itself" : modules.named(filename);
  }

  // The checked options that scripts and functions have.
  function placed(options, unnamed) {
    wantOptions(options);
    const { filename = unnamed, lineOffset = 0, columnOffset = 0, cachedData } = options;
    mayBeString(options, "filename");
    for (const name of ["lineOffset", "columnOffset"]) mayBeInteger(options, name, -(2 ** 31), 2 ** 31 - 1);
    if (cachedData !== undefined && !ArrayBuffer.isView(cachedData)) {
      throw invalidType("options.cachedData", ["Buffer", "TypedArray", "DataView"], cachedData);
    }
    mayBeBoolean(options, "produceCachedData");
    return { filename, lineOffset, columnOffset, cachedData, produce: options.produceCachedData, from: referrer(options, filename), how: options.importModuleDynamically };
  }

  // Compiled code is not given away, and none is taken: it could be anything.
  function tellOfCache(target, { cachedData, produce }) {
    if (cachedData !== undefined) target.cachedDataRejected = true;
    if (produce) target.cachedDataProduced = false;
  }

  function comment(source, name) {
    const mark = `//# ${name}=`;
    const at = source.lastIndexOf(mark);
    if (at < 0) return undefined;
    const [value] = source.slice(at + mark.length).split(/[\n\r\u2028\u2029]/, 1);
    return /^[^\s'"]+\s*$/.test(value) ? value.trim() : undefined;
  }

  const parsing = Symbol("parsing");

  // (Node's has this method further up, too.)
  class ContextifyScript {
    createCachedData() {
      return Buffer.alloc(0);
    }
  }

  class Script extends ContextifyScript {
    #run;
    // `{ target, how }` for the imports of the script, their name, and what compiles it anew.
    #own;
    #from;
    #renamed;
    constructor(code, options = {}) {
      super();
      code = `${code}`;
      if (typeof options === "string") options = { filename: options };
      const at = placed(options, UNNAMED);
      const compiled = (from) => script(code, at.filename, at.lineOffset, at.columnOffset, from, options[parsing]);
      this.#run = compiled(at.from);
      if (modules !== undefined && typeof at.how === "function") {
        this.#own = { target: this, how: at.how };
        this.#from = at.from;
        this.#renamed = compiled;
      }
      tellOfCache(this, at);
      this.sourceURL = comment(code, "sourceURL");
      this.sourceMapURL = comment(code, "sourceMappingURL");
    }
    #runIn(context, options) {
      wantOptions(options);
      mayBeInteger(options, "timeout", 1, 2 ** 32 - 1);
      mayBeBoolean(options, "displayErrors");
      mayBeBoolean(options, "breakOnSigint");
      if (this.#own !== undefined && !modules.claim(context, this.#from, this.#own)) {
        // Another script of that name ran there, and what it left behind still imports.
        this.#from = modules.unique();
        this.#run = this.#renamed(this.#from);
        modules.claim(context, this.#from, this.#own);
      }
      return this.#run(context, options.timeout);
    }
    runInThisContext(options = {}) {
      return this.#runIn(undefined, options);
    }
    runInContext(contextifiedObject, options = {}) {
      wantContext(contextifiedObject);
      return this.#runIn(contextifiedObject, options);
    }
    runInNewContext(contextObject, options = {}) {
      return this.runInContext(createContext(contextObject, contextOptions(options)), options);
    }
  }

  function wantContext(object) {
    if (!isContext(object)) {
      throw fail(TypeError, "ERR_INVALID_ARG_TYPE", `The "contextifiedObject" argument must be an vm.Context. Received ${described(object)}`);
    }
  }

  function isContext(object) {
    wantObjectOf(object);
    return isKnown(object);
  }

  function contextOptions(options) {
    if (typeof options === "string") return {};
    wantOptions(options);
    const { contextName: name, contextOrigin: origin, contextCodeGeneration: codeGeneration, microtaskMode } = options;
    mayBeString(options, "contextName");
    mayBeString(options, "contextOrigin");
    if (codeGeneration !== undefined) {
      wantObject(codeGeneration, "options.contextCodeGeneration");
      for (const kind of ["strings", "wasm"]) {
        if (codeGeneration[kind] !== undefined) wantBoolean(codeGeneration[kind], `options.contextCodeGeneration.${kind}`);
      }
    }
    return { name, origin, codeGeneration, microtaskMode };
  }

  function createContext(contextObject = {}, options = {}) {
    const isPlain = contextObject === DONT_CONTEXTIFY;
    if (!isPlain && isContext(contextObject)) return contextObject;
    wantOptions(options);
    mayBeString(options, "name");
    mayBeString(options, "origin");
    const { codeGeneration = {}, microtaskMode } = options;
    wantObject(codeGeneration, "options.codeGeneration");
    for (const kind of ["strings", "wasm"]) {
      if (codeGeneration[kind] !== undefined) wantBoolean(codeGeneration[kind], `options.codeGeneration.${kind}`);
    }
    wantOneOf(microtaskMode, "options.microtaskMode", ["afterEvaluate", undefined]);
    if (microtaskMode !== undefined) throw unavailable("vm.createContext", " with a microtaskMode");
    referrer(options, "");
    return create(isPlain ? undefined : contextObject, codeGeneration.strings !== false);
  }

  function createScript(code, options) {
    return new Script(code, options);
  }

  function runInContext(code, contextifiedObject, options) {
    wantContext(contextifiedObject);
    if (typeof options === "string") options = { filename: options };
    else if (options === undefined) options = {};
    return createScript(code, { ...options, [parsing]: contextifiedObject }).runInContext(contextifiedObject, options);
  }

  function runInNewContext(code, contextObject, options) {
    if (typeof options === "string") options = { filename: options };
    const context = createContext(contextObject, contextOptions(options ?? {}));
    return runInContext(code, context, options);
  }

  function runInThisContext(code, options) {
    if (typeof options === "string") options = { filename: options };
    return createScript(code, options).runInThisContext(options);
  }

  function wantParameters(params) {
    const seen = new Set();
    params.forEach((name, at) => {
      wantString(name, `params[${at}]`);
      if (!/^[\p{ID_Start}$_][\p{ID_Continue}$\u200c\u200d]*$/u.test(name)) throw new SyntaxError(`'${name}' cannot be the name of a parameter`);
      if (seen.has(name)) throw new SyntaxError(`Two parameters are named '${name}'`);
      seen.add(name);
    });
  }

  function compileFunction(code, params, options = {}) {
    wantString(code, "code");
    if (params !== undefined) {
      if (!isArray(params)) throw invalidType("params", "Array", params);
      wantParameters(params);
    }
    const at = placed(options, "");
    const hasOwn = modules !== undefined && typeof at.how === "function";
    if (hasOwn) at.from = modules.unique();
    const { parsingContext: context, contextExtensions: extensions = [] } = options;
    if (context !== undefined && !(context !== null && typeof context === "object" && isKnown(context))) {
      throw invalidType("options.parsingContext", "Context", context);
    }
    if (!isArray(extensions)) throw invalidType("options.contextExtensions", "Array", extensions);
    extensions.forEach((extension, index) => {
      if (extension === null || typeof extension !== "object") throw invalidType(`options.contextExtensions[${index}]`, "object", extension);
    });
    const name = at.filename || "<anonymous>";
    let made = compile(code, name, at.lineOffset, at.columnOffset, at.from, context, params ?? []);
    if (extensions.length > 0) {
      // The text is a function's body, as was just seen. Each object is around it, the last
      // one closest.
      const head = `(function(){${"with(arguments[0])return function(){".repeat(extensions.length)}return function(${params ?? ""}){`;
      const source = `${head}${code}\n}${"}".repeat(extensions.length)}})`;
      made = script(source, name, at.lineOffset, at.columnOffset - head.length, at.from, context)(context);
      for (const extension of extensions) made = made(extension);
      made = made();
      Object.defineProperty(made, "name", { value: "", configurable: true });
    }
    if (hasOwn) modules.claim(context, at.from, { target: made, how: at.how });
    tellOfCache(made, at);
    return made;
  }

  return {
    Script, createContext, createScript, runInContext, runInNewContext, runInThisContext, isContext, compileFunction,
    measureMemory: refusing("vm.measureMemory", true),
    constants,
    ...modules?.classes,
  };
})
