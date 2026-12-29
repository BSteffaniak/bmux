// What programs see of the globals of a context, and of the object it shows. Each `show` is a
// line of `contexts.out`, which Node wrote: `node tests/contexts.js > tests/contexts.out`.
if (typeof require === "function") {
  const vm = require("vm");
  globalThis.context = (o = {}) => vm.createContext(o);
  globalThis.evaluate = (c, text) => vm.runInContext(text, c);
  globalThis.print = (line) => console.log(line);
}
const text = (v) =>
  typeof v === "function" ? "function" : typeof v === "string" ? v : typeof v === "symbol" ? String(v) : JSON.stringify(v) ?? "undefined";
const show = (name, ...values) => print(name + ": " + values.map(text).join(" | "));
const run = (c, source) => {
  try {
    return evaluate(c, source);
  } catch (error) {
    return error.name;
  }
};
const own = (o, k) => {
  const p = Object.getOwnPropertyDescriptor(o, k);
  if (!p) return "none";
  const flags = (p.writable ? "w" : "") + (p.enumerable ? "e" : "") + (p.configurable ? "c" : "");
  return ("value" in p ? text(p.value) : "accessor") + " " + flags;
};
const keys = (c) => Object.keys(c).sort().join();

{
  const c = context();
  run(c, "a = 1; var v = 2; function f() {} globalThis.g = 3; this.t = 4; Object.defineProperty(this, 'd', { value: 5 })");
  show("set by scripts", keys(c), own(c, "a"), own(c, "v"), own(c, "f"), own(c, "t"), own(c, "d"));
  for (const k of ["a", "v", "f", "g", "t"]) delete c[k];
  show("and stay", run(c, "[typeof a, typeof v, typeof f, typeof g, typeof t].join()"), keys(c));
}
{
  const c = context({ x: 1 });
  show("deleted", run(c, "delete x"), "x" in c, run(c, "typeof x"), run(c, "delete Array"), run(c, "typeof Array"));
}
{
  const c = context({ x: 1 });
  show("a builtin set", run(c, "Array = 5"), c.Array, keys(c), delete c.Array, run(c, "typeof Array"));
  const d = context();
  d.Array = 5;
  show("a builtin hidden", run(d, "Array"), delete d.Array, run(d, "typeof Array"), run(d, "[].constructor === Array"));
}
{
  const proto = { inherited: 1, get who() { return this === c ? "sandbox" : "other"; } };
  const c = context(Object.create(proto));
  show("prototype", run(c, "inherited"), run(c, "Object.hasOwn(this, 'inherited')"), run(c, "who"), run(c, "typeof hasOwnProperty"));
  show("prototype set", run(c, "inherited = 2; inherited"), keys(c), proto.inherited);
  Object.setPrototypeOf(c, { inherited: 9, late: 3 });
  show("prototype changed", run(c, "inherited"), run(c, "late"), run(c, "who"));
}
{
  const c = context();
  c.self = c;
  show("itself", run(c, "self === this"), run(c, "self === globalThis"), run(c, "this.self === this"), run(c, "this") === c);
  show("one realm", run(c, "[] instanceof Array"), run(c, "[]") instanceof Array, run(c, "Object") === Object);
}
{
  const c = context(Object.freeze({ z: 1 }));
  show("frozen", run(c, "z = 2; z"), run(c, "'use strict'; z = 2"), run(c, "q = 1; typeof q"), run(c, "var w = 1; typeof w"), keys(c));
  const d = context(Object.defineProperty({}, "ro", { value: 1 }));
  show("read-only", run(d, "ro = 2; ro"), run(d, "'use strict'; ro = 2"));
}
{
  const c = context();
  show("strict", run(c, "'use strict'; und = 2"), run(c, "'use strict'; this.und = 2; und"), run(c, "'use strict'; und = 3; und"), c.und, run(c, "nope"), run(c, "typeof nope"));
  const d = context(Object.create({ p: 1 }));
  show("strict and inherited", run(d, "'use strict'; p = 2"), keys(d));
}
{
  const log = [];
  const c = context({ get acc() { log.push("get", this === c); return 1; }, set acc(v) { log.push("set", v, this === c); } });
  run(c, "acc = 5; acc; var acc; this.acc = 6");
  show("accessor", log.join(), own(c, "acc"));
  const d = context(Object.create({ set acc(v) { this.kept = v; } }));
  show("inherited setter", run(d, "acc = 5; typeof acc"), d.kept, keys(d));
}
{
  const c = context({ k: 1 });
  show("keys", run(c, "Object.keys(this).join()"), run(c, "const n = []; for (const k in this) n.push(k); n.join()"));
  const all = run(c, "Reflect.ownKeys(this)");
  show("all keys", all.filter((k) => k === "k").length, all.filter((k) => k === "Array").length, all.indexOf("Array") < all.indexOf("k"));
  run(c, "Array = 1; var k");
  show("no key twice", run(c, "Reflect.ownKeys(this)").filter((k) => k === "k" || k === "Array").join());
  show("as an object", run(c, "Object.prototype.toString.call(this)"), run(c, "this instanceof Object"), run(c, "this.constructor === Object"));
}
{
  const s = Symbol("s");
  const c = context({ [s]: 1, s });
  show("symbols", run(c, "this[s]"), run(c, "const o = Symbol('o'); this[o] = 2; this[o]"), Object.getOwnPropertySymbols(c).length, run(c, "Object.getOwnPropertySymbols(this).length"));
  run(c, "Object.defineProperty(this, o, { value: 3, configurable: true })");
  show("symbols defined", Object.getOwnPropertySymbols(c).length, run(c, "this[o]"));
}
{
  const c = context({ 0: "zero" });
  show("elements", run(c, "this[0]"), run(c, "this[1] = 'one'; this[1]"), c[1], run(c, "delete this[0]"), 0 in c, run(c, "typeof this[0]"));
}
{
  const c = context();
  show("lexical", run(c, "let q = 1; var u = 2; q"), run(c, "let q = 2"), run(c, "var q"), run(c, "let u = 3"), "q" in c, run(c, "q"));
  c.lx = 1;
  show("lexical hides", run(c, "let lx = 2; lx"), c.lx, run(c, "this.lx"), run(c, "const Array = 1; Array"), run(c, "let undefined = 1"));
}
{
  const c = context({ z: 1 });
  run(c, "var z; var fresh; function z2() {}");
  show("declared", c.z, "fresh" in c, run(c, "'fresh' in this"), typeof c.z2);
  const d = context(Object.create({ pv: 1 }));
  run(d, "var pv");
  show("declared and inherited", keys(d), run(d, "pv"));
  run(d, "Object.defineProperty(this, 'r', { value: 1, writable: true, configurable: true }); function r() {}");
  show("declared again", own(d, "r"));
  run(d, "if (1) { function inBlock() {} } eval('var ev = 1; function ef() {}')");
  show("declared by eval", keys(d), run(d, "delete ev"), run(d, "typeof ev"), run(d, "var dv = 1; delete dv"));
}
{
  const c = context();
  show("extensible", run(c, "Object.preventExtensions(this)"), run(c, "Object.isExtensible(this)"), run(c, "Object.freeze(this)"), Object.isExtensible(c));
  show("own prototype", run(c, "Object.setPrototypeOf(this, { pp: 1 }) === this"), run(c, "typeof pp"), run(c, "typeof Array"));
}
{
  const c = context();
  show("defined", run(c, "Object.defineProperty(this, 'n', { value: 1 }).n"), own(c, "n"), run(c, "delete this.n"), run(c, "Object.defineProperty(this, 'n', { value: 2 })"), run(c, "n = 3; n"));
  c.x = 1;
  show("defined in part", run(c, "Object.defineProperty(this, 'x', { enumerable: false }); x"), own(c, "x"), run(c, "Object.defineProperty(this, 'undefined', { value: 2 })"), Object.hasOwn(c, "undefined"));
  show("a getter", run(c, "Object.defineProperty(this, 'r', { get() { return 7; }, configurable: true }).r"), own(c, "r"), run(c, "r = 8; r"));
  delete c.r;
  show("a getter that stays", run(c, "r"));
}
{
  const c = context({ v: 1 });
  show("dynamic names", run(c, "with ({}) { v }"), run(c, "with ({}) { v = 2 }"), c.v, run(c, "with ({}) { typeof nn }"), run(c, "with ({}) { nn }"));
  show("dynamic names, set", run(c, "(function () { eval(''); vn = 3; return vn + v; })()"), c.vn, run(c, "(0, eval)('var e2 = 3; let e3 = 4'); e2"), c.e2, run(c, "typeof e3"));
  show("operators", run(c, "v++; v"), c.v, run(c, "[v] = [7]; v"), run(c, "for (v of [8]); v"), run(c, "v ??= 1"), run(c, "'v' in this"), run(c, "'toString' in this"));
}
{
  const c = context();
  c.fn = function () { return this === c ? "sandbox" : this === globalThis ? "outer" : "other"; };
  show("this", run(c, "fn()"), run(c, "this.fn()"), run(c, "(function () { return this; })() === this"), run(c, "new Function('return this')() === this"));
  show("heir", run(c, "zz = 1; const o = Object.create(this); o.zz"), run(c, "o.zz = 2; zz + ',' + o.zz"), c.zz, run(c, "o.Array === Array"));
  show("copies", run(c, "Object.assign(this, { x: 2, w: 3 }); x + w"), c.x, run(c, "JSON.stringify({ ...this })"), run(c, "const { x: x1 } = this; x1"));
}
{
  const target = { px: 1 };
  const c = context(new Proxy(target, {}));
  show("a proxy", run(c, "px"), run(c, "typeof Array"), run(c, "typeof nope"), run(c, "nope"), run(c, "np = 2; np"), target.np, run(c, "'use strict'; np = 3; np"), keys(target), run(c, "delete np"));
  const log = [];
  const d = context(new Proxy({}, { get: (o, k) => (k === "known" ? 7 : o[k]) }));
  show("a proxy that answers", run(d, "known"), run(d, "typeof Array"), run(d, "nope"));
  const e = context(new Proxy({}, {
    defineProperty(o, k, p) { log.push("define " + k); return Reflect.defineProperty(o, k, p); },
    deleteProperty(o, k) { log.push("delete " + k); return Reflect.deleteProperty(o, k); },
  }));
  run(e, "one = 1; Object.defineProperty(this, 'two', { value: 2, configurable: true }); delete two");
  show("a proxy that listens", [...new Set(log)].join(), run(e, "one"), run(e, "typeof two"));
}

