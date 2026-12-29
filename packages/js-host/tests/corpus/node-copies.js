// What `v8`'s classes, `structuredClone` and messages in the same thread make of values, and of
// damaged bytes. No case has more in it than Node can copy: that is in `copies.rs`.
const v8 = require('v8'), util = require('util');
const show = (v) => util.inspect(v, { depth: 9, showHidden: false, maxArrayLength: 300, maxStringLength: 200 });
const err = (e) => `!! ${e?.name}: ${e?.message}`.split('\n')[0];
const hex = (f) => { try { return f().toString('hex'); } catch (e) { return err(e); } };
const val = (f) => { try { return show(f()); } catch (e) { return err(e); } };
const plainStack = (e) => { e.stack = 'S'; return e; };
let log = []; const note = (k, v) => { log.push(k); return v; };
const cyc = { a: 1 }; cyc.self = cyc; cyc.list = [cyc, cyc];
const holes = [1, , 3]; const named = Object.assign([1, 2], { x: 1, '-1': 2, '4294967295': 3 });
const getters = { get a() { return note('a', { deep: 1 }); }, get b() { return note('b', 2); }, c: 3 };
const removing = { get a() { delete this.b; this.z = 1; return 1; }, b: 2, c: 3 };
const hiding = { get a() { Object.defineProperty(this, 'b', { value: 9, enumerable: false }); return 1; }, b: 2 };
const shrink = [1, 2, 3, 4]; Object.defineProperty(shrink, 'q', { enumerable: true, value: 1 });
const shrink2 = [{ get x() { shrink2.length = 1; return 1; } }, 2, 3];
const addel = [{ get x() { addel.push(7); addel.n = 1; return 1; } }, 2];
class K { constructor() { this.p = 1; } get q() { return 2; } } class M2 extends Map {}
const rab = new ArrayBuffer(8, { maxByteLength: 16 }); new Uint8Array(rab).set([1, 2, 3, 4, 5, 6, 7, 8]);
const u8 = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]);
const all = {
  undefined, null: null, t: true, f: false, zero: 0, mz: -0, nan: NaN, inf: Infinity, i: 5, neg: -7, max: 2147483647, min: -2147483648, over: 2147483648, frac: 1.5,
  str: 'abc', empty: '', l1: '\xe9\xff', wide: '\u20ac', wide2: 'x\u20acy', emoji: '😀', lone: '\ud800', long: 'x'.repeat(200), longw: '\u0100'.repeat(100), longw2: '\u0100'.repeat(63), longw3: '\u0100'.repeat(64),
  big0: 0n, big1: 1n, bign: -1n, big64: 2n ** 64n, bigm: -(2n ** 63n), big65: 2n ** 65n + 5n, big32: 2n ** 32n,
  obj: { a: 1, b: 'x', 3: 4, 1: 2, 4294967295: 1, 4294967294: 2, 2147483648: 1, '01': 3, '\u20ac': 1, __proto__: null }, proto: JSON.parse('{"__proto__":1}'),
  arr: [1, 'a', null, [2]], ea: [], holes, named, sparse: Object.assign([], { 5: 1, length: 9 }), undef: [undefined], ea3: new Array(3),
  cyc, date: new Date(5), datei: new Date(NaN), datef: new Date(-1.5e12), re: /a\/b[/]\n/gimsuyd, rev: /[a]/v, re0: new RegExp(''), renl: new RegExp('\n'),
  bt: Object(true), bf: Object(false), bn: Object(1.5), bs: Object('hi'), bw: Object('\u20ac'), bb: Object(-5n),
  map: new Map([[1, 'a'], [{ k: 1 }, new Set([1, 'b'])], ['m', new Map()]]), set: new Set([1, 2, [3]]), m2: new M2([[1, 2]]),
  ab: u8.buffer, rab, rview: new Uint8Array(rab), rview2: new Uint8Array(rab, 2, 3), rdv: new DataView(rab, 2), dv: new DataView(u8.buffer, 1, 3), u16: new Uint16Array(u8.buffer, 2, 2), twice: [u8, new Int8Array(u8.buffer), u8],
  f16: new Float16Array([1.5]), f32: new Float32Array([1.5]), f64: new Float64Array([1.5]), bi: new BigInt64Array([-1n]), bu: new BigUint64Array([1n]), clamped: new Uint8ClampedArray([300]), buf: Buffer.from(new Uint8Array([104, 101, 121]).buffer),
  e: plainStack(new Error('m')), te: plainStack(new TypeError('m', { cause: { a: [1] } })), e0: plainStack(new RangeError()), enx: Object.assign(plainStack(new Error('x')), { name: 'EvalError', code: 5 }), esym: (() => { const e = plainStack(new Error('a')); e.message = 7; return e; })(), enost: (() => { const e = new Error('a'); e.stack = undefined; return e; })(), ecc: (() => { let e; for (let i = 0; i < 5; i++) { e = plainStack(new Error(`e${i}`, { cause: e })); } return e; })(),
  getters, removing, hiding, shrink, shrink2, addel, k: new K(), nullp: Object.create(null), sym: { [Symbol('s')]: 1, a: 1 },
  fn: () => 1, symv: Symbol('q'), wm: new WeakMap(), ws: new WeakSet(), wr: new WeakRef({}), pr: Promise.resolve(1), prox: new Proxy({}, {}), proxa: new Proxy([], {}), gen: (function* () {})(), args: (function () { return arguments; })(1, 2),
  it: [1][Symbol.iterator](), mi: new Map().keys(), si: 'a'[Symbol.iterator](), ih: [1].values().map((x) => x), symo: Object(Symbol('w')), intl: new Intl.NumberFormat('en'), glob: 1, math: Math, json: JSON, fnin: { a: { b: function foo() {} } }, cls: class Foo {}, own: Object.assign(Object.create({ constructor: function Bar() {} }), { x() {} }),
  sab: new SharedArrayBuffer(4), sabv: new Uint8Array(new SharedArrayBuffer(4)), tagged: { [Symbol.toStringTag]: 'Blob', a: 1 }, thr: { get a() { throw new RangeError('no'); } },
  frozen: Object.freeze([1, 2]), frozo: Object.freeze({ a: 1 }), many: Object.fromEntries(Array.from({ length: 100 }, (_, i) => [`k${i}`, i])), manyarr: Array.from({ length: 50 }, (_, i) => ({ id: i, name: `n${i}`, z: i + 0.5 })), acc: Object.defineProperty([1, 2], 1, { get: () => 5, enumerable: true, configurable: true }), noenum: Object.defineProperty([1, 2, 3], 1, { enumerable: false }), url: new URL('http://a/'), usp: new URLSearchParams('a=1'),
};
const detached = new Uint8Array(4); structuredClone(detached.buffer, { transfer: [detached.buffer] }); all.det = detached; all.detb = detached.buffer;
class Views extends v8.Serializer { _writeHostObject(o) { this.writeUint32(77); this.writeRawBytes(o); } }
for (const [name, v] of Object.entries(all)) {
  log = [];
  console.log(name, 'ser', hex(() => v8.serialize(v)), log.join());
  console.log(name, 'des', val(() => v8.deserialize(v8.serialize(v))));
  console.log(name, 'sc', val(() => structuredClone(v)));
  console.log(name, 'raw', hex(() => { const s = new v8.Serializer(); s.writeHeader(); s.writeValue(v); s.writeValue(v); return s.releaseBuffer(); }));
  console.log(name, 'host', hex(() => { const s = new Views(); s._setTreatArrayBufferViewsAsHostObjects(true); s.writeValue([v]); return s.releaseBuffer(); }));
  console.log(name, 'rawd', val(() => { const s = new v8.Serializer(); s.writeHeader(); s.writeValue(v); s.writeValue([v]); const d = new v8.Deserializer(s.releaseBuffer()); d.readHeader(); return [d.readValue(), d.readValue()]; }));
}
for (const v of [new DOMException('a', 'AbortError'), new Blob(['x']), new Headers(), new AbortController().signal, new Event('x')]) console.log(val(() => { const c = structuredClone(v); return [c?.constructor?.name, c.name, c.message, c.size]; }));
// Damaged bytes: a seeded walk.
let seed = 1; const rnd = (n) => (seed = (seed * 48271) % 2147483647) % n;
const bases = ['obj', 'arr', 'named', 'map', 'set', 'te', 'ab', 'dv', 'twice', 'big65', 'wide2', 'bs', 'cyc', 'manyarr', 'rview', 'date', 'sparse', 'bb'].map((k) => { const s = new v8.Serializer(); s.writeHeader(); s.writeValue(all[k]); return s.releaseBuffer(); });
const tags = Buffer.from('oaA$@{;:\',V"cISNUZ^rmsc.B~tuDRxynzs-?_0TF\\\0');
for (let i = 0; i < 600; i++) {
  const b = Buffer.from(bases[rnd(bases.length)]);
  for (let k = rnd(3); k >= 0; k--) { const at = 2 + rnd(b.length - 2); b[at] = rnd(2) ? tags[rnd(tags.length)] : rnd(256); }
  const c = rnd(8) === 0 ? b.subarray(0, rnd(b.length)) : b;
  console.log('dmg', i, c.toString('hex').slice(0, 300), val(() => { const d = new v8.Deserializer(c); d.readHeader(); return d.readValue(); }));
}
// What a port says of each, and what comes out of it.
const { MessageChannel, receiveMessageOnPort } = require('worker_threads');
const { port1, port2 } = new MessageChannel();
for (const [name, v] of Object.entries({ ...all, headers: new Headers(), form: new FormData(), event: new MessageEvent('x'), channel: new MessageChannel(), stream: new ReadableStream(), signal: new AbortController().signal })) {
  console.log(name, 'port', val(() => { port1.postMessage(v); return receiveMessageOnPort(port2).message; }));
}
// Buffers that move: only if nothing failed.
{
  const a = new Uint8Array([1, 2]), b = new ArrayBuffer(4, { maxByteLength: 8 });
  console.log(val(() => structuredClone({ a, f() {} }, { transfer: [a.buffer] })), a.length);
  console.log(val(() => structuredClone([a, b, a.buffer], { transfer: [a.buffer, b] })), a.length, b.detached);
  console.log(val(() => structuredClone(1, { transfer: [a.buffer] })));
  const s = new v8.Serializer(), c = new ArrayBuffer(2);
  s.transferArrayBuffer(7, c);
  s.writeHeader(); s.writeValue([c, new Uint8Array(c)]); s.writeUint32(300); s.writeUint64(1, 2); s.writeDouble(0.5); s.writeRawBytes(Buffer.from('ab'));
  const bytes = s.releaseBuffer(), d = new v8.Deserializer(bytes);
  d.transferArrayBuffer(7, c);
  console.log(bytes.toString('hex'), d.readHeader(), d.getWireFormatVersion());
  const [first, view] = d.readValue();
  console.log(first === c, view.buffer === c, d.readUint32(), d.readUint64(), d.readDouble(), String(d.readRawBytes(2)));
  for (const read of ['readUint32', 'readUint64', 'readDouble', 'readValue']) console.log(read, val(() => d[read]()));
  console.log(val(() => d.readRawBytes(1)));
}
process.exit();
