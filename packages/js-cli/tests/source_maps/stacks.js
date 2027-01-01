// Where stacks say that code with a source map comes from.
const Module = require("module"), path = require("path"), vm = require("vm");

const inline = (map) => `\n//# sourceMappingURL=data:application/json;base64,${Buffer.from(JSON.stringify(map)).toString("base64")}`;
const map = (more) => inline({ version: 3, sources: ["src/t.ts"], names: ["first", "Second"], mappings: "AAIM;AAIM;AAIM", ...more });
const near = (text) => text.replaceAll("\\", "/").replaceAll(__dirname.replaceAll("\\", "/"), "D");
function load(code, name = "made.js") {
  const file = path.join(__dirname, name), module = new Module(file);
  module.filename = file;
  module._compile(code, file);
  return module.exports;
}
// The places that a stack has outside of this file, with the names that a map gives.
function places({ stack }) {
  const all = near(stack).split("\n").filter((line) => line.startsWith("    at ") && !/node:|stacks\.js|eval \(<anon/.test(line));
  return all.map((line) => {
    const [, name, place] = /^ +at (?:(.*) \((.*)\)|.*)$/.exec(line), shown = place ?? line.trim().slice(3);
    return /first|Second/.test(name) ? `${name} ${shown}` : shown;
  }).join(", ");
}
function tell(what, run) {
  try { console.log(`${what}:`, run()); } catch (error) { console.log(`${what}: threw`, error.code ?? "", places(error) || error.message); }
}
const throws = "throw new Error('1')";

tell("off", () => load(throws + map()));
tell("not found", () => Module.findSourceMap(path.join(__dirname, "made.js")));
process.setSourceMapsEnabled(true);
tell("not found later", () => Module.findSourceMap(path.join(__dirname, "made.js")));
tell("on", () => load(throws + map()));
tell("behind the start of a part", () => load(`    ${throws}${map()}`));
tell("found", () => {
  const file = path.join(__dirname, "made.js"), one = Module.findSourceMap(file);
  return [one === Module.findSourceMap(file), one instanceof Module.SourceMap, one.lineLengths.slice(0, 1), near(JSON.stringify(one.payload)).replaceAll("file:///D", "file://D"), Module.findSourceMap("made.js"), Module.findSourceMap(1)];
});
tell("a script of vm", () => new vm.Script(throws + map(), { filename: path.join(__dirname, "v.js") }).runInThisContext());
tell("a function of vm", () => vm.compileFunction(throws + map(), [], { filename: path.join(__dirname, "f.js") })());
tell("a root", () => load(throws + map({ sourceRoot: "src/" })));
tell("a root without an end", () => load(throws + map({ sourceRoot: "src" })));
tell("another scheme", () => load(throws + map({ sources: ["webpack://x/./t.ts"] })));
tell("http", () => load(throws + map({ sources: ["http://x.invalid/t.ts"] })));
tell("before the first part", () => load(throws + map({ mappings: ";AAIM" })));
tell("names", () => load(`function f() { ${throws} }\nf()\nx${map({ mappings: "AAIM;AAIMC,CAAAD;AAAAA" })}`));
tell("the name of a class", () => load(`class A { constructor() { ${throws} } }\nnew A()\nx${map({ mappings: "AAIM;AAIMC;AAAAA" })}`));
tell("no map", () => load(`${throws}\n//# sourceMappingURL=data:application/json;base64,AAAA`));
tell("no file", () => load(`${throws}\n//# sourceMappingURL=none.map`));
tell("no address", () => load(`${throws}\n//# sourceMappingURL=`));
tell("other calls", () => {
  Error.prepareStackTrace = (error, calls) => near(`${calls[0].getFileName()} ${calls[0].getLineNumber()} ${calls[0].getColumnNumber()}`);
  try { load(throws + map()); } catch (error) { return error.stack; } finally { Error.prepareStackTrace = undefined; }
});
tell("the cause", () => { try { load(throws + map()); } catch (cause) { return near(require("util").inspect(new Error("2", { cause }))).includes("D/src/t.ts:5:7"); } });

const support = () => JSON.stringify(Module.getSourceMapsSupport());
tell("support", support);
Module.setSourceMapsSupport(true);
tell("support", support);
tell("in a package", () => load(throws + map(), "node_modules/p/made.js"));
Module.setSourceMapsSupport(true, { nodeModules: true });
tell("support", support);
tell("in a package", () => load(throws + map(), "node_modules/p/made.js"));
const later = load(`module.exports = () => { ${throws} }${map()}`, "later.js");
tell("later", later);
let unread;
try { later(); } catch (error) { unread = error; }
Module.setSourceMapsSupport(false);
tell("read when off", () => places(unread));
tell("still found", () => Module.findSourceMap(path.join(__dirname, "later.js")) !== undefined);
tell("enabled", () => [process.sourceMapsEnabled, Object.isFrozen(Module.getSourceMapsSupport())]);
for (const wrong of [() => process.setSourceMapsEnabled(1), () => Module.setSourceMapsSupport(), () => Module.setSourceMapsSupport(true, 1), () => Module.setSourceMapsSupport(true, { nodeModules: 1 })]) {
  try { wrong(); } catch ({ code, message }) { console.log(code, message); }
}