// The caches of globals: each function reads its names often before something changes.
const warm = (c, source) => {
  const f = run(c, "(function () { return " + source + "; })");
  for (let i = 0; i < 50; i++) f();
  return f;
};
{
  const box = {};
  const c = context(box);
  const math = warm(c, "typeof Math");
  const array = warm(c, "typeof [Array][0]");
  show("cached", math(), array());
  box.Math = 1;
  show("added after it was cached", math(), array());
  for (let i = 0; i < 50; i++) math();
  delete box.Math;
  show("deleted again", math());
  for (let i = 0; i < 50; i++) math();
  Object.defineProperty(box, "Math", { get: () => "g", configurable: true });
  show("an accessor", math());
  Object.defineProperty(box, "Math", { value: 2n, configurable: true, writable: true });
  show("a value again", math());
  delete box.Math;
  Object.setPrototypeOf(box, { Math: 1 });
  show("on a new prototype", math());
  for (let i = 0; i < 50; i++) math();
  Object.setPrototypeOf(box, Object.prototype);
  show("on none", math());
  for (let i = 0; i < 50; i++) math();
  Object.prototype.Math = 1;
  show("on Object.prototype", math());
  delete Object.prototype.Math;
  for (let i = 0; i < 50; i++) math();
  Object.setPrototypeOf(box, new Proxy({}, { get: (o, k) => (k === "Math" ? 1 : undefined) }));
  show("a proxy as prototype", math(), array());
  Object.setPrototypeOf(box, null);
  show("no prototype", math(), array());
}
{
  const box = { k: 1 };
  const c = context(box);
  const k = warm(c, "k");
  box.k = 2;
  show("a new value", k());
  Object.defineProperty(box, "k", { get: () => 3, configurable: true });
  show("becomes an accessor", k());
  Object.defineProperty(box, "k", { value: 4, configurable: true, writable: true });
  for (let i = 0; i < 50; i++) k();
  delete box.k;
  show("deleted", (() => { try { return k(); } catch (error) { return error.name; } })());
  box.other = 1;
  box.k = 5;
  show("added again", k());
  for (let i = 0; i < 50; i++) k();
  box.k = box;
  show("the sandbox itself", k() === run(c, "this"));
  run(c, "let k = 6");
  show("hidden by a lexical name", run(c, "k"), box.k === box);
}
{
  // As many names as an object with shapes cannot have.
  const box = {};
  for (let i = 0; i < 200; i++) box["n" + i] = i;
  const c = context(box);
  const n = warm(c, "n150");
  const math = warm(c, "typeof Math");
  box.n150 = "new";
  show("many names", n(), math());
  delete box.n150;
  for (let i = 0; i < 100; i++) delete box["n" + i];
  for (let i = 0; i < 100; i++) box["m" + i] = i;
  show("many names, others", (() => { try { return n(); } catch (error) { return error.name; } })(), math());
  box.n150 = "again";
  box.Math = 1;
  show("many names, again", n(), math());
}
{
  const c = context();
  const set = run(c, "(function (v) { counter = v; return counter; })");
  for (let i = 0; i < 50; i++) set(i);
  show("a set that repeats", set(50), c.counter);
  Object.defineProperty(c, "counter", { value: 1, writable: false, configurable: true });
  show("to a read-only one", set(2), c.counter);
}
{
  const a = context({ v: "a" });
  const b = context({ v: "b" });
  a.other = run(b, "(function () { return v; })");
  const both = warm(a, "v + other() + v");
  show("two contexts", both());
  a.v = "c";
  b.v = "d";
  show("two contexts, changed", both(), run(b, "typeof other"));
}
// The global object of a context on the chain of a sandbox: scripts see its own globals, and what
// scripts set there, but not what only its sandbox has.
{
  const a = context({ first: 1 });
  const b = Object.create(evaluate(a, "globalThis"));
  context(b);
  a.later = 5;
  evaluate(a, "var inside = 6; assigned = 7");
  for (const source of ["typeof first", "typeof later", "typeof inside", "typeof assigned", "Array.isArray([])", "'later' in globalThis", "typeof globalThis.later", "assigned = 8", "assigned", "later = 9", "later"]) {
    show("inherits a global object: " + source, evaluate(b, source));
  }
  show("both sandboxes", [a.assigned, a.later, Object.keys(b), b.later]);
}
