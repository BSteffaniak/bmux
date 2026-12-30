// How modules are connected.
import vm, { SourceTextModule, SyntheticModule } from "node:vm";
import { how, linked, none } from "./tools.mjs";

const context = vm.createContext({ x: 5 });
const linkers = {
  sync: () => { throw new Error("sync"); },
  async: async () => { throw new Error("async"); },
  foreign: () => new SourceTextModule("", { context }),
  nothing: none,
  async failed() {
    const module = await linked("throw new Error('failed')");
    await module.evaluate().catch(none);
    return module;
  },
  namespace: () => import("node:os"),
};
for (const [name, linker] of Object.entries(linkers)) {
  const module = new SourceTextModule("import 'a'; import 'b'");
  let asked = 0;
  await how(`linker ${name}`, () => module.link((specifier) => {
    asked++;
    return linker(specifier);
  }));
  console.log(module.status, asked);
  await how("error", () => module.error?.message);
  await how("link", () => module.link(none));
  await how("evaluate", () => module.evaluate());
  await how("namespace", () => module.namespace);
}
{
  const module = new SourceTextModule("import { q } from 'a'");
  await module.link(() => new SourceTextModule("export const z = 1")).catch((error) => console.log(error.name));
  console.log(module.status);
  await how("another try", () => module.link(() => new SourceTextModule("export const q = 1")));
  console.log(module.status);
}
{
  const inner = new SourceTextModule("import 'deep'"), module = new SourceTextModule("import 'inner'"), seen = [];
  await how("deep", () => module.link((specifier, referrer) => {
    seen.push([specifier, referrer === module, referrer === inner]);
    return specifier === "inner" ? inner : new SourceTextModule("export {}");
  }));
  console.log(seen, inner.status);
}
{
  const inner = new SourceTextModule("import 'deep'"), module = new SourceTextModule("import 'inner'");
  await how("deep failure", () => module.link((specifier) => {
    if (specifier === "inner") return inner;
    throw new Error("deep");
  }));
  console.log(module.status, inner.status);
}
{
  const modules = {};
  for (const [name, other] of [["a", "b"], ["b", "a"]]) {
    const code = `import { v as w } from '${other}'; export const v = '${name}'; export const see = () => w; console.log('${name} runs')`;
    modules[name] = new SourceTextModule(code);
  }
  const { a, b } = modules;
  await a.link((specifier) => modules[specifier]);
  console.log(a.status, b.status);
  await a.evaluate();
  console.log(a.namespace.see(), b.namespace.see(), b.status);
}
{
  const module = new SourceTextModule("import x from 'x'; import y from 'y'; export default x + y");
  for (const list of [[], 5, [5, 6]]) await how("linkRequests", () => module.linkRequests(list));
  const make = (value) => new SyntheticModule(["default"], function () { this.setExport("default", value); });
  await how("linkRequests of others", () => module.linkRequests([make(1), new SourceTextModule("", { context })]));
  await how("linkRequests", () => module.linkRequests([make(1), make(2)]));
  console.log(module.status);
  await how("instantiate", () => module.instantiate());
  console.log(module.status);
  await how("instantiate again", () => module.instantiate());
  await how("linkRequests again", () => module.linkRequests([make(1), make(2)]));
  await how("link", () => module.link(none));
  await module.evaluate();
  console.log(module.namespace.default);
}
{
  const module = new SourceTextModule("import 'x'"), other = new SourceTextModule("import 'zz'", { identifier: "other" });
  module.linkRequests([other]);
  await how("others are not linked", () => module.instantiate());
  console.log(module.status, other.status);
  const empty = new SourceTextModule(""), user = new SourceTextModule("import 'empty'");
  await how("empty", () => empty.instantiate());
  user.linkRequests([empty]);
  await how("user", () => user.instantiate());
  console.log(user.status, empty.status);
}
{
  const shared = await linked("globalThis.count = (globalThis.count ?? 0) + 1; await null");
  for (let i = 0; i < 2; i++) {
    const module = new SourceTextModule("import 's'");
    await module.link(() => shared);
    console.log(module.hasTopLevelAwait(), module.hasAsyncGraph());
    await module.evaluate();
  }
  console.log(globalThis.count, shared.status);
}
{
  const names = ["default", "x"];
  const made = new SyntheticModule(names, function () {
    try {
      this.setExport("nope", 1);
    } catch (error) {
      console.log(error.name, error.message);
    }
    this.setExport("x", 5);
  }, { identifier: "made", context });
  console.log(made.status, made.context === context, made.identifier);
  const module = new SourceTextModule("import d, * as all from 'made'; export { d, all }; export const near = x; globalThis.y = 6; export const P = Promise", { context });
  await module.link(() => made);
  const promise = module.evaluate();
  await promise;
  made.setExport("default", "later");
  const { d, all, near, P } = module.namespace;
  console.log(d, all, near, context.y, P === Promise, promise instanceof P, made.status);
}
