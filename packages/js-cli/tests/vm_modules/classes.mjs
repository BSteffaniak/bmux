// What the classes have, what they take, and the states of modules.
import vm, { SourceTextModule, SyntheticModule } from "node:vm";
import { inspect } from "node:util";
import { how, linked, none } from "./tools.mjs";

console.log(Object.keys(vm).sort().join(), vm.SourceTextModule === SourceTextModule);
for (const Class of [vm.Module, SourceTextModule, SyntheticModule]) {
  console.log(Class.name, Class.length, Object.getPrototypeOf(Class).name, Object.keys(Class.prototype));
}
await how("Module", () => new vm.Module());
for (const source of [undefined, 5]) await how("source", () => new SourceTextModule(source));
const wrong = [
  5, null, { identifier: 5 }, { context: {} }, { context: 5 }, { lineOffset: "a" }, { columnOffset: "a" }, { initializeImportMeta: 5 },
  { importModuleDynamically: 5 }, { cachedData: 5 }, { importModuleDynamically: vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER },
];
for (const options of wrong) await how(`source ${inspect(options)}`, () => new SourceTextModule("", options));
await how("options of a synthetic one", () => new SyntheticModule([], none, 5));
for (const names of [[5], "a", ["a", "a"]]) await how(`names ${inspect(names)}`, () => new SyntheticModule(names, none));
await how("steps", () => new SyntheticModule(["a"], 5));

const text = "import d, { b as c } from 'dep' with { type: 'x' }; import 'dep'; export * from 'other'; import * as o from 'other'; import 'dep'; export const a = c + 1; export default d; export { c }";
const main = new SourceTextModule(text);
console.log(main, main.dependencySpecifiers, main.moduleRequests, Object.isFrozen(main.moduleRequests), Object.isFrozen(main.moduleRequests[0]));
console.log(main.moduleRequests === main.moduleRequests, inspect(main, { depth: -1 }), JSON.stringify(main), String(main));
await how("namespace early", () => main.namespace);
await how("error early", () => main.error);
await how("evaluate early", () => main.evaluate());
await how("options come first", () => main.evaluate(5));
await how("link without a function", () => main.link());
await how("instantiate early", () => main.instantiate());
await how("a graph early", () => main.hasAsyncGraph());

const deps = {
  dep: new SyntheticModule(["default", "b"], function () {
    console.log("dep runs", deps.dep.status);
    this.setExport("default", 1);
    this.setExport("b", 2);
  }, { identifier: "dep!" }),
  other: new SourceTextModule("export const o = 1; export default 9; globalThis.ran = (globalThis.ran ?? 0) + 1"),
};
const seen = [];
const linking = main.link((specifier, referrer, extra) => {
  seen.push([specifier, referrer === main, extra, main.status]);
  return deps[specifier];
});
console.log(main.status, linking);
await how("linking twice", () => main.link(none));
await how("linking", () => linking);
console.log(inspect(seen, { depth: 4 }), main.status, deps.dep.status, deps.other.status);
await how("namespace linked", () => main.namespace);
const evaluated = main.evaluate();
console.log(evaluated, main.status);
await evaluated;
console.log(main.status, deps.dep.status, main.namespace, globalThis.ran);
console.log(main.evaluate() === evaluated, globalThis.ran, main.hasTopLevelAwait(), main.hasAsyncGraph());
await how("error of a good one", () => main.error);
await how("link evaluated", () => main.link(none));
for (const options of [5, { timeout: -1 }, { timeout: "1" }, { breakOnSigint: 5 }]) await how(`evaluate ${inspect(options)}`, () => main.evaluate(options));

const bad = await linked("throw new RangeError('no')");
await how("throws", () => bad.evaluate());
console.log(bad.status, bad.error.message, bad.namespace);
await how("throws again", () => bad.evaluate());
await how("link errored", () => bad.link(none));
const late = await linked("export let v = 0; await null; v = 1; await new Promise((done) => { setTimeout(done, 5); }); v = 2; throw new Error('late')");
console.log(late.hasTopLevelAwait(), late.hasAsyncGraph());
const waiting = late.evaluate();
console.log(late.status, late.namespace.v);
await how("late", () => waiting);
console.log(late.status, late.namespace.v, late.error.message);
const endless = await linked("export let v = 1; for (;;);");
await how("timeout", () => endless.evaluate({ timeout: 20 }));
console.log(endless.status);

const made = new SyntheticModule(["a", "a2"], none);
console.log(made.status, made.link(), made.namespace);
await how("setExport", () => made.setExport("a", 1));
await how("setExport unknown", () => made.setExport("zz", 1));
await how("setExport of a number", () => made.setExport(5, 1));
await how("evaluate", () => made.evaluate());
made.setExport("a", 7);
console.log(made.namespace, made.status, made.dependencySpecifiers);
const thrower = new SyntheticModule(["a"], () => { throw new TypeError("steps"); });
await how("steps throw", () => thrower.evaluate());
console.log(thrower.status, thrower.error.message);
await how("steps of a promise", () => new SyntheticModule(["a"], async () => 5).evaluate());

await how("cached data", () => Buffer.isBuffer(new SourceTextModule("1").createCachedData()));
await how("cached data evaluated", () => main.createCachedData());
const placed = await linked("\nexport default new Error('q').stack.split('\\n')[1]", { lineOffset: 10, columnOffset: 5, identifier: "placed.mjs" });
await placed.evaluate();
console.log(placed.namespace.default, placed.identifier);
const things = await linked("export let a = 1; export const f = () => { a++; }; export default class {}; export { a as 'some name' }; export const own = [typeof this, typeof require, typeof arguments]");
await things.evaluate();
things.namespace.f();
console.log(things.namespace);
await how("namespaces are not written to", () => { things.namespace.a = 3; });
