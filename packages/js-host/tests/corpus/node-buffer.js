// Node's `buffer` and `string_decoder`, and what gives buffers elsewhere.
const buffer = require("buffer");
const { StringDecoder } = require("node:string_decoder");
const { inspect } = require("util");

const attempt = (name, run) => {
  try { console.log(name, run()); } catch (error) { console.log(name, error.name, error.code, error.message); }
};
const ENCODINGS = ["utf8", "UTF-8", "ucs2", "utf16le", "latin1", "binary", "ascii", "base64", "base64url", "hex"];
const TEXTS = ["", "a", "abcd", "h\u00e9llo \u20ac \u{1f600}!", "\ud800x", "6a6B6", "zz", "YWJj", "YWI=", "YQ==YQ==", "Y W\nI-_+/", "\u0141\u0130"];

console.log("## the class");
const plain = Buffer.from("abc");
console.log(buffer.Buffer === Buffer, plain instanceof Uint8Array, plain.constructor === Buffer, Buffer.name, Buffer.length, new Buffer("x"), Buffer(2));
console.log(Buffer.isBuffer(plain), Buffer.isBuffer(new Uint8Array(1)), Object.prototype.toString.call(plain), typeof structuredClone(plain), Object.keys(plain));
console.log(plain.map((x) => x + 1), plain.filter((x) => x > 97), [...plain], plain.slice(1).constructor === Buffer);
console.log({ ...Object.getOwnPropertyDescriptor(Buffer.prototype, "toString"), value: 0 }, Buffer.poolSize, buffer.kStringMaxLength);
class Mine extends Uint8Array {}
console.log(Buffer.from(new Mine([1, 2])), Buffer.from(plain) !== plain, atob === buffer.atob);

console.log("## from text and back");
for (const encoding of ENCODINGS) {
  for (const text of TEXTS) {
    const bytes = Buffer.from(text, encoding);
    console.log(encoding, inspect(text), bytes, Buffer.byteLength(text, encoding), inspect(bytes.toString(encoding)));
  }
}
const all = Buffer.from(Array.from({ length: 256 }, (_, i) => i));
for (const encoding of ENCODINGS) console.log(encoding, inspect(all.toString(encoding)));
for (const bytes of [[0xe2, 0x82], [0xf0, 0x9f, 0x98], [0xed, 0xa0, 0x80], [0xc0, 0x80], [0x61, 0xff, 0x62]]) console.log(inspect(Buffer.from(bytes).toString()));

console.log("## other sources");
const raw = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]).buffer;
attempt("raw", () => [Buffer.from(raw, 2), Buffer.from(raw, 2, 3), Buffer.from(raw, "1", "2"), Buffer.from(raw, 1).buffer === raw]);
attempt("raw offset", () => Buffer.from(raw, 9));
attempt("raw length", () => Buffer.from(raw, 0, 9));
attempt("lists", () => [Buffer.from([1, "2", {}, -1, 1e9]), Buffer.from({ length: 2, 0: 5 }), Buffer.from({ length: "2" }), Buffer.from(new Uint16Array([1, 300]))]);
attempt("JSON", () => Buffer.from(JSON.parse(JSON.stringify(plain))));
attempt("objects", () => [Buffer.from(new String("ab")), Buffer.from({ valueOf: () => "q" }), Buffer.from({ [Symbol.toPrimitive]: () => "zz" }, "latin1")]);
for (const value of [undefined, null, 1, true, {}, new Map(), Symbol("x")]) attempt("bad", () => Buffer.from(value));
attempt("encoding", () => Buffer.from("a", "nope"));
attempt("of", () => [Buffer.of(1, 300), Buffer.copyBytesFrom(new Uint16Array([1, 2, 3]), 1, 1)]);
attempt("copyBytesFrom", () => Buffer.copyBytesFrom(1));
attempt("alloc", () => [Buffer.alloc(3), Buffer.alloc(5, "ab"), Buffer.alloc(3, 257), Buffer.alloc(3, "YQ", "base64"), Buffer.allocUnsafe(3).length, buffer.SlowBuffer(1).length]);
attempt("size", () => Buffer.alloc("1"));
attempt("no fill", () => Buffer.alloc(3, "zz", "hex"));

