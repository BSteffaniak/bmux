// AES in CBC, CTR and GCM.
const c = require("node:crypto");
const { inspect } = require("util");
const { PassThrough, Readable, Transform } = require("stream");
const { pipeline } = require("stream/promises");

const T = (name, act) => {
  try { console.log(name, inspect(act(), { breakLength: Infinity })); } catch (e) {
    console.log(name, "!", e.name, e.code, e.message.split("\n")[0], e.library ?? "", e.reason ?? "");
  }
  // In Node what went wrong before would be told by what comes next.
  try { c.createPrivateKey("x"); } catch { }
};
const key = Buffer.alloc(32, 1), iv = Buffer.alloc(16, 2), nonce = Buffer.alloc(12, 2), data = Buffer.from("hello");
const GCM = "aes-256-gcm", CBC = "aes-256-cbc", CTR = "aes-256-ctr";
const ivOf = (name) => (name.includes("gcm") ? nonce : iv);
const C = (name = GCM, options = undefined, start = ivOf(name)) => c.createCipheriv(name, key, start, options);
const D = (name = GCM, options = undefined, start = ivOf(name)) => c.createDecipheriv(name, key, start, options);

T("names", () => ["createCipheriv", "createDecipheriv", "Cipheriv", "Decipheriv", "getCiphers", "getCipherInfo"].map((name) => [name, c[name].name, c[name].length]));
T("names", () => c.getCiphers().filter((name) => /^(id-)?aes-?(128|192|256)(-(cbc|ctr|gcm))?$/i.test(name)));
for (const name of ["aes-128-gcm", "id-aes256-GCM", "AES-256-CBC", "aes256", "aes-192-ctr", "nope", 427, 901, 1, undefined, {}, 1.5, "__proto__"]) T(`info ${String(name)}`, () => c.getCipherInfo(name));
for (const options of [{ keyLength: 3 }, { keyLength: 32 }, { ivLength: 7 }, { ivLength: 16 }, { ivLength: 129 }, { ivLength: "a" }, { keyLength: 1.5 }, {}, 1, null]) {
  for (const name of [GCM, CBC]) T(`info ${name} ${inspect(options)}`, () => c.getCipherInfo(name, options));
}

// Everything at once and in parts, there and back.
const text = Buffer.from(Array.from({ length: 100 }, (_, i) => i * 7));
for (const mode of ["cbc", "ctr", "gcm"]) for (const bits of [128, 192, 256]) for (const size of [0, 1, 15, 16, 17, 32, 33, 100]) {
  const name = `aes-${bits}-${mode}`, secret = text.subarray(3, 3 + bits / 8), part = text.subarray(0, size);
  T(`${name} ${size}`, () => {
    const cipher = c.createCipheriv(name, secret, ivOf(name));
    if (mode === "gcm") cipher.setAAD(text.subarray(0, size / 2));
    const all = Buffer.concat([cipher.update(part), cipher.final()]), tag = mode === "gcm" ? cipher.getAuthTag() : undefined;
    const decipher = c.createDecipheriv(name, secret, ivOf(name)), sizes = [], parts = [];
    if (mode === "gcm") decipher.setAAD(text.subarray(0, size / 2)).setAuthTag(tag);
    for (let at = 0, step = 1; at < all.length; at += step, step = (step * 5) % 23) parts.push(decipher.update(all.subarray(at, at + step)));
    parts.push(decipher.final());
    for (const { length } of parts) sizes.push(length);
    return [all.toString("base64"), tag?.toString("hex"), sizes.join(" "), Buffer.concat(parts).equals(part)];
  });
}
T("the counter goes on over its end", () => C(CTR, undefined, Buffer.alloc(16, 255)).update(text).toString("hex"));
T("the sizes of parts", () => { const cipher = C(CBC); return [1, 15, 16, 1, 31].map((n) => cipher.update(Buffer.alloc(n)).length).concat(cipher.final().length); });
T("the sizes of parts", () => { const decipher = D(CBC).setAutoPadding(false); return [16, 16, 5, 11].map((n) => decipher.update(Buffer.alloc(n)).length).concat(decipher.final().length); });

