// What `registerHooks` does; `cases.out` is what Node 24 prints.
import { createRequire, registerHooks } from "node:module";
const require = createRequire(import.meta.url);
const here = new URL("./", import.meta.url).href;
// Paths on Windows look like others.
const slashes = (text) => (process.platform === "win32" ? `${text}`.replaceAll(/\\+(?!")/g, "/") : `${text}`);
const short = (text) => slashes(text).replaceAll(here, "F/").replaceAll(`${slashes(import.meta.dirname)}/`, "D/");
const shown = (value) => short(typeof value === "string" ? value : JSON.stringify(value, (_, inner) => (inner === undefined ? "undefined" : inner)) ?? String(value));
let mark = 0;
async function show(name, hooks, run) {
  const registered = [hooks].flat().map((one) => registerHooks(one));
  try {
    console.log(`${name} => ${shown(await run())}`);
  } catch (error) {
    console.log(`${name} !! ${error?.constructor?.name} ${error?.code} ${short(String(error?.message ?? error)).split("\n")[0]}`);
  }
  for (const one of registered) one.deregister();
}
const load = (name, options) => async () => ({ ...(await import(name, options)) });
const get = (name) => () => require(name);

// A module that is only in a hook.
const virtual = (source, format, resolved = {}) => ({
  resolve: (name, context, next) => (name.startsWith("our:") ? { url: name, shortCircuit: true, ...resolved } : next(name, context)),
  load: (url, context, next) => (url.startsWith("our:") ? { source, format, shortCircuit: true } : next(url, context)),
});
const both = async (name, source, format, resolved) => {
  mark += 1;
  await show(`${name}, require`, virtual(source, format, resolved), get(`our:${mark}/r`));
  await show(`${name}, import`, virtual(source, format, resolved), load(`our:${mark}/i`));
};

console.log("# registering");
for (const hooks of [undefined, null, { resolve: 1 }, { load: "a" }]) {
  try { registerHooks(hooks); } catch (error) { console.log(error.name, error.code, error.message); }
}
const empty = registerHooks({});
console.log(registerHooks.length, registerHooks.name, empty.constructor.name, Object.keys(empty), empty.deregister(), empty.deregister());

console.log("# what hooks see");
const tell = {
  resolve(name, context, next) {
    const result = next(name, context);
    console.log(`  resolve ${short(name)} from ${short(context.parentURL ?? "nowhere")} ${Object.keys(context)} ${context.conditions} ${JSON.stringify(context.importAttributes)}: ${short(result.url)} ${result.format}`);
    return result;
  },
  load(url, context, next) {
    const before = `${context.format} ${Object.keys(context)}`, result = next(url, context);
    console.log(`  load ${short(url)} ${context.constructor.name} ${before}: ${Object.keys(result).sort()} ${result.format} ${result.source?.constructor.name}`);
    return result;
  },
};
for (const name of ["./b.cjs", "./m.mjs", "./j.json", "fs", "node:path", "./t.cts", "./t.mts", "./plainm.js", "./plain.js", "./x.foo", "pkg", "./deep.mjs"]) await show(`require ${name}`, tell, async () => (["fs", "node:path"].includes(name) ? typeof require(name) : require(name)));
for (const name of ["./b.cjs?i", "./m.mjs?i", "./deep.mjs?i", "./plain.js?i", "./plainm.js?i", "fs", "node:path", "./t.cts?i", "./t.mts?i", "pkg", "data:text/javascript,export default 2"]) await show(`import ${name}`, tell, async () => (await import(name)).default !== undefined);
await show("import json", tell, load("./j.json?i", { with: { type: "json" } }));
await show("require.resolve", tell, () => require.resolve("pkg"));
await show("import.meta.resolve", tell, () => import.meta.resolve("pkg"));

console.log("# chains");
const named = (letter, more = {}) => ({
  resolve: (name, context, next) => { console.log(`  ${letter} resolves, sees ${context.seen}`); return next(name, { seen: `${context.seen ?? ""}${letter}` }); },
  load: (url, context, next) => { console.log(`  ${letter} loads, sees ${context.seen}`); return next(url, { ...context, seen: `${context.seen ?? ""}${letter}`, ...more }); },
});
await show("last first", [named("A"), named("B"), named("C")], get("./again.cjs"));
await show("next without context", { resolve: (name, context, next) => next(name), load: (url, context, next) => next(url) }, load("./a.cjs?next"));
await show("the middle one answers", [{ load() { throw new Error("not asked"); } }, { load: () => ({ source: "exports.middle = 1", format: "commonjs", shortCircuit: true }) }, { load: (url, context, next) => ({ ...next(url), more: 1 }) }], async () => (await import("./a.cjs?middle")).default);
const parting = registerHooks({ resolve(name, context, next) { parting.deregister(); console.log("  once"); return next(name, context); } });
require("./parting.cjs");
require("./a.cjs");

console.log("# formats");
await both("commonjs", "module.exports = [1, typeof require('fs').readFile, module.id, module.filename, module.path, __filename, __dirname, require.main === module, module.loaded]", "commonjs");
await both("typescript", "const a: number = 1; exports.a = a", "commonjs-typescript");
await both("typescript module", "const a: number = 1; export default a", "module-typescript");
await both("module", "export default 1; export const b = 2", "module");
await both("resolved format", "export default 1", "module", { format: "commonjs" });
await show("module.exports of a module", virtual("export { a as 'module.exports' }; const a = 5", "module"), get("our:exports"));
await show("import.meta", virtual("export default Object.keys(import.meta).sort().join() + import.meta.url + import.meta.resolve('our:x') + import.meta.resolve('node:fs')", "module"), load("our:meta"));
for (const [kind, source] of Object.entries({ Buffer: Buffer.from("exports.b = 1"), Uint8Array: new TextEncoder().encode("exports.b = 1"), ArrayBuffer: new TextEncoder().encode("exports.b = 1").buffer, "with mark": "\ufeffexports.b = 1", "with program": "#!x\nexports.b = 1" })) await show(kind, virtual(source, "commonjs"), get(`our:${kind}`));
await show("json, import", virtual("[1]", "json"), load("our:json", { with: { type: "json" } }));
await show("json, require", virtual("[1]", "json"), get("our:a.json"));
await show("no format, script", virtual("exports.a = 1", undefined), get("our:nofs"));
await show("no format, module", virtual("export const a = 1", undefined), get("our:nofm"));
await show("unknown format, require", virtual("exports.a = 1", "nonsense"), get("our:unknown"));
await both("extension says other", "exports.a = 1", "commonjs");
await show("node: replaced", { load: (url, context, next) => (url === "node:zlib" ? { source: "exports.fake = 1", format: "commonjs", shortCircuit: true } : next(url, context)) }, get("zlib"));
await show("node: elsewhere", { resolve: (name, context, next) => (name === "os" ? next("./a.cjs", context) : next(name, context)) }, () => [require("os"), typeof require("node:os").cpus]);

console.log("# what modules import by hooks");
const all = { "our:/app/main": "import './part.mjs'; import fs from 'fs'; export { default } from './part.mjs'", "our:/app/part.mjs": "export default import.meta.url", "our:bare": "import 'pkg'", "our:relative": "import './x.mjs'", "our:required": "module.exports = require('pkg')" };
const app = {
  resolve: (name, context, next) => (name.startsWith("our:") || context.parentURL?.startsWith("our:/") && name.startsWith(".") ? { url: new URL(name, context.parentURL).href, shortCircuit: true } : next(name, context)),
  load: (url, context, next) => (url in all ? { source: all[url], format: url === "our:required" ? "commonjs" : "module", shortCircuit: true } : next(url, context)),
};
for (const name of ["our:/app/main", "our:relative"]) await show(name, app, load(name));
await show("our:required", app, get("our:required"));
await show("loaded before", [], load("our:/app/main"));
await show("only load", { load: (url, context, next) => (url === "w:a" ? { source: `export default ${JSON.stringify([context.format, context.importAttributes])}`, format: "module", shortCircuit: true } : next(url, context)) }, load("w:a"));

console.log("# attributes");
const texts = { load: (url, context, next) => (context.importAttributes?.type === "text" ? { source: `export default ${JSON.stringify(String(next(url, { ...context, importAttributes: {}, format: "commonjs" }).source).trim())}`, format: "module", shortCircuit: true } : next(url, context)) };
await show("a type of a hook", texts, load("./x.foo?t", { with: { type: "text" } }));
await show("two types", texts, async () => [(await import("./j.json?2", { with: { type: "text" } })).default, (await import("./j.json?2", { with: { type: "json" } })).default]);
await show("a type of none", texts, load("./m.mjs?none", { with: { type: "other" } }));
await show("given by resolve", { resolve: (name, context, next) => ({ ...next(name, context), importAttributes: { type: "json" } }), load: (url, context, next) => { console.log("  ", context.importAttributes); return next(url, context); } }, load("./j.json?given", { with: { type: "json" } }));

console.log("# other parents and conditions");
await show("parent", { resolve: (name, context, next) => (name === "#own" ? next("./a.cjs", { ...context, parentURL: `${here}deeper/x.cjs` }) : next(name, context)) }, load("#own"));
await show("parent, require", { resolve: (name, context, next) => (name === "#own" ? next("./a.cjs", { ...context, parentURL: `${here}deeper/x.cjs` }) : next(name, context)) }, get("#own"));
await show("conditions, require", { resolve: (name, context, next) => next(name, { ...context, conditions: ["mine"] }) }, () => require.resolve("pkg"));

console.log("# loading in hooks");
let helped = 0;
const helping = {
  resolve(name, context, next) {
    if (name === "helped") { helped += 1; return next(`./a.cjs?${createHelper()}`, context); }
    return next(name, context);
  },
};
const createHelper = () => { const own = registered; registered = undefined; own?.deregister(); return require("./helper.cjs").helper; };
let registered = registerHooks(helping);
console.log(shown((await import("helped")).default), helped);

console.log("# failures");
const one = async (name, hooks) => { mark += 1; await show(`${name}, require`, hooks, get(`our:${mark}`)); await show(`${name}, import`, hooks, load(`our:${mark}`)); };
let count = 0;
const answers = (resolved, loaded = { source: "", format: "module", shortCircuit: true }) => ({ resolve: () => resolved, load: () => loaded });
for (const [name, resolved] of Object.entries({ nothing: undefined, null: null, empty: {}, "no url": { shortCircuit: true }, "url 5": { url: 5, shortCircuit: true }, "format 5": { url: "our:f", format: 5, shortCircuit: true }, "no shortCircuit": { url: "our:f" }, "shortCircuit false": { url: "our:f", shortCircuit: false }, promise: Promise.resolve({ url: "our:f" }) })) await one(`resolve gives ${name}`, answers(resolved));
for (const [name, loaded] of Object.entries({ nothing: undefined, empty: {}, "no source": { format: "module", shortCircuit: true }, "source 5": { format: "module", source: 5, shortCircuit: true }, "source null": { format: "module", source: null, shortCircuit: true }, "format null": { format: null, source: "", shortCircuit: true }, "no shortCircuit": { format: "module", source: "" } })) await one(`load gives ${name}`, { resolve: () => ({ url: `our:load${count++}`, shortCircuit: true }), load: () => loaded });
for (const [name, value] of Object.entries({ error: new RangeError("mine"), null: null })) await one(`throws ${name}`, { resolve() { throw value; } });
await show("unknown format", virtual("1", "nonsense"), load("our:fu"));
await show("no format", virtual("1", undefined), load("our:fn"));
await show("no such built-in module", virtual("1", "builtin"), load("our:fb"));
await show("no URL", { resolve: () => ({ url: "no url", shortCircuit: true }) }, load("our:nu"));
await show("https", { resolve: (name, context, next) => next(name, context) }, load("https://localhost/a.mjs"));
await show("nowhere", tell, get("./nowhere.cjs"));
await show("nowhere, import", tell, load("./nowhere.cjs"));
await show("nowhere, load", { resolve: () => ({ url: `${here}nowhere.mjs`, shortCircuit: true }) }, load("our:n1"));
await show("nowhere, load, require", { resolve: () => ({ url: `${here}nowhere.mjs`, shortCircuit: true }) }, get("our:n2"));
await show("import.meta.resolve nowhere", { resolve: (name, context, next) => next(name, context) }, () => import.meta.resolve("./nowhere.mjs"));
await show("require.resolve nowhere", { resolve: (name, context, next) => next(name, context) }, () => require.resolve("./nowhere.mjs"));
await show("throws in the module", virtual("throw new RangeError('x')", "commonjs"), get("our:throws"));
await show("and works later", virtual("exports.now = 1", "commonjs"), get("our:throws"));
await show("syntax", virtual("a b", "module"), async () => { try { await import("our:syntax"); } catch (error) { return error.name; } });
console.log(Object.keys(require.cache).filter((name) => name.startsWith("our:")).join(" "));
