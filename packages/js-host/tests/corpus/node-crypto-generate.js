// New keys. They are random: what is shown is whether they work.
const c = require("node:crypto");
const { inspect, promisify } = require("util");
const T = (name, act) => {
  try { console.log(name, inspect(act(), { breakLength: Infinity, depth: 4 })); } catch (e) { console.log(name, "!", e.name, e.code, e.message); }
  // In Node what went wrong before would be told by what comes next.
  try { c.createPrivateKey("x"); } catch { }
};
const data = Buffer.from("data");
// What a key is, and whether its halves belong together.
function look(key) {
  if (typeof key === "string") return key.split("\n")[0];
  if (Buffer.isBuffer(key)) return "bytes";
  return key instanceof c.KeyObject ? [key.type, key.asymmetricKeyType, key.asymmetricKeyDetails] : [key.kty, key.crv, Object.keys(key).sort().join()];
}
function fits(type, publicKey, privateKey) {
  const open = publicKey instanceof c.KeyObject ? publicKey : undefined, closed = privateKey instanceof c.KeyObject ? privateKey : undefined;
  if (!open || !closed) return undefined;
  const hash = type === "ed25519" ? null : "sha256";
  return [c.verify(hash, data, open, c.sign(hash, data, closed)), c.createPublicKey(closed).equals(open), closed.equals(c.createPrivateKey(closed.export({ type: "pkcs8", format: "pem" })))];
}
const G = (...args) => T(`pair ${inspect(args, { breakLength: Infinity, depth: 4 })}`, () => {
  const made = c.generateKeyPairSync(...args);
  return [Object.keys(made), look(made.publicKey), look(made.privateKey), fits(args[0], made.publicKey, made.privateKey)];
});

T("names", () => ["generateKey", "generateKeySync", "generateKeyPair", "generateKeyPairSync"].map((name) => [name, c[name].name, c[name].length]));
for (const modulusLength of [1024, 1031, 2048, 100, 511, 0, -1, 1.5, "a", undefined, 2 ** 32]) G("rsa", { modulusLength });
for (const publicExponent of [3, 17, 65537, 2 ** 32 - 1, 4, 1, -1, "a", null]) G("rsa", { modulusLength: 1024, publicExponent });
G("rsa");
for (const namedCurve of ["P-256", "P-384", "P-521", "prime256v1", "secp384r1", "secp521r1", "x", "", undefined, 1, "toString"]) G("ec", { namedCurve });
for (const paramEncoding of ["named", "x", null, 1]) G("ec", { namedCurve: "P-256", paramEncoding });
G("ec");
G("ed25519");
G("ed25519", {});
for (const type of ["x", "", 1, undefined, "RSA"]) G(type, {});

// As text or bytes.
const spki = { type: "spki", format: "pem" }, pkcs8 = { type: "pkcs8", format: "der" };
for (const [type, options] of [["rsa", { modulusLength: 1024 }], ["ec", { namedCurve: "P-256" }], ["ed25519", {}]]) {
  for (const encodings of [
    { publicKeyEncoding: spki, privateKeyEncoding: pkcs8 }, { publicKeyEncoding: spki }, { privateKeyEncoding: pkcs8 }, { publicKeyEncoding: { format: "jwk" }, privateKeyEncoding: { format: "jwk" } },
    { publicKeyEncoding: { type: "pkcs1", format: "pem" } }, { privateKeyEncoding: { type: "pkcs1", format: "pem" } }, { privateKeyEncoding: { type: "sec1", format: "pem" } },
    { privateKeyEncoding: { type: "pkcs8", format: "pem", cipher: "aes-256-cbc", passphrase: "secret" } },
    { publicKeyEncoding: { type: "x", format: "pem" } }, { privateKeyEncoding: { type: "spki", format: "pem" } }, { publicKeyEncoding: { type: "spki" } }, { publicKeyEncoding: { type: "spki", format: "x" } }, { publicKeyEncoding: 1 }, { privateKeyEncoding: "a" }, { privateKeyEncoding: null },
    { privateKeyEncoding: { type: "pkcs8", format: "pem", cipher: "aes-256-cbc" } }, { privateKeyEncoding: { type: "pkcs8", format: "pem", passphrase: "a" } },
  ]) G(type, { ...options, ...encodings });
}
T("a password", () => {
  const { privateKey, publicKey } = c.generateKeyPairSync("ec", { namedCurve: "P-384", publicKeyEncoding: spki, privateKeyEncoding: { type: "pkcs8", format: "pem", cipher: "aes-128-cbc", passphrase: "secret" } });
  return [c.createPublicKey({ key: privateKey, passphrase: "secret" }).equals(c.createPublicKey(publicKey)), c.verify("sha256", data, publicKey, c.sign("sha256", data, { key: privateKey, passphrase: "secret" }))];
});
T("never the same", () => new Set(Array.from({ length: 20 }, () => c.generateKeyPairSync("ed25519").privateKey.export(pkcs8).toString("hex"))).size);

// Secret ones.
for (const args of [["aes", { length: 128 }], ["aes", { length: 192 }], ["aes", { length: 256 }], ["aes", { length: 7 }], ["aes", {}], ["aes"], ["aes", { length: "128" }], ["hmac", { length: 8 }], ["hmac", { length: 65 }], ["hmac", { length: 7 }], ["hmac", { length: 2 ** 31 }], ["hmac", { length: 64.5 }], ["hmac", {}], ["x", { length: 128 }], [1]]) {
  T(`key ${inspect(args)}`, () => { const key = c.generateKeySync(...args); return [key, key.type, key.symmetricKeySize, key.equals(c.generateKeySync("hmac", { length: 256 }))]; });
}

// Later.
T("no callback", () => c.generateKeyPair("ed25519"));
T("no callback", () => c.generateKeyPair("ed25519", {}));
T("no callback", () => c.generateKey("aes", { length: 128 }));
T("wrong at once", () => c.generateKeyPair("rsa", {}, () => console.log("never")));
T("wrong at once", () => c.generateKey("aes", { length: 1 }, () => console.log("never")));
(async () => {
  for (const [type, options] of [["rsa", { modulusLength: 1024 }], ["rsa", { modulusLength: 1024, publicExponent: 4 }], ["rsa", { modulusLength: 64 }], ["ec", { namedCurve: "P-521", publicKeyEncoding: spki }], ["ed25519", undefined], ["ed25519", {}]]) {
    await new Promise((done) => {
      let isNow = true;
      const made = c.generateKeyPair(type, options, (error, publicKey, privateKey) => {
        console.log("later", type, isNow, error?.message ?? error, publicKey && look(publicKey), privateKey && look(privateKey));
        done();
      });
      console.log("later", made);
      isNow = false;
    });
  }
  const made = await promisify(c.generateKeyPair)("ec", { namedCurve: "P-256" });
  console.log("promise", Object.keys(made), fits("ec", made.publicKey, made.privateKey));
  await promisify(c.generateKeyPair)("rsa", { modulusLength: 1 }).catch((error) => console.log("promise !", error.message));
  await promisify(c.generateKeyPair)("rsa", {}).catch((error) => console.log("promise !", error.code));
  console.log("promise", (await promisify(c.generateKey)("hmac", { length: 64 })).symmetricKeySize);
  c.generateKeyPair("ed25519", (error, publicKey) => console.log("without options", error, look(publicKey)));
})();
