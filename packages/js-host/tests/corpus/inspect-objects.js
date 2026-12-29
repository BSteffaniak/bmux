// Objects, classes and nesting.
console.log({}, { a: 1 }, { a: { b: { c: { d: 1 } } } }, { 'a-b': 1, $x: 2, 3: 4, _y: 5 });
console.log({ a: undefined, b: null, c: true, d: -0, e: 10n, f: Symbol('s'), g: 'it\'s' });
class Point { constructor() { this.x = 1; this.y = 2; } get sum() { return 3; } }
class Point3 extends Point { z = 3; #hidden = 1; }
console.log(new Point(), new Point3(), Point, Point3, class {}, class extends Point {});
class Empty {}
console.log(new Empty(), [new Empty()], Object.create(null), Object.create({}), Object.create(new Point()));
console.log(Object.create(Object.create(null)), Object.assign(Object.create(null), { a: 1 }));
console.log({ get a() { return 1; }, set a(v) {}, get b() { return 1; }, set c(v) {} });
const cycle = { name: 'x' };
cycle.self = cycle;
cycle.list = [cycle, { cycle }];
console.log(cycle);
const a = { a: {} };
a.a.b = a.a;
a.a.top = a;
console.log(a);
class Tagged { get [Symbol.toStringTag]() { return 'Tag'; } }
console.log(new Tagged(), { [Symbol.toStringTag]: 'T' }, { [Symbol('k')]: 1, [Symbol()]: 2 });
console.log(Object.defineProperty({}, 'hidden', { value: 1 }));
console.log({ aaaaaaaaaaaaaaaaaaaaaaaaa: 1, bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb: 2, cccccccccccccccccccc: 3 });
console.log({ one: { two: { three: {} } } }, { one: { two: { three: { four: 1 } } } });
console.log({ one: { two: 1, three: [1, 2, 3] }, four: { five: 'six', seven: new Map([[1, 2]]) } });
console.log({ first: 'a long enough string to matter here', second: 'another long string, just as long' });
console.log({ f() {}, g: () => {}, async h() {}, *i() {}, async *j() {}, k: function () {} });
function withProps() {}
withProps.x = 1;
console.log(withProps, Object.assign(() => {}, { y: { z: 1 } }), Math.max, Function.prototype);
console.log(globalThis.constructor === Object, JSON, Math, Reflect);
console.log(new Proxy({ a: 1 }, { get() { throw 1; } }), new Proxy(function f() {}, {}), new Proxy([1], {}));
console.log((function () { return arguments; })(1, 'b'), (function () { return arguments; })());
console.log([Object(1), Object('abc'), Object(true), Object(1n), Object(Symbol('q'))]);
console.log(Object.assign(Object('ab'), { x: 1 }));
console.log({ __proto__: null, ['__proto__']: 1 });
function Old() { this.a = 1; }
console.log(new Old(), new (class Foo extends Map {})([[1, 2]]), new (class Bar extends Array {})(3));
Old.prototype = { b: 1 };
console.log(new Old());
console.log({ x: { y: { z: [] } } }, { x: { y: { z: [1] } } }, { x: { y: { z: new Set() } } }, { x: { y: { z: () => {} } } });
console.log({ a: 'x\ny', 'k\n': 1, 'it\'s': 2 }, ['\x1b[31mred\x1b[0m\x7f\x9b']);
console.log(['a "b" \'c\'', "a 'b'", 'a \'b\' "c" `d`', '\ud800', '\u{1f600}', 'tab\t']);
console.log(new RegExp('a/b[/]\n'), [new RegExp('')]);
