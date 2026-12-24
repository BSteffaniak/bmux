// Arrays, maps, sets, typed arrays and other built-ins.
console.log([], [1, 2, 3], [, 1, , , 2, ,], new Array(5), [undefined, null], [[[[1]]]], [[[[]]]]);
console.log(Array.from({ length: 101 }, (_, i) => i));
console.log(Array.from({ length: 200 }, (_, i) => i * 1000));
console.log(Array.from({ length: 30 }, (_, i) => 'item' + i));
console.log(Array.from({ length: 27 }, (_, i) => 'x'.repeat(i % 7)));
console.log(Array.from({ length: 10 }, (_, i) => ({ id: i })));
console.log(Array.from({ length: 8 }, (_, i) => [i, i * i]));
console.log(Array.from({ length: 7 }, (_, i) => i / 3), Array.from({ length: 7 }, (_, i) => BigInt(i)));
console.log(Array.from({ length: 7 }, () => '\u6f22\u5b57'), Array.from({ length: 9 }, (_, i) => i % 2 ? 'a' : 1));
console.log(Object.assign([1, 2], { x: 1, '-1': 2 }), Object.assign(new Array(200), { 150: 1 }));
console.log(new Array(4294967295), Object.assign([], { 4000000000: 'far' }));
console.log(new Map(), new Map([['a', 1], [{ k: 1 }, new Map([[1, 2]])]]), new Set(), new Set([1, 'b', [2]]));
console.log(Object.assign(new Map([[1, 2]]), { extra: true }), { m: { n: { o: new Map([[1, 2]]) } } });
console.log(new Set(Array.from({ length: 105 }, (_, i) => i)));
console.log(new Map(Array.from({ length: 12 }, (_, i) => [i, 'value ' + i])));
console.log(new Map([[1, 2]]).entries(), new Map([[1, 2]]).keys(), new Set([5]).values(), new Set([5]).entries());
console.log([1][Symbol.iterator](), (function* g() {})(), 'a'[Symbol.iterator]());
console.log(new WeakMap(), new WeakSet(), new WeakRef({ a: 1 }));
console.log(Promise.resolve(4), Promise.resolve({ a: 1 }), new Promise(() => {}));
const rejected = Promise.reject(3);
rejected.catch(() => {});
console.log(rejected);
console.log(new Uint8Array(3), new Float64Array([1.5, -0]), new BigInt64Array(2), new Uint8Array(0), new Uint8Array(150));
console.log(new ArrayBuffer(4), new Uint8Array([1, 2, 255]).buffer, new DataView(new ArrayBuffer(2)));
console.log(new Date(0), new Date(NaN), [new Date(1e12)], Object.assign(new Date(0), { x: 1 }));
console.log(/a\/b/gi, [/x/], Object.assign(/y/, { z: 1 }), new RegExp('\n'));
class MyDate extends Date {}
class MyRegExp extends RegExp {}
class MyPromise extends Promise {}
class MySet extends Set {}
console.log(new MyDate(0), new MyRegExp('a'), MyPromise.resolve(1), new MySet([1]), new MySet());
const m = new Map();
m.set('self', m);
m.set(m, 1);
console.log(m);
const s = new Set();
s.add({ s });
console.log(s);
console.log([['a', 'b'], ['c', { d: [1, 2, { e: 1 }] }]]);
console.log({ list: Array.from({ length: 20 }, (_, i) => i), text: 'x'.repeat(100) });
console.log(['x'.repeat(90)], ['line one\nline two is here\nthree'], { t: 'line one\nline two is here\nthree' });
console.log(new Intl.NumberFormat('en') instanceof Intl.NumberFormat, new Error('m') instanceof Error);
console.log(Array.from({ length: 3 }, () => Array.from({ length: 10 }, (_, i) => i)));
console.log([1.5, 2.25, 100, -3, 4, 5, 6, 7], ['apple', 'fig', 'banana', 'kiwi', 'cherry', 'date', 'elderberry']);
