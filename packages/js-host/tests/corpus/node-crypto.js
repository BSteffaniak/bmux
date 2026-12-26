// `crypto`: hashes, HMAC, random values, keys made of passwords, and the `crypto` of browsers.
const c = require("node:crypto");
const { inspect, promisify } = require("util");
const { Transform, Readable } = require("stream");

const T = (name, act) => {
  try { console.log(name, inspect(act(), { breakLength: Infinity })); } catch (e) { console.log(name, "!", e.name, e.code, e.message, Object.keys(e).join()); }
};
const have = ["blake2b512", "blake2s256", "md5", "sha1", "sha224", "sha256", "sha384", "sha512", "sha512-224", "sha512-256", "sha3-224", "sha3-256", "sha3-384", "sha3-512", "shake128", "shake256"];
T("names", () => { const all = c.getHashes(); return have.filter((name) => !all.includes(name)); });
T("lengths", () => ["createHash", "createHmac", "createSecretKey", "getHashes", "hkdf", "hkdfSync", "pbkdf2", "pbkdf2Sync", "randomBytes", "randomFill", "randomFillSync", "randomInt", "randomUUID", "scrypt", "scryptSync", "timingSafeEqual", "getFips", "hash", "Hash", "Hmac", "KeyObject"].map((name) => c[name].length));
T("constants", () => ({ ...c.constants }));
// Shorter than a block, a whole one, and longer.
for (const name of have) for (const size of [0, 3, 64, 136, 1000]) T(`${name} ${size}`, () => c.createHash(name).update("a".repeat(size)).digest("hex"));
for (const name of have.slice(0, -2)) for (const size of [0, 3, 64, 200]) T(`hmac ${name} ${size}`, () => c.createHmac(name, "k".repeat(size)).update("data").digest("base64"));
for (const name of ["SHA256", "sha-256", "SHA2-256", "SHA-1", "SHA1", "RSA-SHA256", "RSA-SHA1-2", "MD5", "sha512/256", "RSA-SHA512/256", "RSA-SHA512/224", "sha512-256", "SHA-512/256", "SHA3-256", "ssl3-md5", "sha256WithRSAEncryption", "nope", "", "SHAKE-128"]) T(name, () => c.createHash(name).update("").digest("hex"));

T("types", () => c.createHash());
T("types", () => c.createHash(1));
T("types", () => c.createHmac("nope", "a"));
T("types", () => c.createHmac("sha1"));
T("types", () => c.createHmac("shake128", "k"));
T("types", () => c.createHmac(1, "k"));
T("types", () => c.createHmac("sha1", [1]));
const h = c.createHash("sha1");
T("update", () => h.update());
T("update", () => h.update(1));
T("update", () => h.update("abc", "hex"));
T("update", () => h.update("a") === h);
T("copy", () => { const other = h.copy(); return [other.update("b").digest("hex"), h.copy().digest("hex"), other instanceof c.Hash]; });
T("digest", () => h.digest("hex"));
T("digest", () => h.digest());
T("update", () => h.update("a"));
T("copy", () => h.copy());
T("hmac twice", () => { const m = c.createHmac("sha1", "a"); return [m.digest("hex"), m.digest("hex"), m.digest()]; });
T("hmac over", () => { const m = c.createHmac("sha1", "a"); m.digest(); m.update("a"); });
for (const outputLength of [4, 32, 0, "a", -1]) T("size", () => c.createHash("sha256", { outputLength }).digest("hex"));
for (const outputLength of [0, 40, 1.5]) T("size", () => c.createHash("shake128", { outputLength }).digest("hex"));
T("copy size", () => c.createHash("shake256").update("a").copy({ outputLength: 5 }).digest("hex"));
for (const encoding of ["latin1", "nope", "buffer", undefined, "base64url", "BASE64"]) T(`as ${encoding}`, () => c.createHash("md5").update("YQ==", "base64").digest(encoding));
T("input", () => ["é\ud800", Buffer.from("é"), new Uint16Array([1, 2]), new DataView(new ArrayBuffer(3), 1)].map((data) => c.createHash("md5").update(data).digest("hex")));
T("input", () => c.createHash("md5").update(new ArrayBuffer(1)));
T("latin1", () => c.createHash("md5").update("é", "latin1").digest("hex"));
for (const args of [["md5", "a"], ["md5", "a", "buffer"], ["nope", "a"], ["md5", 1], ["md5", "a", "nope"], ["md5", "a", "base64url"], ["sha256", "", { outputEncoding: "hex", outputLength: 3 }], ["shake128", "", { outputLength: 3 }], ["md5", "a", 1]]) T("hash", () => c.hash(...args));
T("classes", () => [c.Hash("md5").digest("hex"), new c.Hmac("md5", "a").digest("hex"), c.createHash("md5") instanceof Transform, c.createHash("md5").readable]);