console.log("## numbers");
const numbers = Buffer.from([0x81, 0x02, 0x83, 0x04, 0x85, 0x06, 0x87, 0x08, 0x09]);
const place = Buffer.alloc(9);
for (const name of Object.keys(Buffer.prototype).filter((n) => n.startsWith("read")).sort()) {
  const args = /U?[Ii]nt[LB]E$/.test(name) ? [1, 5] : [1];
  const value = numbers[name](...args);
  const other = name.replace("read", "write");
  console.log(name, value, place.fill(0)[other](value, ...args), place);
  attempt(name, () => numbers[name](args.length === 2 ? 5 : 9, 5));
  if (!/Float|Double/.test(name)) attempt(other, () => place[other](typeof value === "bigint" ? 2n ** 64n : 2 ** 48, ...args));
}
for (const at of [1.5, "1", null, -1, 9, NaN]) {
  attempt("read", () => numbers.readUInt8(at));
  attempt("write", () => place.writeInt16BE(1, at));
}
for (const size of [0, 7, "2", undefined]) attempt("size", () => numbers.readIntBE(0, size));
attempt("empty", () => Buffer.alloc(1).readUInt32LE());
attempt("strings", () => [place.fill(0).writeUInt8("5"), place.writeInt8("x", 1), place.writeInt8(-1.7, 2), place]);

console.log("## searching");
const hay = Buffer.from("abcabcab\u20ac");
for (const value of ["c", "", "abc", "x", 97, 97.9 + 256, Buffer.from("ca"), new Uint8Array([98]), "\u20ac"]) {
  for (const from of [undefined, 0, 3, -1, -4, 99, -99, null, {}, "latin1"]) console.log(value, from, hay.indexOf(value, from), hay.lastIndexOf(value, from), hay.includes(value, from));
}
const wide = Buffer.from("xabc", "ucs2");
console.log(wide.indexOf("b", "ucs2"), wide.indexOf("b", 5, "ucs2"), wide.lastIndexOf("a", "ucs2"), Buffer.from("0061", "hex").indexOf("a", "ucs2"), hay.indexOf("YmM", "base64"));
attempt("value", () => hay.indexOf({}));
attempt("encoding", () => hay.indexOf("a", 0, "nope"));

console.log("## comparing and copying");
const [one, two] = [Buffer.from("abcd"), Buffer.from("xbcx")];
console.log(Buffer.compare(one, two), two.compare(one), one.compare(two, 1, 3, 1, 3), one.compare(two, 2, 1), one.compare(two, 0, 4, 3, 1), one.compare(two, 1, 2, 2), one.equals(new Uint8Array([97, 98, 99, 100])), one.equals(two));
attempt("compare", () => one.compare("a"));
attempt("compare", () => Buffer.compare(one, 1));
attempt("range", () => one.compare(two, 0, 9));
attempt("equals", () => one.equals("abcd"));
const overlapping = Buffer.from("abcdef");
console.log(overlapping.copy(overlapping, 2), overlapping, overlapping.copy(overlapping, 0, 3, 99), overlapping, one.copy(two, 9), one.copy(two, 3), two);
for (const args of [["a"], [two, -1], [two, 0, 9], [two, 0, -1], [two, 0, 0, -1]]) attempt("copy", () => one.copy(...args));
console.log(Buffer.concat([]), Buffer.concat([one, new Uint8Array([1])]), Buffer.concat([one, two], 6), Buffer.concat([one], 6));
attempt("concat", () => Buffer.concat(one));
attempt("concat", () => Buffer.concat([one, "a"]));
const part = one.subarray(1, -1);
part[0] = 0;
console.log(part, one, one.slice(-2), one.slice(3, 1), one.subarray("1", 99), part.byteOffset === one.byteOffset + 1, one.parent === one.buffer);

console.log("## changing");
const target = () => Buffer.from("........");
for (const args of [["ab"], ["ab", 2], ["ab", 2, 7], ["ab", 7, 2], ["\u20ac"], ["61", "hex"], ["ab", 1, "ucs2"], [""], [1], [-1.5], [true], [{}], [one, 1, 6], [new Uint8Array(0)], ["zz", "hex"], ["a", 0, 99], ["a", 1.5], ["a", 0, 1, 1], ["a", "nope"]]) attempt("fill", () => target().fill(...args));
for (const args of [["ab"], ["ab", 2], ["abc", 2, 1], ["abc", 7], ["\u20ac\u20ac\u20ac"], ["6162", "hex"], ["6162", 1, "hex"], ["6162", 1, 1, "hex"], ["YWJj", 0, 2, "base64"], ["abcde", 1, "ucs2"], ["a", 9], ["a", -1], ["a", 0, 9], ["a", 1.5], ["a", 0, null], [1], ["a", 0, "nope"]]) {
  attempt("write", () => { const bytes = target(); return [bytes.write(...args), bytes]; });
}
console.log(Buffer.from([1, 2, 3, 4, 5, 6, 7, 8]).swap16(), Buffer.from([1, 2, 3, 4, 5, 6, 7, 8]).swap32(), Buffer.from([1, 2, 3, 4, 5, 6, 7, 8]).swap64());
attempt("swap", () => Buffer.alloc(3).swap32());
attempt("slices", () => [hay.utf8Slice(2, 11), hay.hexSlice(0, 2), hay.latin1Slice(3), hay.base64Slice(), place.fill(0).utf8Write("ab", 1), place.latin1Write("xyz", 3, 2), place]);
attempt("slice", () => hay.hexSlice(0, 99));
attempt("toString", () => [hay.toString("latin1", 1, 3), hay.toString("utf8", 5, 2), hay.toString("utf8", -3, 2), hay.toString(undefined, "7")]);
attempt("toString", () => hay.toString("nope"));

