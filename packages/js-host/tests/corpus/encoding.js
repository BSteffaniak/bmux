// TextEncoder, TextDecoder and structuredClone.
const enc = new TextEncoder();
console.log(enc.encoding, enc.encode('h\u00e9\u20ac\u{1f600}\ud800'), enc.encode(), enc.encode(12));
console.log(enc.encodeInto('a\u20acb', new Uint8Array(5)), enc.encodeInto('a\u20acb', new Uint8Array(3)));
const dec = new TextDecoder();
console.log(dec.encoding, dec.fatal, dec.ignoreBOM, dec.decode(), dec.decode(new Uint8Array([0xef, 0xbb, 0xbf, 104, 105])));
console.log(dec.decode(new Uint8Array([97, 0xff, 0xe2, 0x82, 98])), new TextDecoder('utf-8', { ignoreBOM: true }).decode(new Uint8Array([0xef, 0xbb, 0xbf])).length);
const stream = new TextDecoder();
let text = '';
for (const byte of enc.encode('\u20ac\u{1f600}')) text += stream.decode(new Uint8Array([byte]), { stream: true });
console.log(text + stream.decode());
try { new TextDecoder('utf-8', { fatal: true }).decode(new Uint8Array([0xff])); } catch (e) { console.log(e.name); }
try { new TextDecoder('nope'); } catch (e) { console.log(e.name); }
console.log(new TextDecoder('utf-16le').decode(new Uint8Array([104, 0, 105, 0])), dec.decode(new Uint8Array([104, 105, 106]).subarray(1).buffer));
const shared = { n: 1 };
const source = { a: [1, , 3], d: new Date(5), r: /x/gi, m: new Map([[shared, shared]]), s: new Set([1]), big: 1n, u: undefined, bytes: new Uint8Array([1, 2]), box: Object('s'), e: new RangeError('bad') };
source.self = source;
const copy = structuredClone(source);
console.log(copy.self === copy, copy !== source, [...copy.m][0][0] === [...copy.m][0][1], 1 in copy.a, copy.e instanceof RangeError, copy.e.message);
delete copy.e;
console.log(copy);
class K { x = 1; get y() { return 2; } }
console.log(structuredClone(new K()));
for (const bad of [() => {}, Symbol('s'), { f() {} }, new WeakMap()]) {
  try { structuredClone(bad); console.log('cloned'); } catch (e) { console.log(e.name, e.code, e instanceof DOMException, e instanceof Error); }
}
const buffer = new ArrayBuffer(4);
const moved = structuredClone(buffer, { transfer: [buffer] });
console.log(moved.byteLength, buffer.byteLength);
console.log(new DOMException('m', 'AbortError').name, new DOMException('m').code, String(new DOMException('m', 'DataCloneError')));