const k = c.createSecretKey(Buffer.from("abc"));
T("key", () => [k.type, k.symmetricKeySize, k.export(), k.export({ format: "jwk" }), k.equals(c.createSecretKey("616263", "hex")), k.equals(c.createSecretKey("ab")), k instanceof c.KeyObject, Object.prototype.toString.call(k)]);
T("key", () => c.createHmac("sha256", k).update("x").digest("hex") === c.createHmac("sha256", "abc").update("x").digest("hex"));
T("key", () => k.export({ format: "x" }));
T("key", () => new c.KeyObject("x"));
T("key", () => c.createSecretKey(""));
T("key", () => k.equals(1));

T("equal", () => [c.timingSafeEqual(Buffer.from("a"), Buffer.from("b")), c.timingSafeEqual(new Uint16Array([1]), new Uint8Array([1, 0])), c.timingSafeEqual(new ArrayBuffer(2), new DataView(new ArrayBuffer(2)))]);
T("equal", () => c.timingSafeEqual(Buffer.from("a"), Buffer.from("ab")));
T("equal", () => c.timingSafeEqual("a", Buffer.from("ab")));
T("equal", () => c.timingSafeEqual(Buffer.from("a"), 1));

for (const args of [[0], [-1], ["1"], [2 ** 31], [NaN], [4, 1]]) T("randomBytes", () => c.randomBytes(...args));
T("randomBytes", () => [c.randomBytes(1.5).length, c.randomBytes(100000).length, c.randomBytes(16).equals(c.randomBytes(16)), new Set(c.randomBytes(4096)).size > 250]);
T("fill", () => c.randomFillSync("a"));
T("fill", () => c.randomFillSync(Buffer.alloc(4), 5));
T("fill", () => c.randomFillSync(Buffer.alloc(4), 1, 4));
T("fill", () => c.randomFillSync(Buffer.alloc(4), "x"));
T("fill", () => c.randomFill(Buffer.alloc(1)));
T("fill", () => { const b = Buffer.alloc(64); c.randomFillSync(b, 16, 32); return [b.subarray(0, 16).every((x) => x === 0), b.subarray(16, 48).some((x) => x), b.subarray(48).every((x) => x === 0)]; });
T("fill", () => { const b = new Uint32Array(16); c.randomFillSync(b, 8); return [b.subarray(0, 8).every((x) => x === 0), b.subarray(8).some((x) => x)]; });
for (const args of [[0], [5, 5], [1.5], [0, 2 ** 48], ["a"], [3, 4], [-3, -2], [1, 1], [0, 3, 1], ["a", 1]]) T("randomInt", () => c.randomInt(...args));
T("randomInt", () => { const seen = new Set(); for (let i = 0; i < 1000; i++) seen.add(c.randomInt(-2, 3)); return [...seen].sort((a, b) => a - b); });
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
T("uuid", () => { const all = Array.from({ length: 1000 }, () => c.randomUUID()); return [all.every((one) => uuid.test(one)), new Set(all).size]; });
T("uuid", () => c.randomUUID(1));
T("uuid", () => c.randomUUID({ disableEntropyCache: 1 }));
T("uuid", () => uuid.test(c.randomUUID({ disableEntropyCache: true })));