// How they are started.
for (const name of [GCM, CBC, CTR]) for (const [what, ...args] of [
  ["short key", key.subarray(16), ivOf(name)], ["short iv", key, iv.subarray(3)], ["empty iv", key, ""], ["iv null", key, null], ["no iv", key], ["nothing"], ["text", "a".repeat(32), ivOf(name)],
  ["long iv", key, Buffer.alloc(129)], ["both wrong", key.subarray(1), Buffer.alloc(129)], ["key", c.createSecretKey(key), ivOf(name)], ["number", 1, iv], ["number", key, 1], ["view", new DataView(key.buffer, key.byteOffset, 32), new Uint16Array(ivOf(name).buffer.slice(ivOf(name).byteOffset, ivOf(name).byteOffset + ivOf(name).length))],
  ["encoding", "01".repeat(32), "02".repeat(ivOf(name).length), { encoding: "hex" }],
  ...[3, 12, -1, 1.5, "a", null, NaN, 2 ** 31, 2 ** 32].map((authTagLength) => [`tag ${authTagLength}`, key, ivOf(name), { authTagLength }]), ["options null", key, ivOf(name), null], ["options 1", key, ivOf(name), 1],
]) T(`${name} ${what}`, () => { const cipher = c.createCipheriv(name, ...args); return [cipher.update(data, "utf8", "hex") + cipher.final("hex"), name === GCM ? cipher.getAuthTag() : ""]; });
for (const name of ["nope", "", 1, undefined]) T(`named ${name}`, () => c.createCipheriv(name, key, iv));
T("named nope", () => c.createDecipheriv("nope", key, iv));
T("a public key", () => c.createCipheriv(GCM, c.createPublicKey({ key: { kty: "OKP", crv: "Ed25519", x: "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo" }, format: "jwk" }), nonce));
T("without new", () => [c.Cipheriv(CBC, key, iv) instanceof c.Cipheriv, C() instanceof Transform, D() instanceof c.Decipheriv, Object.keys(C()), typeof C().setAuthTag, typeof D().getAuthTag]);

// Start values and tags of GCM.
for (const size of [1, 8, 11, 12, 13, 16, 17, 60, 127, 128]) T(`iv ${size}`, () => { const cipher = C(GCM, undefined, Buffer.alloc(size, 3)); return cipher.update(data, null, "hex") + cipher.final("hex") + cipher.getAuthTag().toString("hex"); });
for (const size of [0, 1, 3, 4, 5, 8, 11, 12, 13, 15, 16, 17]) for (const options of [undefined, { authTagLength: size }, { authTagLength: 16 }, { authTagLength: 12 }]) T(`tag ${size} ${inspect(options)}`, () => {
  const cipher = C(GCM, options?.authTagLength === size ? options : undefined), bytes = cipher.update(data);
  cipher.final();
  const tag = cipher.getAuthTag().subarray(0, size), decipher = D(GCM, options);
  decipher.setAuthTag(Buffer.concat([tag, Buffer.alloc(Math.max(0, size - 16))]));
  return [tag.length, Buffer.concat([decipher.update(bytes), decipher.final()]).toString()];
});
const sealed = (() => { const cipher = C().setAAD(data); return [Buffer.concat([cipher.update(text), cipher.final()]), cipher.getAuthTag()]; })();
const unseal = (bytes, tag, extra = data) => { const decipher = D().setAAD(extra); if (tag) decipher.setAuthTag(tag); return [decipher.update(bytes).length, decipher.final().length]; };
const changed = (bytes, at) => { bytes = Buffer.from(bytes); bytes[at] ^= 1; return bytes; };
T("right", () => unseal(...sealed));
for (const at of [0, 50, 99]) T("other bytes", () => unseal(changed(sealed[0], at), sealed[1]));
for (const at of [0, 15]) T("other tag", () => unseal(sealed[0], changed(sealed[1], at)));
T("no tag", () => unseal(sealed[0]));
T("other extra", () => unseal(...sealed, "hellp"));
T("fewer", () => unseal(sealed[0].subarray(1), sealed[1]));
for (const value of [1, undefined, null, {}, Buffer.alloc(0), "abc"]) T(`tag ${inspect(value)}`, () => D().setAuthTag(value));
T("tag", () => D().setAuthTag("00".repeat(16), "hex").constructor.name);
T("tag after data", () => { const decipher = D().setAAD(data), made = decipher.update(sealed[0]); decipher.setAuthTag(sealed[1]); return [made.equals(text), decipher.final().length]; });
T("tag twice", () => D().setAuthTag(Buffer.alloc(16)).setAuthTag(Buffer.alloc(16)));
T("tag after a wrong one", () => { const decipher = D(); try { decipher.setAuthTag("a"); } catch { } return decipher.setAuthTag(Buffer.alloc(16)).constructor.name; });
T("the tag is a copy", () => { const tag = Buffer.from(sealed[1]), decipher = D().setAAD(data).setAuthTag(tag); tag.fill(0); decipher.update(sealed[0]); return decipher.final().length; });
T("before the end", () => C().getAuthTag());
T("twice", () => { const cipher = C(); cipher.final(); cipher.getAuthTag().fill(0); return cipher.getAuthTag(); });
T("extra in parts", () => { const cipher = C().setAAD("abc").setAAD(Buffer.alloc(20)).setAAD("").setAAD("x"); cipher.update("a"); cipher.final(); return cipher.getAuthTag(); });
T("extra after nothing", () => { const cipher = C(); cipher.update(""); return cipher.setAAD(data).constructor.name; });
T("extra after data", () => { const cipher = C(); cipher.update("a"); return cipher.setAAD(data); });
for (const value of [1, undefined, null, {}]) T(`extra ${value}`, () => C().setAAD(value));
for (const options of [{ encoding: "hex" }, { plaintextLength: -1 }, { plaintextLength: 3 }, { plaintextLength: "a" }]) T(`extra ${inspect(options)}`, () => { const cipher = C().setAAD("6162", options); cipher.final(); return cipher.getAuthTag(); });

