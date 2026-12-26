// CommonJS: `require`, `module`, the cache, cycles, errors, and ES modules on both sides.
const { sep } = require("path");
const path = (text) => String(text).replaceAll(__dirname, "").replaceAll("file://", "").replaceAll(sep, "/");
const attempt = (name, f) => {
  try {
    console.log(name, f());
  } catch (error) {
    console.log(name, error.name, error.code);
  }
};

// What a module has.
console.log(typeof require, typeof exports, this === module.exports, exports === module.exports, arguments.length);
console.log(path(__filename), path(module.filename), module.id, module.loaded, module.children.length, module.parent);
console.log(module.paths[0] === `${__dirname}${sep}node_modules`, path(module.paths.at(-1)).replace(/^[A-Z]:/, ""));
console.log(require.main === module, process.mainModule === module, Object.keys(require).join(), Object.keys(require.extensions).join());
var local = 1;
console.log(globalThis.local, sloppy());
function sloppy() { return typeof this; }

// Files and packages.
console.log(require("./lib/own"), require("./lib/own.js") === require("#own"), require("app") === require("#own"));
console.log(require("./lib"), require("./lib/data"), require("./lib/data.json") === require("./lib/data"));
console.log(require("plain"), require("plain/package.json").version, require("./lib/unusual.ending"));
console.log(path(require.resolve("plain")), require.resolve("fs"), require.resolve("node:fs"), path(require.resolve("plain", { paths: [`${__dirname}/lib`] })));
console.log(path(require.resolve.paths("x")[0]), path(require.resolve.paths("./x")), require.resolve.paths("fs"));

// Cycles see what is there so far.
const a = require("./lib/cycle-a");
console.log(a, require("./lib/cycle-b"));

// The cache.
const own = require("./lib/own");
const file = require.resolve("./lib/own");
console.log(require.cache[file].exports === own, require.cache[file].loaded, module.children.includes(require.cache[file]));
delete require.cache[file];
console.log(require("./lib/own") === own, globalThis.owns);
require.cache[file] = { exports: "replaced" };
console.log(require("./lib/own"));

// Errors.
for (const name of ["nowhere", "./nowhere", "plain/nowhere", "node:nowhere", "", 5, undefined, "#none", "app/none", "./lib/broken.json", "./lib/broken.js", "dual/hidden"]) {
  attempt(JSON.stringify(name), () => require(name));
}
try {
  require("./lib/needs-missing");
} catch (error) {
  console.log(path(error.message), error.requireStack.map(path));
}
for (let i = 0; i < 2; i++) attempt("throws", () => require("throws"));
console.log(globalThis.thrown);

// ES modules.
console.log(require("esm"), require("esm").__esModule, require("esm") === require("esm"));
console.log(require("esm-named"), require("only-esm"), require("./lib/value.mjs"));
console.log(require("./lib/unsaid-module"));
attempt("await", () => require("./lib/waits.mjs"));
attempt("needs await", () => require("./lib/needs-waits.mjs"));
attempt("cycle", () => require("./lib/imports-main.mjs"));
for (let i = 0; i < 2; i++) attempt("esm throws", () => require("./lib/throws.mjs"));
console.log(globalThis.ran);

// A module by hand.
const Module = module.constructor;
const made = new Module("made", module);
made._compile("exports.where = [__filename, __dirname]", "/made/up.js");
console.log(made.exports, made.id, module.children.includes(made));
require.extensions[".text"] = (module, filename) => { module.exports = `text of ${path(filename)}`; };
console.log(require("./lib/note.text"));

// `import` of ES modules and of CommonJS.
import("./imports.mjs").then(() => console.log("imported", module.loaded));
console.log("end");
