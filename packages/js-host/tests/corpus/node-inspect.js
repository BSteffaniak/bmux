// `util.inspect` with its options, and objects that show themselves.
const util = require("util");
const { inspect } = util;
const print = (value, options) => console.log(inspect(value, options));

const sample = {
  number: 1, text: "it's", nothing: null, missing: undefined, yes: true, big: 10n, symbol: Symbol("s"), date: new Date(0), pattern: /a/g,
  list: [1, "a", , [2]], map: new Map([["k", { v: 1 }]]), set: new Set([1]), call() {}, [Symbol("key")]: 1, "odd key": 2,
};
print(sample, { colors: true });
print(sample, { compact: false });
print(sample, { compact: true });
print(sample, { compact: 1, breakLength: 60 });
print(sample, { breakLength: Infinity, compact: true });
print({ b: 1, a: { d: 1, c: 2 } }, { sorted: true });
print({ b: 1, a: 2, c: 3 }, { sorted: (a, b) => (a < b ? 1 : -1) });

const deep = { a: { b: { c: { d: {} } } } };
print(deep);
print(deep, { depth: 0 });
print(deep, { depth: null });
print(deep, { depth: Infinity });
print(deep, { depth: -1 });
print(Array.from({ length: 8 }, (_, i) => i), { maxArrayLength: 3 });
print(Array.from({ length: 3 }, (_, i) => i), { maxArrayLength: 0 });
print("a".repeat(30), { maxStringLength: 10 });
print(new Set([1, 2, 3]), { maxArrayLength: 1 });
print([123456789, 1234.5678, -1234567n, 100], { numericSeparator: true });

const accessors = { get only() { return { a: 1 }; }, set write(value) {}, get both() { return 5; }, set both(value) {} };
print(accessors);
print(accessors, { getters: true });
print(accessors, { getters: "get" });
print(accessors, { getters: "set" });

const hidden = Object.defineProperty({ shown: 1 }, "secret", { value: 2, enumerable: false });
print(hidden, { showHidden: true });
print([1, 2], { showHidden: true });
print(new Map([[1, 2]]), { showHidden: true });
print(function named(a, b) { "use strict"; }, { showHidden: true });
print(class A { static x = 1; }, { showHidden: true });
print(Object.assign(() => {}, { extra: 1 }));
print(new Uint8Array([1, 2]), { showHidden: true });
print(new Proxy({ a: 1 }, { get: () => 2 }), { showProxy: true });
print(new Proxy({ a: 1 }, { get: () => 2 }));
print(new Proxy(function f() {}, {}), { showProxy: 1 });

// Objects that show themselves.
class Money {
  constructor(amount) { this.amount = amount; }
  [inspect.custom](depth, options, given) {
    if (depth < 0) return options.stylize("[Money]", "special");
    return `Money<${given(this.amount, options)}> at ${depth}${options.stylize("!", "string")}`;
  }
}
print(new Money(5));
console.log(new Money(6), [new Money(7)], { a: { b: { c: new Money(8) } } });
print([new Money(9)], { colors: true, depth: 4 });
print(new Money(5), { customInspect: false });
print(Money.prototype, {});
print({ [inspect.custom]() { return { instead: 1 }; } });
print({ a: { [inspect.custom]: () => "two\nlines" } });
print({ [inspect.custom]: "no function" });
console.log("%s %s", new Money(1), { [inspect.custom]: () => "own" });
console.log("%o", { f() {} });

// The old arguments, and defaults.
print([1, { a: { b: { c: {} } } }], true);
console.log(inspect(deep, false, null, true));
inspect.defaultOptions = { depth: 0 };
print(deep);
console.log(deep, inspect.defaultOptions.depth);
inspect.defaultOptions.depth = 2;
inspect.defaultOptions = { depth: 2 };
print(deep);
print(1, { colors: true });
print(Object.keys(inspect.colors).length);
print(inspect.styles);
try { inspect.defaultOptions = null; } catch (error) { console.log(error.code, error.message); }

// Errors of classes made without `class`.
function Old(message) { this.message = message; this.name = "Old"; }
util.inherits(Old, Error);
function Bare(message) { this.message = message; }
util.inherits(Bare, Error);
console.log(new Old("x"), new Bare("y"), { list: [new Bare("q")] }, Object.create(Error.prototype), Error.prototype, TypeError.prototype);
console.log(Object.assign(Object.create(TypeError.prototype), { message: "m", code: 1 }), Object.assign(new Bare("w"), { stack: "my stack" }));