// When it is over, and what does not belong to it.
const end = (cipher) => { try { cipher.final(); } catch { } return cipher; };
for (const name of [GCM, CBC, CTR]) for (const start of [C, D]) {
  const T2 = (what, act) => T(`${start === C ? "encrypt" : "decrypt"} ${name} ${what}`, act);
  T2("update after the end", () => end(start(name)).update(data));
  T2("final after the end", () => end(start(name)).final());
  T2("padding after the end", () => end(start(name)).setAutoPadding());
  T2("extra after the end", () => end(start(name)).setAAD(data));
  T2("tag after the end", () => (start === C ? end(start(name)).getAuthTag().length : end(start(name)).setAuthTag(sealed[1])));
  T2("extra", () => start(name).setAAD(data).constructor.name);
  T2("nothing", () => [start(name).update(""), start(name).setAutoPadding(1).constructor.name]);
  T2("number", () => start(name).update(1));
  T2("ArrayBuffer", () => start(name).update(new ArrayBuffer(1)));
}

// Padding.
T("half a block", () => { const decipher = D(CBC); decipher.update("a"); return decipher.final(); });
T("no block", () => D(CBC).final());
T("no padding", () => { const decipher = D(CBC); decipher.update(Buffer.alloc(16)); return decipher.final(); });
T("not wanted", () => { const decipher = D(CBC).setAutoPadding(false); return [decipher.update(Buffer.alloc(16)), decipher.final()]; });
T("not wanted", () => D(CBC).setAutoPadding(false).final());
T("not wanted", () => { const cipher = C(CBC); cipher.update(data); return cipher.setAutoPadding(false).final(); });
T("wanted", () => [0, 1, null, "", undefined].map((value) => { const cipher = C(CBC).setAutoPadding(value); cipher.update(Buffer.alloc(16)); return cipher.final().length; }));

// Text in and out.
T("encodings", () => { const cipher = C(CTR); return [cipher.update("a", "utf8", "hex"), cipher.update("b", "latin1", "hex"), cipher.update("6162", "hex", "hex"), cipher.final("hex")]; });
T("encodings", () => { const cipher = C(CTR); return [cipher.update("a", undefined, "base64"), cipher.update("bcd", "utf8", "base64"), cipher.update("e", "utf8", "base64"), cipher.final("base64")]; });
T("encodings", () => { const cipher = C(CTR), made = cipher.update("héé", "utf8", "latin1"), decipher = D(CTR); return [...Buffer.from(made, "latin1")].map((byte) => decipher.update(Buffer.from([byte]), null, "utf8")).concat(decipher.final("utf8")); });
T("no such encoding", () => C().update("a", "utf8", "nope"));
T("no such encoding", () => C().final("nope"));
T("no such encoding", () => C().update("a", "nope").length);
T("no digits", () => C().update("abc", "hex", "hex"));
T("another encoding", () => { const cipher = C(); cipher.update("a", "utf8", "hex"); return cipher.update("a", "utf8", "base64"); });
T("another encoding", () => { const cipher = C(); cipher.update("a", "utf8", "hex"); return cipher.final("base64"); });
T("the same encoding", () => { const cipher = C(); return [cipher.update("a", "utf8", "HEX"), cipher.update("a", "utf8", "hex"), cipher.update("a"), cipher.update("a", "utf8", "buffer"), cipher.final()]; });

process.on("warning", ({ name, code, message }) => console.log("warning", name, code, message));
(async () => {
  const cipher = C(), parts = [];
  await pipeline(Readable.from([data, text]), cipher, async (source) => { for await (const part of source) parts.push(part); });
  console.log("stream", Buffer.concat(parts).toString("hex"), cipher.getAuthTag());
  for (const tag of [cipher.getAuthTag(), sealed[1]]) {
    const back = [];
    await pipeline(Readable.from(parts), D().setAuthTag(tag), async (source) => { for await (const part of source) back.push(part); })
      .then(() => console.log("stream", Buffer.concat(back).equals(Buffer.concat([data, text]))), (error) => console.log("stream !", error.name, error.code, error.message));
  }
  await pipeline(Readable.from([data]), D(CBC), new PassThrough().resume()).catch((error) => console.log("stream !", error.code, error.message));
  const last = C(CBC);
  last.setEncoding("hex");
  last.on("data", (part) => console.log("data", part));
  last.on("end", () => console.log("end"));
  last.end("hello", "utf8");
})();
