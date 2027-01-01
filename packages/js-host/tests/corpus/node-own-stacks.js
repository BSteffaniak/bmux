// Errors have `stack` of their own, which hides one of their class.
const names = (o) => Object.getOwnPropertyNames(o).join();
const kind = (o) => {
  const own = Object.getOwnPropertyDescriptor(o, "stack");
  return own && [Object.keys(own).join(), own.enumerable, own.configurable, typeof own.get, typeof own.value].join(" ");
};
const first = (text) => String(text).split("\n")[0];
const e = new Error("x");
console.log(names(e), kind(e), names(new RangeError("j", { cause: 2 })), names(new AggregateError([1], "m", { cause: 1 })));
try { null.x; } catch (error) { console.log(names(error), kind(error)); }
Promise.any([]).catch((error) => console.log(names(error)));
console.log(names(structuredClone(e)), first(structuredClone(e).stack));
const other = require("vm").runInNewContext('new Error("i")');
console.log(names(other), kind(other), first(other.stack), delete other.stack, other.stack, "stack" in Error.prototype);
const get = (o) => Object.getOwnPropertyDescriptor(o, "stack").get;
console.log(get(e) === get(new TypeError("y")), { ...e }, JSON.stringify(e), Object.entries(e));

const heir = Object.create(e);
console.log(heir.stack === e.stack, Object.hasOwn(heir, "stack"));
heir.stack = "new";
console.log(e.stack, heir.stack, names(heir));
for (const value of [5, undefined, null, "text"]) {
  e.stack = value;
  console.log(e.stack, kind(e));
}
console.log(delete e.stack, e.stack, kind(e));
e.stack = 7;
console.log(e.stack, kind(e));
e.stack = new Error("z").stack;
console.log(first(e.stack));
const old = Object.create(Error.prototype);
console.log(old.stack);
old.stack = 3;
console.log(old.stack, kind(old));
const defined = new Error("w");
Object.defineProperty(defined, "stack", { value: "def" });
console.log(defined.stack, kind(defined));
const gone = new Error("g");
delete gone.stack;
Error.captureStackTrace(gone);
console.log(names(gone), first(gone.stack));
const plain = {};
Error.captureStackTrace(plain);
console.log(Object.keys(plain), names(plain), first(plain.stack));

class Getter extends Error { get stack() { return "mine"; } }
console.log(first(new Getter("a").stack), names(new Getter("a")));
class Field extends Error { stack = "field"; }
console.log(new Field("a").stack, kind(new Field("a")));
class Named extends Error {
  constructor(message) { super(message); Error.captureStackTrace(this, Named); this.name = "Named"; }
}
console.log(names(new Named("m")), first(new Named("m").stack), new Named("m").stack.includes("new Named"));
function Old(message) { Error.call(this); this.message = message; Error.captureStackTrace(this, Old); }
Object.setPrototypeOf(Old.prototype, Error.prototype);
console.log(names(new Old("o")), first(new Old("o").stack));

Error.prepareStackTrace = (error, sites) => ({ sites: sites.length > 0, message: error.message });
const prepared = new Error("p");
console.log(prepared.stack, prepared.stack === prepared.stack, kind(prepared));
Error.captureStackTrace(plain);
console.log(plain.stack.sites);
Error.prepareStackTrace = undefined;
console.log(require("util").inspect(Object.assign(new Error("k"), { stack: "Error: k\n    at x", code: 1 })));
console.log(new Error("end").stack.split("\n").length > 1);
