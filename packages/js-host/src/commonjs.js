// CommonJS: `module`, `require` and the cache of what was required, by the rules of Node's
// lib/internal/modules/cjs/loader.js (MIT licensed, © Node.js contributors). `(natives, process)`
// is called once, before any CommonJS module; `natives` are the functions of commonjs.rs. Returns
// the functions the host calls.
(function (natives, process) {
  "use strict";
  const { resolve, directories, directory, isBuiltin, builtin, compile, compileText, json, run, runModule, failure, wasInterrupted, compileGiven, givenJson, placeOf, urlToPath } = natives;
  // Built-ins as they are now: scripts may replace them later.
  const { create, defineProperty, hasOwn } = Object;
  const { isArray } = Array;
  const { max } = Math;
  const windows = process.platform === "win32";
  const uncurry = Function.prototype.bind.bind(Function.prototype.call);
  const [indexOf, splice, includes] = [Array.prototype.indexOf, Array.prototype.splice, Array.prototype.includes].map((method) => uncurry(method));
  const [lastIndexOf, slice] = [String.prototype.lastIndexOf, String.prototype.slice].map((method) => uncurry(method));
  const hidden = (object, name, value) => defineProperty(object, name, { value, writable: true, enumerable: false, configurable: true });

  const parents = Symbol("parent");
  // What hooks said of a module that is about to run: `{ url, format, text }`.
  const given = Symbol("given");
  // How they are asked (`asked` in builtins/internal/module-hooks.js), while there are any.
  let hooks;

  function Module(id = "", parent) {
    this.id = id;
    this.path = directory(id);
    this.exports = {};
    hidden(this, parents, parent);
    adopt(parent, this, false);
    this.filename = null;
    this.loaded = false;
    this.children = [];
  }
  Module._cache = { __proto__: null };
  Module._extensions = { __proto__: null };
  Module.Module = Module;

  function adopt(parent, child, known) {
    const children = parent?.children;
    if (isArray(children) && !(known && includes(children, child))) children[children.length] = child;
  }

  function received(value) {
    if (value == null) return `Received ${value}`;
    if (typeof value === "function") return `Received function ${value.name}`;
    if (typeof value === "object") return value.constructor?.name ? `Received an instance of ${value.constructor.name}` : "Received an object";
    return `Received type ${typeof value} (${typeof value === "string" ? `'${value}'` : String(value)})`;
  }
  function wantString(value, name) {
    if (typeof value !== "string") throw failure("TypeError", "ERR_INVALID_ARG_TYPE", `The "${name}" argument must be of type string. ${received(value)}`);
  }

  // Node takes a `Set` of them, and hooks give a list. Nothing stands for the usual ones.
  function listed(conditions) {
    if (conditions == null || isArray(conditions)) return conditions ?? undefined;
    if (typeof conditions.has !== "function") throw new TypeError("conditions.has is not a function");
    return [...conditions];
  }

  // The file or built-in module that `request` names in the module `parent`.
  Module._resolveFilename = function (request, parent, isMain, options) {
    wantString(request, "request");
    const missing = (error) => {
      if (error?.code !== "MODULE_NOT_FOUND") return error;
      const stack = [];
      for (let module = parent; module; module = module[parents]) stack[stack.length] = module.filename || module.id;
      let message = `Cannot find module '${request}'`;
      if (stack.length > 0) {
        message += "\nRequire stack:";
        for (let i = 0; i < stack.length; i++) message += `\n- ${stack[i]}`;
      }
      const found = failure("Error", "MODULE_NOT_FOUND", message);
      found.requireStack = stack;
      return found;
    };
    const conditions = listed(options?.conditions);
    let from = options?.paths;
    if (from === undefined) {
      try {
        return resolve(request, parent?.filename ?? "", conditions);
      } catch (error) {
        throw missing(error);
      }
    }
    if (!isArray(from)) throw failure("TypeError", "ERR_INVALID_ARG_VALUE", `The property 'options.paths' is invalid. ${received(from)}`);
    let last = failure("Error", "MODULE_NOT_FOUND", "");
    for (let i = 0; i < from.length; i++) {
      try {
        return resolve(request, `${from[i]}/noop.js`, conditions);
      } catch (error) {
        last = error;
        if (error?.code !== "MODULE_NOT_FOUND") break;
      }
    }
    throw missing(last);
  };

  Module._nodeModulePaths = (from) => directories(`${from}/noop.js`);
  Module._resolveLookupPaths = function (request, parent) {
    if (isBuiltin(request)) return null;
    if ((windows ? /^\.\.?(?:[\\/]|$)/ : /^\.\.?(?:\/|$)/).test(request)) return [parent?.filename ? directory(parent.filename) : "."];
    return parent?.paths ?? [];
  };

  Module._load = function (request, parent, isMain) {
    if (hooks !== undefined) return loadHooked(request, parent, isMain);
    const filename = Module._resolveFilename(request, parent, isMain);
    return loadFile(filename, parent);
  };

  function placeByHooks(asked, request, parent, isMain, options) {
    const own = parent?.filename ? placeOf(parent.filename)[0] : undefined;
    return asked.required(request, own, (name, conditions) => {
      if (conditions !== undefined) options = { ...options, conditions };
      return Module._resolveFilename(name, parent, isMain, options);
    });
  }

  function loadHooked(request, parent, isMain) {
    // They go on for this module if they end while it is being found.
    const asked = hooks;
    const place = placeByHooks(asked, request, parent, isMain);
    const { filename, mock } = place;
    if (mock !== undefined) return mock.exports();
    if (Module._cache[filename] !== undefined) return loadFile(filename, parent);
    const loaded = asked.loadRequired(place);
    if (loaded.format === "builtin" && isBuiltin(filename)) return builtin(filename);
    return loadFile(filename, parent, loaded);
  }

  // Runs what hooks gave for a file.
  function runGiven(module, filename, { url, format, text }) {
    if (format === "json") {
      module.exports = givenJson(filename, text);
      return;
    }
    if (format === "commonjs" && module._compile !== compileModule) {
      module._compile(text, filename);
      return;
    }
    const body = compileGiven(filename, url, format ?? "", text);
    if (body !== undefined) execute(module, filename, body);
    else module.exports = moduleExports(runModule(filename, module[parents]?.filename ?? filename, url), filename, url);
  }

  // `said`: what hooks said of it, or `true` if it is a script whatever its name says.
  function loadFile(filename, parent, said) {
    const cached = Module._cache[filename];
    if (cached !== undefined && !(cached.loaded === false && wasInterrupted(filename))) {
      adopt(parent, cached, true);
      return cached.exports;
    }
    if (said === undefined && isBuiltin(filename)) return builtin(filename);
    const module = new Module(filename, parent);
    if (said !== undefined) hidden(module, given, said);
    start(module, () => module.load(filename));
    return module.exports;
  }

  // A module that throws is as if it had never been required.
  function start(module, load) {
    Module._cache[module.filename ?? module.id] = module;
    let done = false;
    try {
      load();
      done = true;
    } finally {
      if (!done) {
        delete Module._cache[module.filename ?? module.id];
        const siblings = module[parents]?.children;
        const at = isArray(siblings) ? indexOf(siblings, module) : -1;
        if (at !== -1) splice(siblings, at, 1);
      }
    }
  }

  function locate(module, filename) {
    module.filename = filename;
    module.paths = directories(filename);
  }

  Module.prototype.load = function (filename) {
    locate(this, filename);
    // The longest extension that is known, as in `a.test.js`.
    const start = lastIndexOf(filename, "/");
    const name = slice(filename, (windows ? max(start, lastIndexOf(filename, "\\")) : start) + 1);
    let known = ".js";
    for (let at = name.indexOf(".", 1); at !== -1; at = name.indexOf(".", at + 1)) {
      const extension = slice(name, at);
      if (typeof Module._extensions[extension] === "function" && this[given] !== true) {
        known = extension;
        break;
      }
    }
    Module._extensions[known](this, filename);
    this.loaded = true;
  };

  Module.prototype.require = function (id) {
    wantString(id, "id");
    if (id === "") throw failure("TypeError", "ERR_INVALID_ARG_VALUE", "The argument 'id' must be a non-empty string. Received ''");
    return Module._load(id, this, false);
  };

  Module.prototype._compile = function (content, filename) {
    return execute(this, filename, compileText(`${content}`, filename));
  };
  const compileModule = Module.prototype._compile;

  defineProperty(Module.prototype, "parent", {
    get() { return this[parents]; },
    set(value) { this[parents] = value; },
    configurable: true,
  });
  defineProperty(Module.prototype, "isPreloading", { get() { return false; }, configurable: true });

  function execute(module, filename, body) {
    return run(filename, body, module.exports, makeRequire(module), module, directory(filename));
  }

  function makeRequire(module) {
    function require(path) {
      return module.require(path);
    }
    require.resolve = function resolve(request, options) {
      wantString(request, "request");
      if (hooks !== undefined) return placeByHooks(hooks, request, module, false, options).filename;
      return Module._resolveFilename(request, module, false, options);
    };
    require.resolve.paths = function paths(request) {
      wantString(request, "request");
      return Module._resolveLookupPaths(request, module);
    };
    require.main = main;
    require.extensions = Module._extensions;
    require.cache = Module._cache;
    return require;
  }

  const isGiven = (module) => typeof module[given] === "object";
  Module._extensions[".js"] = function (module, filename) {
    if (isGiven(module)) return runGiven(module, filename, module[given]);
    const body = compile(filename);
    if (body !== undefined) execute(module, filename, body);
    else module.exports = moduleExports(runModule(filename, module[parents]?.filename ?? filename), filename);
  };
  Module._extensions[".json"] = function (module, filename) {
    module.exports = isGiven(module) ? givenJson(filename, module[given].text) : json(filename);
  };
  Module._extensions[".node"] = function (module, filename) {
    throw failure("Error", "ERR_DLOPEN_FAILED", `Native code cannot be loaded: '${filename}'`);
  };

  // What `require` returns for an ES module: its namespace, or what it exports for this.
  function moduleExports(namespace, filename, url) {
    if (hasOwn(namespace, "module.exports")) return namespace["module.exports"];
    if (hasOwn(namespace, "default") && !hasOwn(namespace, "__esModule")) return runModule(filename, undefined, url);
    return namespace;
  }

  let main;
  function newMain(filename) {
    main = new Module(filename, null);
    main.id = ".";
    // Assigning would look for a setter, and so complete `process` (builtins/process.js).
    defineProperty(process, "mainModule", { value: main, writable: true, enumerable: true, configurable: true });
    return main;
  }

  return {
    __proto__: null,
    Module,
    // Runs the main file, whose code is compiled.
    runMain(filename, body) {
      const module = newMain(filename);
      locate(module, filename);
      start(module, () => execute(module, filename, body));
      module.loaded = true;
    },
    // The main file ran before this script was needed.
    adoptMain(filename, exports) {
      const module = newMain(filename);
      module.exports = exports;
      module.loaded = true;
      locate(module, filename);
      Module._cache[filename] = module;
    },
    setHooks(asked) {
      hooks = asked;
    },
    // For Node's `module`.
    parts() {
      return {
        Module,
        createRequire(filename) {
          const module = new Module(filename, undefined);
          locate(module, filename);
          return makeRequire(module);
        },
      };
    },
    // What modules of the code on the command line have as parameters.
    evaluated(filename) {
      const module = new Module(filename.slice(filename.lastIndexOf("[")), undefined);
      locate(module, filename);
      return { exports: module.exports, module, require: makeRequire(module), __filename: module.id, __dirname: "." };
    },
    // The values of the exports that an `import` of the file sees, `names` after the two that
    // are always there.
    importValues(filename, names) {
      const exports = loadFile(filename, undefined, hooks === undefined ? undefined : true);
      const values = [exports, exports];
      const some = exports !== null && (typeof exports === "object" || typeof exports === "function");
      for (let i = 0; i < names.length; i++) {
        let value;
        try {
          if (some && hasOwn(exports, names[i])) value = exports[names[i]];
        } catch {
          // A getter that throws: undefined, as in Node.
        }
        values[i + 2] = value;
      }
      return values;
    },
  };
})
