// `import.meta` and `import()` in modules, scripts and functions.
import vm, { SourceTextModule, SyntheticModule } from "node:vm";
import { how, linked, none } from "./tools.mjs";

const context = vm.createContext({});
const fine = new SyntheticModule(["default"], function () { this.setExport("default", "fine"); });
await fine.evaluate();
const failed = await linked("throw 5");
await failed.evaluate().catch(none);
const answers = {
  fine, failed, none: 5, unlinked: new SourceTextModule("import 'x'"),
  get namespace() { return import("node:path"); },
  get throws() { throw new Error("mine"); },
};
const code = `
  export const meta = import.meta, same = import.meta === meta;
  export const load = (name) => import(name, { with: { type: "q" } });
`;
const module = await linked(code, {
  context,
  initializeImportMeta(meta, of) {
    console.log("meta", Object.getPrototypeOf(meta), Object.keys(meta), of === module);
    meta.own = 1;
  },
  importModuleDynamically(name, referrer, attributes, ...rest) {
    console.log("import", name, referrer === module, attributes, rest);
    return answers[name];
  },
});
await module.evaluate();
console.log(module.namespace.meta, module.namespace.same);
for (const name of Object.keys(answers)) await how(name, async () => typeof (await module.namespace.load(name)).default);

const plain = await linked("export const meta = import.meta; export const load = () => import('x')");
await plain.evaluate();
await how("meta by default", () => plain.namespace.meta);
await how("import by default", () => plain.namespace.load());
await how("meta throws", async () => (await linked("import.meta", { initializeImportMeta() { throw new Error("meta"); } })).evaluate());
const waits = await linked("const { default: v } = await import('q'); export default v + '!'", { importModuleDynamically: async () => fine });
await waits.evaluate();
console.log(waits.namespace.default);

// Scripts of one name are asked for by themselves.
const scripts = [1, 2].map((n) => {
  const script = new vm.Script("(name) => import(name)", {
    filename: "same.js",
    async importModuleDynamically(name, referrer, attributes) {
      console.log(n, name, referrer === script, attributes);
      return fine;
    },
  });
  return script;
});
const loads = [];
for (const at of [0, 1, 0]) loads.push(scripts[at].runInThisContext(), scripts[at].runInContext(context));
for (const [at, load] of loads.entries()) await load(`load ${at}`);
await how("runInThisContext", () => vm.runInThisContext("import('z')", { importModuleDynamically: async (name) => { throw new Error(`asked ${name}`); } }));
const inside = vm.runInContext("import('z').then((all) => all.default)", context, { importModuleDynamically: () => fine });
console.log(await inside);
const derived = ["eval(`import('in eval')`)", "(0, eval)(`import('in an indirect eval')`)", "Function(`return import('in a function')`)()", "eval('eval(`import(\"deep\")`)')"];
for (const code of derived) {
  await how("derived", () => new vm.Script(`${code}.then((all) => all.default)`, {
    importModuleDynamically(name) {
      console.log(name);
      return fine;
    },
  }).runInThisContext());
}
const load = vm.compileFunction("return import(name)", ["name"], {
  importModuleDynamically(name, referrer, attributes) {
    console.log(name, referrer === load, attributes);
    return fine;
  },
});
await how("a function", async () => (await load("from a function")).default);
const other = vm.createContext({}, { importModuleDynamically: () => fine });
console.log(await vm.runInContext("import('k').catch((error) => error.code)", other));
await how("the loader of the program", async () => typeof (await vm.runInThisContext("import('node:path')", {
  importModuleDynamically: vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER,
})).join);
