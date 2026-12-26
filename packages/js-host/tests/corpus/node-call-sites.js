// `Error.prepareStackTrace` and the call sites it gets.
const util = require("util");
const place = (text) => text.replace(__dirname + require("path").sep, "").replace(/\(eval at [^)]*\), /, "(");
let made = 0;
const text = Error.prepareStackTrace;
console.log(typeof text, Object.getOwnPropertyDescriptor(Error, "prepareStackTrace"));
const early = new Error("early");
Error.prepareStackTrace = function (error, sites) { made++; return { self: this === Error, count: arguments.length, error, sites }; };

console.log("## when it runs");
const error = new Error("x");
console.log(made);
const { stack } = error;
console.log(made, error.stack === stack, stack.self, stack.count, stack.error === error, Array.isArray(stack.sites));
console.log(typeof early.stack, early.stack.sites[0].getLineNumber(), made);
const target = {};
Error.captureStackTrace(target);
console.log(Array.isArray(target.stack.sites), made, Object.keys(target));
(function outer() {
  const from = {};
  (function inner() { Error.captureStackTrace(from, inner); })();
  console.log(from.stack.sites[0].getFunctionName());
})();

console.log("## call sites");
const [site] = stack.sites;
console.log(site, Object.prototype.toString.call(site), Object.keys(site), JSON.stringify(site), site.constructor.name);
const names = Object.getOwnPropertyNames(Object.getPrototypeOf(site)).filter((name) => name !== "constructor" && name !== "getScriptHash");
console.log(names.sort().join(" "));
for (const name of names) {
  const answer = site[name]();
  console.log(name, typeof answer === "string" ? place(answer) : typeof answer === "object" && answer ? "an object" : answer);
}

const here = () => new Error().stack.sites[1];
const show = (name, run) => {
  const s = run();
  console.log(name.padEnd(12), [s.getTypeName(), s.getFunctionName(), s.getMethodName(), s.isToplevel(), s.isConstructor(), typeof s.getThis(), typeof s.getFunction(), s.isConstructor() || s.getEnclosingColumnNumber(), place(String(s))].join(" | "));
};
class K {
  constructor() { this.own = here(); }
  method() { return here(); }
  "q r"() { return here(); }
  7() { return here(); }
  static still() { return here(); }
  get got() { return here(); }
  static get sgot() { return here(); }
  async later() { return here(); }
  field = function () { return here(); };
  * gen() { yield here(); }
  κ() { return here(); }
}
const k = new K();
for (const name of ["method", "q r", 7, "field", "κ"]) show(`k.${name}`, () => k[name]());
show("static", () => K.still());
show("getter", () => k.got);
show("static getter", () => K.sgot);
show("generator", () => k.gen().next().value);
show("new", () => k.own);
class L extends K { constructor() { super(); this.mine = here(); } up() { return super.method(); } }
show("subclass", () => new L().method());
show("super", () => new L().up());
show("super new", () => new L().own);
show("new L", () => new L().mine);
const o = {
  method() { return here(); }, fn: function () { return here(); }, other: function named() { return here(); }, "d.e": function () { return here(); },
  get got() { return here(); }, set put(value) { this.result = here(); }, ["comp" + 1]() { return here(); }, __proto__: { above() { return here(); } },
};
for (const name of ["method", "fn", "other", "d.e", "comp1", "above"]) show(`o.${name}`, () => o[name]());
show("getter", () => o.got);
o.put = 1;
show("setter", () => o.result);
function F() { this.result = here(); }
F.prototype.proto = function named() { return here(); };
show("new F", () => new F().result);
show("F.proto", () => new F().proto());
for (const [name, value] of Object.entries({ null: null, number: 5, string: "s", array: [], function: () => {}, "no proto": Object.create(null), tag: { [Symbol.toStringTag]: "Tagged" }, own: { constructor: { name: "Fake" } }, proxy: new Proxy({}, {}), map: new Map(), math: Math, global: globalThis, created: Object.create(new F()), prototype: K.prototype })) {
  show(name, () => o.other.call(value));
}
show("strict 5", () => k.method.call(5));
show("bound", () => o.other.bind(o)());
show("alias", () => ({ alias: k.method }).alias());
show("two names", () => { const f = function named() { return here(); }; return { p: f, q: f }.p(); });
show("anonymous", () => (() => here())());
show("strict", () => (function strict() { "use strict"; return here(); })());
show("renamed", () => { const f = () => here(); Object.defineProperty(f, "name", { value: "changed" }); return f(); });
show("callback", () => [1].map(function each() { return here(); })[0]);
const evaluated = eval("(function inEval() { return here(); })()");
console.log(evaluated.isEval(), evaluated.getFileName(), evaluated.getFunctionName(), evaluated.getLineNumber(), evaluated.getColumnNumber(), typeof evaluated.getEvalOrigin(), place(String(evaluated)));

console.log("## what it returns");
Error.prepareStackTrace = () => { throw new TypeError("inside"); };
try { const e = new Error("t"); console.log("made"); e.stack; console.log("read"); } catch (e) { console.log(e.message); }
Error.prepareStackTrace = () => undefined;
console.log(new Error("u").stack, util.inspect(new Error("inspected")));
Error.prepareStackTrace = 5;
console.log(new Error("u").stack.split("\n")[0]);
Error.prepareStackTrace = () => new Error("nested").stack.split("\n")[0];
console.log(new Error("u").stack);
Error.prepareStackTrace = (e, sites) => sites.length;
for (const limit of [2, 1, 0]) { Error.stackTraceLimit = limit; console.log((() => new Error("u"))().stack); }
Error.stackTraceLimit = 10;
Error.prepareStackTrace = (e) => `made for ${e.name}`;
try { null.x; } catch (e) { console.log(e.stack); }
const changed = new Error("changed");
changed.stack = "mine";
console.log(changed.stack);
const late = new Error("late");
Error.prepareStackTrace = undefined;
console.log(late.stack.split("\n")[0]);
Error.prepareStackTrace = (e, sites) => text(e, sites.slice(0, 1));
console.log(place(new RangeError("through").stack));
Error.prepareStackTrace = text;
console.log(new Error("again").stack.split("\n")[0]);