for (const args of [["p", "s", 1000, 20, "sha1"], ["p", "s", 3, 100, "sha512"], ["p", Buffer.from("s"), 2, 7, "MD5"], ["p", "s", 1000, 20], ["p", "s", 0, 20, "sha1"], ["p", "s", 1, -1, "sha1"], ["p", "s", 1, 1, "nope"], ["p", 1, 1, 1, "sha1"], ["p", "s", "1", 1, "sha1"], ["p", "s", 1, 0, "sha1"]]) T("pbkdf2", () => c.pbkdf2Sync(...args));
T("pbkdf2", () => c.pbkdf2("p", "s", 1, 1, "sha1"));
T("pbkdf2", () => c.pbkdf2("p", "s", 1, 1, "nope", () => {}));
T("pbkdf2", () => c.pbkdf2("p", "s", 1, 1, () => {}));
for (const args of [[16], [16, { N: 1024, r: 8, p: 2 }], [100, { cost: 1024, blockSize: 4, parallelization: 1 }], [16, { N: 1000 }], [16, { N: 2 ** 20 }], [16, { N: 1024, cost: 1024 }], [], [16, 1], [16, { N: "a" }], [0], [16, { r: 0, p: 0, N: 0 }], [16, { N: 1 }], [4, { maxmem: 1000 }], [4, { N: 2 ** 15 }], [4, { N: 2 ** 15, maxmem: 2 ** 26 }], [4, { r: 1.5 }]]) T("scrypt", () => c.scryptSync("p", "s", ...args));
T("scrypt", () => c.scrypt("p", "s", 16));
for (const args of [["sha256", "k", "s", "i", 42], ["sha256", "k", "s", "i", 8161], ["nope", "k", "s", "i", 8], ["sha256", "", "s", "i", 8], ["sha256", "k", "s", "i"], ["sha256", "k", "s", "i".repeat(1025), 4], ["sha256", "k", "", "", 0], ["sha512", "k", "", "", 5], ["sha256", c.createSecretKey(Buffer.from("k")), "s", "i", 4]]) T("hkdf", () => c.hkdfSync(...args));

T("web", () => [c.webcrypto === globalThis.crypto, c.subtle === crypto.subtle, crypto, crypto.subtle, Object.prototype.toString.call(crypto), crypto.constructor === Crypto, typeof SubtleCrypto, uuid.test(crypto.randomUUID())]);
for (const array of [new Uint8Array(65537), new Float32Array(1), 1]) T("web", () => c.getRandomValues(array));
T("web", () => crypto.getRandomValues.call({}, new Uint8Array(1)));
T("web", () => crypto.getRandomValues());
T("web", () => [crypto.getRandomValues(new BigInt64Array(1)).length, crypto.getRandomValues(new Uint8Array(65536)).some((x) => x)]);
T("web", () => new Crypto());

(async () => {
  const digest = async (...args) => {
    try { const value = await crypto.subtle.digest(...args); T("digest", () => value); } catch (e) { T("digest", () => { throw e; }); }
  };
  await digest("SHA-256", new Uint8Array(1));
  await digest({ name: "sha-1" }, new ArrayBuffer(3));
  await digest("nope", new Uint8Array(1));
  await digest("SHA-1", "a");
  await digest();
  const later = async (name, ...args) => {
    try { const value = await promisify(c[name])(...args); T(name, () => value); } catch (e) { T(name, () => { throw e; }); }
  };
  await later("pbkdf2", "p", "s", 1000, 20, "sha1");
  await later("scrypt", "p", "s", 16);
  await later("scrypt", "p", "s", 16, { N: 1024 });
  await later("hkdf", "sha256", "k", "s", "i", 10);
  console.log((await promisify(c.randomBytes)(5)).length, (await promisify(c.randomFill)(Buffer.alloc(3))).length, (await promisify(c.randomInt)(5, 6)));
  // As streams.
  const stream = c.createHash("sha256");
  Readable.from(["some ", "text"]).pipe(stream).setEncoding("hex").on("data", (text) => console.log("stream", text)).on("end", () => {
    const mac = c.createHmac("sha256", "k");
    mac.on("readable", () => { const found = mac.read(); if (found) console.log("hmac", found); });
    mac.write("some ");
    mac.end("text");
  });
})();
