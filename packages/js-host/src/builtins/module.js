// Node's `module`: the class of the loader (commonjs.js) with the functions around it.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, invalidValue, wantBoolean, wantOneOf, wantString } = require("internal/errors");
  const { Module, createRequire } = natives.loader();

  Module.registerHooks = function (hooks) { return require("internal/module-hooks").registerHooks(hooks); };
  Object.defineProperty(Module.registerHooks, "name", { value: "registerHooks" });
  Module.register = function register(name, parentURL = undefined, options = undefined) { require("internal/module-hooks").register(name, parentURL, options); };
  Module.builtinModules = Object.freeze(natives.moduleNames());
  Module.isBuiltin = function isBuiltin(name) { return typeof name === "string" && natives.isBuiltin(name); };
  Module.createRequire = function (filename) {
    let path;
    if (filename instanceof URL || (typeof filename === "string" && filename.startsWith("file:"))) path = natives.urlToPath(`${filename}`);
    else if (typeof filename === "string" && require("path").isAbsolute(filename)) path = filename;
    if (path === undefined) throw invalidValue("filename", filename, "must be a file URL object, file URL string, or absolute path string");
    return createRequire(path);
  };
  Module._initPaths = function () {};
  Module._preloadModules = function () {};
  Module._debug = require("util").debuglog("module");
  Module._pathCache = { __proto__: null };
  Module.globalPaths = [];
  Module.syncBuiltinESMExports = function syncBuiltinESMExports() {};
  Module.findPackageJSON = function findPackageJSON(specifier, base) {
    const path = require("path");
    let from = `${specifier}`;
    const asPath = (value) => (value.startsWith("file:") ? natives.urlToPath(value) : value);
    if (/^(?:\.\.?(?:\/|$)|\/|file:)/.test(from)) from = path.resolve(base === undefined ? process.cwd() : path.dirname(asPath(`${base}`)), asPath(from));
    else {
      if (base === undefined) throw invalidValue("base", base, "is needed for a package");
      const [, name] = /^((?:@[^/]+\/)?[^/]+)/.exec(from);
      for (const directory of Module._nodeModulePaths(path.dirname(asPath(`${base}`)))) {
        const file = path.join(directory, name, "package.json");
        if (natives.isFile(file)) return file;
      }
      return undefined;
    }
    for (let directory = from; ; directory = path.dirname(directory)) {
      const file = path.join(directory, "package.json");
      if (natives.isFile(file)) return file;
      if (directory === path.dirname(directory)) return undefined;
    }
  };

  Module.stripTypeScriptTypes = function stripTypeScriptTypes(code, options = { __proto__: null }) {
    wantString(code, "code");
    if (options === null || typeof options !== "object") throw invalidType("options", "object", options);
    const { mode = "strip", sourceUrl = "", sourceMap = false } = options;
    wantOneOf(mode, "options.mode", ["strip", "transform"]);
    wantString(sourceUrl, "options.sourceUrl");
    wantBoolean(sourceMap, "options.sourceMap");
    if (sourceMap && mode === "strip") throw invalidValue("options.sourceMap", sourceMap, "must be one of: false, undefined");
    if (sourceMap) throw fail(Error, "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", "Source maps are not made here. Lines stay where they are, and columns up to the first enum or the like");
    const [javascript, isChanged] = natives.eraseTypes(code);
    if (isChanged && mode === "strip") {
      throw fail(SyntaxError, "ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX", "TypeScript that stands for code (an enum, a namespace, a parameter property, import =, export =) and decorators are not supported in strip-only mode");
    }
    return sourceUrl === "" ? javascript : `${javascript}\n\n//# sourceURL=${sourceUrl}`;
  };

  // Compiled code is not kept between runs.
  Module.constants = Object.freeze({ __proto__: null, compileCacheStatus: Object.freeze({ __proto__: null, FAILED: 0, ENABLED: 1, ALREADY_ENABLED: 2, DISABLED: 3 }) });
  Module.enableCompileCache = function enableCompileCache() { return { status: 3 }; };
  Module.getCompileCacheDir = function getCompileCacheDir() { return undefined; };
  Module.flushCompileCache = function flushCompileCache() {};
  const { SourceMap, findSourceMap } = require("internal/source-maps");
  Module.SourceMap = SourceMap;
  Module.findSourceMap = findSourceMap;
  Module.getSourceMapsSupport = function getSourceMapsSupport() {
    const [enabled, nodeModules, generatedCode] = natives.sourceMapsSupport();
    return Object.freeze({ __proto__: null, enabled, nodeModules, generatedCode });
  };
  Module.setSourceMapsSupport = function setSourceMapsSupport(enabled, options = { __proto__: null }) {
    wantBoolean(enabled, "enabled");
    if (options === null || typeof options !== "object") throw invalidType("options", "object", options);
    const { nodeModules = false, generatedCode = false } = options;
    wantBoolean(nodeModules, "options.nodeModules");
    wantBoolean(generatedCode, "options.generatedCode");
    natives.supportSourceMaps(enabled, nodeModules, generatedCode);
  };

  const wrapper = ["(function (exports, require, module, __filename, __dirname) { ", "\n});"];
  Module.wrapper = wrapper;
  Module.wrap = function (script) {
    wantString(script, "script");
    return wrapper[0] + script + wrapper[1];
  };
  return Module;
})
