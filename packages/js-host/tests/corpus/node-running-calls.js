// `util.getCallSites`.
const util = require("util"), path = require("path"), vm = require("vm");
const { getCallSites } = util;
const told = (act) => { try { console.log(act()); } catch (e) { console.log(e.name, e.code, e.message); } };
const place = (text) => text.replace(__dirname + path.sep, "");
const own = (sites) => sites.filter((site) => !site.scriptName.startsWith("node:"));
const line = (site) => [site.functionName, place(site.scriptName), site.lineNumber, site.columnNumber].join(" | ");
const show = (name, sites) => console.log(name.padEnd(12), own(sites).map(line).join(" ; "));
console.log(getCallSites.name, getCallSites.length);
const [first] = getCallSites();
console.log(Object.entries(first).map(([key, value]) => `${key}: ${typeof value}`).join(), first.column === first.columnNumber, Object.getPrototypeOf(first) === Object.prototype);
console.log(/^\d+$/.test(first.scriptId), first.scriptId === getCallSites()[0].scriptId, Array.isArray(getCallSites()));

console.log("## names");
class K {
  constructor(get) { show("constructor", get()); }
  method() { show("method", getCallSites()); }
  static of() { show("static", getCallSites()); }
  get it() { show("getter", getCallSites()); return 1; }
  #hidden() { show("private", getCallSites()); }
  hidden() { this.#hidden(); }
}
new K(() => getCallSites());
new K(getCallSites).method(); K.of(); new K(getCallSites).it; new K(getCallSites).hidden();
(() => show("arrow", getCallSites()))();
(function named() { show("named", getCallSites()); })();
const held = { f: () => getCallSites(), ["x" + 1]: function () { return getCallSites(); }, 5() { return getCallSites(); } };
show("held", held.f()); show("computed", held.x1()); show("number", held[5]());
function renamed() { return getCallSites(1); }
Object.defineProperty(renamed, "name", { value: "other" });
show("renamed", renamed());
show("of sort", [2, 1].map(function each() { return getCallSites(1); })[0]);
show("bound", renamed.bind(null)());
eval("show('eval', getCallSites(2))");
show("vm", vm.runInThisContext("(function inVm(f) {\n return f(); })", { filename: "other.js" })(() => getCallSites()));

console.log("## how many");
const deep = (n, f) => (n === 0 ? f() : deep(n - 1, f));
console.log(deep(20, () => getCallSites()).length, deep(20, () => getCallSites(3)).length, deep(20, () => getCallSites(20)).length, deep(20, () => getCallSites({})).length);
Error.stackTraceLimit = 1;
console.log(deep(20, () => getCallSites(5)).length);
Error.stackTraceLimit = 10;
let ran = 0;
const kept = Error.prepareStackTrace;
Error.prepareStackTrace = () => { ran++; };
getCallSites();
Error.prepareStackTrace = kept;
console.log(ran);

console.log("## arguments");
for (const args of [[0], [201], [200], [1], [1.5], [-1], [NaN], ["2"], [null], [undefined], [{}], [{ sourceMap: true }], [{ sourceMap: false }], [2, { sourceMap: true }], [2, { sourceMap: 1 }], [{ sourceMap: "x" }], [2, null], [2, 3], [2, undefined], [[]], [2, []], [2, { other: 1 }], [() => {}]]) {
  told(() => own(getCallSites(...args)).length);
}
setTimeout(function later() { show("timer", getCallSites()); });
process.nextTick(() => show("tick", getCallSites()));
Promise.resolve().then(async function () { show("job", getCallSites()); await 1; show("async", getCallSites()); });