console.log("## showing");
console.log(Buffer.alloc(0), Buffer.alloc(51), [Buffer.alloc(52)], Object.assign(Buffer.from("ab"), { x: 1, y: { z: 2 } }), Object.assign(Buffer.alloc(0), { x: 1 }));
console.log("%o %s %j", Buffer.from("ab"), Buffer.from("ab"), Buffer.from("ab"), JSON.stringify({ b: Buffer.from("ab") }));
buffer.INSPECT_MAX_BYTES = 2;
console.log(Buffer.from("abcd"), one.inspect(), String(one), one + "");
attempt("INSPECT_MAX_BYTES", () => { buffer.INSPECT_MAX_BYTES = "1"; });
buffer.INSPECT_MAX_BYTES = 50;

console.log("## the rest");
console.log(ENCODINGS.map(Buffer.isEncoding), ["", "nope", 1, undefined].map(Buffer.isEncoding));
console.log(buffer.isUtf8(hay), buffer.isUtf8(Buffer.from([0xff])), buffer.isAscii(hay), buffer.isAscii(new ArrayBuffer(2)));
attempt("isUtf8", () => buffer.isUtf8("a"));
console.log(buffer.transcode(hay, "utf8", "latin1"), buffer.transcode(one, "latin1", "ucs2"), buffer.transcode(Buffer.from("\u00e9", "latin1"), "ascii", "utf8"));
attempt("transcode", () => buffer.transcode(hay, "utf8", "hex"));
for (const [text, from, to] of [["a\u00ad\u200b\u4e00", "utf8", "latin1"], ["a\u00ad\u200b\u4e00", "utf8", "ascii"], ["\u00ad", "latin1", "ascii"], ["\u00ad", "ascii", "latin1"], ["\u00ad", "ascii", "ucs2"], ["\ud800", "ucs2", "utf8"], ["\ud800", "ucs2", "ucs2"]]) {
  attempt(`${from} ${to}`, () => buffer.transcode(Buffer.from(text, from), from, to));
}
attempt("one byte", () => buffer.transcode(Buffer.from([1]), "ucs2", "utf8"));
attempt("odd", () => [buffer.transcode(Buffer.from([1, 2, 3]), "ucs2", "ucs2"), buffer.transcode(Buffer.from([0, 0xd8, 3]), "ucs2", "ucs2")]);
attempt("byteLength", () => [Buffer.byteLength(raw), Buffer.byteLength(hay), Buffer.byteLength("abc", "nope")]);
attempt("byteLength", () => Buffer.byteLength(1));
console.log(require("url").fileURLToPathBuffer("file:///a%20b/%ff", { windows: false }), require("querystring").unescapeBuffer("a%20b%zz%ff"));

console.log("## string_decoder");
for (const encoding of ["utf8", "utf16le", "base64", "base64url", "hex", "latin1"]) {
  const decoder = new StringDecoder(encoding);
  const parts = [];
  const bytes = Buffer.from("a\u20ac\u{1f600}\u00e9", encoding === "utf16le" ? encoding : "utf8");
  for (const byte of bytes) parts.push(decoder.write(Buffer.from([byte])));
  console.log(encoding, parts, decoder.lastNeed, decoder.lastTotal, inspect(decoder.end()));
}
const decoder = new StringDecoder();
console.log(decoder.encoding, inspect(decoder.write(Buffer.from([0x61, 0xe2, 0x82]))), decoder.lastNeed, decoder.lastTotal, decoder.lastChar);
console.log(inspect(decoder.write(Buffer.from([0x62]))), inspect(decoder.write("text")), inspect(decoder.write(new Uint8Array([0xf0, 0x9f]))), inspect(decoder.end(Buffer.from([0x98]))), inspect(decoder.end()));
attempt("decoder", () => new StringDecoder("nope"));
attempt("decoder", () => new StringDecoder("utf8").write(1));
