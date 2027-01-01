// Keys with a private and a public half under `crypto`, and the signatures with them. Most
// programs never need this, so `crypto` asks for it when somebody does.
(function (natives, require) {
  "use strict";
  const { fail, invalidType, invalidValue, wantFunction, wantInteger, wantObject, wantOneOf, wantString } = require("internal/errors");
  const { Buffer } = require("buffer");
  const host = natives.crypto();
  const { isView } = ArrayBuffer;
  const { defineProperty, setPrototypeOf } = Object;

  // What `crypto` has and this needs.
  return function ({ KeyObject, by, bytesOf, invalidSecret, own, written, tell, createSecretKey, BYTES, DATA }) {
    const ANY = ["string", ...BYTES], KEYS = [...ANY, "KeyObject", "CryptoKey"];

    // ---------- Errors ----------

    // As those of OpenSSL look, with its words where it has some for this.
    function openssl(number, library, reason, stack = []) {
      const message = `error:${number}:${library}::${reason}`;
      const error = new Error(message);
      if (stack.length > 0) error.opensslErrorStack = stack;
      return Object.assign(error, { library, reason, code: `ERR_OSSL_${reason.replaceAll(" ", "_").toUpperCase()}` });
    }
    const PROVIDER = "Provider routines";
    const invalidDigestHere = () => openssl("1C80007A", PROVIDER, "invalid digest");
    const invalidState = () => fail(Error, "ERR_CRYPTO_INVALID_STATE", "Not initialised");
    const keyRequired = () => fail(Error, "ERR_CRYPTO_SIGN_KEY_REQUIRED", "No key provided to sign");
    const wrongKind = (type, expected) => fail(TypeError, "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE", `Invalid key object type ${type}, expected ${expected}.`);
    const incompatible = (type, reason) => fail(Error, "ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS", `The selected key encoding ${type} ${reason}.`);
    // Its type and not what it is, as errors are logged.
    const invalidPassword = (name, value) => (value === null || value === undefined ? invalidValue(name, value) : fail(TypeError, "ERR_INVALID_ARG_VALUE", `The property '${name}' is invalid. Received type ${typeof value}`));
    const invalidJwk = (reason) => fail(TypeError, "ERR_CRYPTO_INVALID_JWK", reason);
    // In the order of `Fault`.
    const FAILED = ["error:1C8000A2:Provider routines::failed to decrypt"];
    const FAULTS = [
      undefined,
      () => openssl("1E08010C", "DECODER routines", "unsupported", ["error:1E08010C:DECODER routines::unsupported"]),
      () => fail(TypeError, "ERR_MISSING_PASSPHRASE", "Passphrase required for encrypted key"),
      () => openssl("1C800064", PROVIDER, "bad decrypt", ["error:1C800064:Provider routines::bad decrypt"]),
      () => openssl("04800068", "PEM routines", "bad password read", ["error:04800068:PEM routines::bad password read"]),
      () => incompatible("", "cannot be used for this key"),
      () => fail(Error, "ERR_CRYPTO_UNKNOWN_CIPHER", "Unknown cipher"),
      () => openssl("1C8000AE", PROVIDER, "digest not allowed"),
      () => openssl("02000070", "rsa routines", "digest too big for rsa key", ["error:1C880004:Provider routines::RSA lib"]),
      () => openssl("0200006E", "rsa routines", "data too large for key size", ["error:1C880004:Provider routines::RSA lib"]),
      () => new Error("The system has no random bytes"),
      () => new Error("error:1C8000AB:Provider routines::key size too small"),
      () => new Error("error:020000AB:rsa routines::modulus too large"),
      () => new Error("error:020000B2:rsa routines::pub exponent out of range"),
      () => openssl("03000096", "digital envelope routines", "operation not supported for this keytype"),
      () => openssl("0200006E", "rsa routines", "data too large for key size"),
      () => openssl("0200006F", "rsa routines", "data too small", FAILED),
      () => openssl("0200006C", "rsa routines", "data greater than mod len", FAILED),
      () => openssl("02000084", "rsa routines", "data too large for modulus", FAILED),
      () => openssl("02000079", "rsa routines", "oaep decoding error"),
    ];
    // These name the library in the code.
    const CODES = { 4: "ERR_OSSL_PEM_BAD_PASSWORD_READ", 8: "ERR_OSSL_RSA_DIGEST_TOO_BIG_FOR_RSA_KEY", 9: "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_KEY_SIZE",
      14: "ERR_OSSL_EVP_OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE", 15: "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_KEY_SIZE", 16: "ERR_OSSL_RSA_DATA_TOO_SMALL",
      17: "ERR_OSSL_RSA_DATA_GREATER_THAN_MOD_LEN", 18: "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_MODULUS", 19: "ERR_OSSL_RSA_OAEP_DECODING_ERROR" };
    // What the host made, unless it is the number of what went wrong.
    function made(value) {
      if (typeof value !== "number") return value;
      const error = FAULTS[value]();
      if (CODES[value] !== undefined) error.code = CODES[value];
      throw error;
    }

    // ---------- Keys ----------

    let handleOf;
    class AsymmetricKeyObject extends KeyObject {
      #handle;
      #about;
      static { handleOf = (key) => key.#handle; }
      constructor(type, handle) {
        super(type, handle, by);
        this.#handle = handle;
      }
      get asymmetricKeyType() { return (this.#about ??= host.aboutKey(this.#handle))[0]; }
      get asymmetricKeyDetails() {
        const [kind, namedCurve, modulusLength, exponent] = this.#about ??= host.aboutKey(this.#handle);
        if (kind === "rsa") return { modulusLength, publicExponent: BigInt(exponent) };
        return kind === "ec" ? { namedCurve } : {};
      }
      equals(other) {
        if (!(other instanceof KeyObject)) throw invalidType("otherKeyObject", "KeyObject", other);
        return other.type === this.type && host.samePublicKey(this.#handle, handleOf(other));
      }
      toCryptoKey(algorithm, extractable, usages) { throw fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", "KeyObject.toCryptoKey() is not available in bmux js"); }
    }
    const ONLY = { pkcs1: ["rsa", "RSA"], sec1: ["ec", "EC"] };
    // The form that `options`, which are called `at`, ask for a key of this kind.
    function formOf(kind, options, types, at) {
      const { format, type } = options;
      if (format !== "pem" && format !== "der" && format !== "jwk") throw invalidValue(`${at}.format`, format);
      if (format !== "jwk" && !types.includes(type)) throw invalidValue(`${at}.type`, type);
      if (Object.hasOwn(ONLY, type ?? "") && format !== "jwk" && kind !== ONLY[type][0]) {
        throw incompatible(type, `can only be used for ${ONLY[type][1]} keys`);
      }
      return { format, type };
    }
    function jwkOf(key) {
      const all = made(host.partsOfKey(handleOf(key))), parts = [];
      const view = new DataView(all.buffer, all.byteOffset, all.byteLength);
      for (let at = 0; at < all.length;) {
        const size = view.getUint32(at);
        parts.push(Buffer.from(all.buffer, all.byteOffset + at + 4, size).toString("base64url"));
        at += 4 + size;
      }
      all.fill(0);
      const kind = key.asymmetricKeyType;
      if (kind === "rsa") {
        const jwk = { kty: "RSA" };
        for (const [i, name] of ["n", "e", "d", "p", "q", "dp", "dq", "qi"].entries()) if (parts[i] !== undefined) jwk[name] = parts[i];
        return jwk;
      }
      if (kind === "ec") {
        const [x, y, d] = parts, jwk = { kty: "EC", x, y, crv: CURVES[key.asymmetricKeyDetails.namedCurve] };
        if (d !== undefined) jwk.d = d;
        return jwk;
      }
      const [x, d] = parts;
      return d === undefined ? { crv: "Ed25519", x, kty: "OKP" } : { crv: "Ed25519", d, x, kty: "OKP" };
    }
    const CURVES = { prime256v1: "P-256", secp384r1: "P-384", secp521r1: "P-521" };
    function write(key, { format, type }, cipher, passphrase) {
      const text = made(host.writeKey(handleOf(key), type, format === "pem", cipher, passphrase));
      return format === "pem" ? text : own(text);
    }
    // Both check `options` and give what writes such a key, for which there need be none yet.
    function writingPublic(kind, options, at) {
      const form = formOf(kind, options, ["spki", "pkcs1"], at);
      return (key) => (form.format === "jwk" ? jwkOf(key) : write(key, form));
    }
    function writingPrivate(kind, options, at) {
      const form = formOf(kind, options, ["pkcs8", "pkcs1", "sec1"], at), { format, type } = form;
      const { cipher, passphrase, encoding } = options;
      if (cipher === undefined && passphrase === undefined) return (key) => (format === "jwk" ? jwkOf(key) : write(key, form));
      if (format === "jwk" || (format === "der" && type !== "pkcs8")) throw incompatible(format === "jwk" ? "jwk" : type, "does not support encryption");
      if (typeof cipher !== "string") throw invalidValue(`${at}.cipher`, cipher);
      if (typeof passphrase !== "string" && !isView(passphrase) && !(passphrase instanceof ArrayBuffer)) throw invalidPassword(`${at}.passphrase`, passphrase);
      const password = bytesOf(passphrase, `${at}.passphrase`, ANY, encoding);
      return (key) => write(key, form, cipher, password);
    }
    class PublicKeyObject extends AsymmetricKeyObject {
      export(options) {
        wantObject(options, "options");
        return writingPublic(this.asymmetricKeyType, options, "options")(this);
      }
    }
    class PrivateKeyObject extends AsymmetricKeyObject {
      export(options) {
        wantObject(options, "options");
        return writingPrivate(this.asymmetricKeyType, options, "options")(this);
      }
    }

    // What JSON Web Keys have, as bytes.
    function partsOf(key, names, kind) {
      for (const name of names) if (typeof key[name] !== "string") throw invalidJwk(`Invalid JWK ${kind} key`);
      return names.map((name) => Buffer.from(key[name], "base64url"));
    }
    function readJwk(key, isPrivate) {
      if (typeof key !== "object" || key === null) throw invalidSecret("key.key", "object", key);
      const { kty } = key, hasPrivate = key.d !== undefined;
      let handle;
      if (kty === "RSA") handle = host.keyOfRsa(...partsOf(key, hasPrivate ? ["n", "e", "d", "p", "q", "dp", "dq", "qi"] : ["n", "e"], kty));
      else if (kty === "EC") {
        if (typeof key.crv !== "string") throw invalidJwk("Invalid JWK EC key");
        if (!Object.values(CURVES).includes(key.crv)) throw fail(TypeError, "ERR_CRYPTO_INVALID_CURVE", "Invalid EC curve name");
        handle = host.keyOfCurve(key.crv, ...partsOf(key, hasPrivate ? ["x", "y", "d"] : ["x", "y"], kty));
      } else if (kty === "OKP") {
        if (key.crv !== "Ed25519") throw invalidJwk("Invalid JWK OKP key");
        handle = host.keyOfEd25519(...partsOf(key, hasPrivate ? ["x", "d"] : ["x"], kty));
      } else throw invalidJwk(kty === undefined ? "Invalid JWK format" : `${kty} is not a supported JWK key type`);
      if (typeof handle === "number") throw invalidJwk(`Invalid JWK ${kty} key`);
      if (isPrivate) {
        if (!hasPrivate) throw invalidJwk("JWK does not contain private key material");
        return handle;
      }
      return hasPrivate ? host.publicKeyOf(handle) : handle;
    }

    function readPem(bytes, isPrivate, password) {
      const key = host.readKey(bytes, isPrivate, "pem", password);
      // OpenSSL asks for the password of a text, where it asks nobody for that of DER: none and
      // one that is too long are the same there.
      if (key === 2 || key === 4) {
        throw Object.assign(openssl("07880109", "common libcrypto routines", "interrupted or cancelled"), { code: "ERR_OSSL_CRYPTO_INTERRUPTED_OR_CANCELLED" });
      }
      return made(key);
    }
    // The key that `key` is or describes: the private one, or the public one or that of a
    // private one. `objects` says whether it may be a key already.
    function read(key, isPrivate, objects) {
      let name = "key", options;
      const check = (value) => {
        if (value instanceof KeyObject) {
          if (!objects) throw invalidSecret(name, ANY, value);
          if (value.type === "secret" || (isPrivate && value.type !== "private")) throw wrongKind(value.type, isPrivate ? "private" : "private or public");
          return handleOf(value);
        }
        return undefined;
      };
      let handle = check(key);
      if (handle !== undefined) return handle;
      if (typeof key !== "string" && !isView(key) && !(key instanceof ArrayBuffer)) {
        if (typeof key !== "object" && typeof key !== "function") throw invalidSecret(name, objects ? KEYS : ANY, key);
        const { key: data } = key;
        options = key;
        key = data;
        handle = check(key);
        name = "key.key";
        if (handle !== undefined) return handle;
        const { format } = options;
        if (format === "jwk") return readJwk(key, isPrivate);
        if (typeof key !== "string" && !isView(key) && !(key instanceof ArrayBuffer)) throw invalidSecret(name, objects ? KEYS : ANY, key);
        if (format !== undefined && format !== "pem" && format !== "der") throw invalidValue("key.format", format);
        const { type, passphrase, encoding } = options;
        const types = isPrivate ? ["pkcs8", "pkcs1", "sec1"] : ["pkcs8", "pkcs1", "sec1", "spki"];
        if (type === undefined ? format === "der" : !types.includes(type)) throw invalidValue("key.type", type);
        if (passphrase !== undefined && typeof passphrase !== "string" && !isView(passphrase) && !(passphrase instanceof ArrayBuffer)) {
          throw invalidPassword("key.passphrase", passphrase);
        }
        const password = passphrase === undefined ? undefined : bytesOf(passphrase, "key.passphrase", ANY, encoding);
        const bytes = bytesOf(key, name, ANY, encoding);
        return format === "der" ? made(host.readKey(bytes, isPrivate, type, password)) : readPem(bytes, isPrivate, password);
      }
      return readPem(bytesOf(key, name, ANY), isPrivate);
    }
    function createPrivateKey(key) { return new PrivateKeyObject("private", read(key, true, false)); }
    function createPublicKey(key) {
      const given = key instanceof KeyObject ? key : key?.key instanceof KeyObject ? key.key : undefined;
      if (given === undefined) return new PublicKeyObject("public", read(key, false, true));
      if (given.type !== "private") throw wrongKind(given.type, "private");
      return new PublicKeyObject("public", host.publicKeyOf(handleOf(given)));
    }

    // ---------- New keys ----------

    const KNOWN = ["rsa-pss", "dsa", "dh", "x25519", "x448", "ed448"];
    // Checks everything, and gives what the host has to make and how the two are given.
    function planOf(type, options) {
      wantString(type, "type");
      if (KNOWN.includes(type)) throw fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", `Keys of the type '${type}' are not available in bmux js`);
      if (type !== "rsa" && type !== "ec" && type !== "ed25519") throw invalidValue("type", type, "must be a supported key type");
      if (options !== undefined || type !== "ed25519") wantObject(options, "options");
      const writings = ["public", "private"].map((half) => {
        const name = `${half}KeyEncoding`, at = `options.${name}`, encoding = options?.[name];
        if (encoding === undefined || encoding === null) return undefined;
        if (typeof encoding !== "object") throw invalidValue(at, encoding);
        return (half === "public" ? writingPublic : writingPrivate)(type, encoding, at);
      });
      let curve = "", bits = 0, exponent = 0;
      if (type === "rsa") {
        ({ modulusLength: bits, publicExponent: exponent } = options);
        wantInteger(bits, "options.modulusLength", 0, 2 ** 32 - 1);
        if (exponent === undefined || exponent === null) exponent = 65537;
        else wantInteger(exponent, "options.publicExponent", 0, 2 ** 32 - 1);
      } else if (type === "ec") {
        const { namedCurve, paramEncoding } = options;
        wantString(namedCurve, "options.namedCurve");
        if (paramEncoding !== undefined && paramEncoding !== null && paramEncoding !== "named" && paramEncoding !== "explicit") throw invalidValue("options.paramEncoding", paramEncoding);
        if (paramEncoding === "explicit") throw fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", "Keys that describe their curve are not available in bmux js");
        curve = Object.hasOwn(CURVES, namedCurve) ? CURVES[namedCurve] : namedCurve;
        if (!Object.values(CURVES).includes(curve)) throw fail(TypeError, "ERR_CRYPTO_INVALID_CURVE", "Invalid EC curve name");
      }
      const finish = (handle) => {
        const keys = [new PublicKeyObject("public", host.publicKeyOf(made(handle))), new PrivateKeyObject("private", handle)];
        return keys.map((key, i) => (writings[i] === undefined ? key : writings[i](key)));
      };
      return { args: [type, curve, bits, exponent], finish };
    }
    function generateKeyPairSync(type, options) {
      const { args, finish } = planOf(type, options);
      const [publicKey, privateKey] = finish(host.makeKey(...args));
      return { publicKey, privateKey };
    }
    function generateKeyPair(type, options, callback) {
      if (typeof options === "function") [options, callback] = [undefined, options];
      wantFunction(callback, "callback");
      const { args, finish } = planOf(type, options);
      host.later.makeKey((error, handle) => {
        let keys;
        try {
          if (error !== undefined) throw error;
          keys = finish(handle);
        } catch (e) {
          callback(e);
          return;
        }
        callback(null, ...keys);
      }, ...args);
    }
    function generateKeySync(type, options) {
      wantString(type, "type");
      wantObject(options, "options");
      const { length } = options;
      if (type === "aes") wantOneOf(length, "options.length", [128, 192, 256]);
      else if (type === "hmac") wantInteger(length, "options.length", 8, 2 ** 31 - 1);
      else throw invalidValue("type", type, "must be a supported key type");
      const bytes = new Uint8Array(Math.floor(length / 8));
      host.random(bytes, 0, bytes.length);
      const key = createSecretKey(bytes);
      bytes.fill(0);
      return key;
    }
    function generateKey(type, options, callback) {
      if (typeof options === "function") [options, callback] = [undefined, options];
      wantFunction(callback, "callback");
      tell(callback, null, generateKeySync(type, options));
    }

    // ---------- Encryption ----------

    const OAEP = 4;
    // `name` is that of the host for it.
    function crypt(name, key, buffer, isPrivate) {
      const handle = read(key, isPrivate, true), options = typeof key === "object" && !isView(key) && !(key instanceof KeyObject) ? key : {};
      const { oaepHash = "sha1", oaepLabel, encoding } = options, padding = options.padding || OAEP;
      if (padding === 3) throw fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", "RSA without a padding is not available in bmux js");
      wantString(oaepHash, "key.oaepHash");
      const label = oaepLabel === undefined ? undefined : bytesOf(oaepLabel, "key.oaepLabel", ANY, encoding);
      const bytes = bytesOf(buffer, "buffer", ANY, encoding);
      if (padding !== PKCS1 && padding !== OAEP) throw Object.assign(openssl("02000076", "rsa routines", "unknown padding type"), { code: "ERR_OSSL_RSA_UNKNOWN_PADDING_TYPE" });
      const isOaep = padding === OAEP, size = isOaep ? host.sizeOf(oaepHash) : 1;
      if (size === undefined) throw Object.assign(new Error("Invalid digest used"), { code: "ERR_OSSL_EVP_INVALID_DIGEST" });
      if (size < 0) throw Object.assign(openssl("020000B5", "rsa routines", "invalid length"), { code: "ERR_OSSL_RSA_INVALID_LENGTH" });
      const result = host[name](handle, bytes, isOaep ? oaepHash : undefined, label);
      try { return own(made(result)); } catch (error) {
        // OpenSSL says for OAEP alone that decrypting failed, too.
        if (!isOaep) delete error.opensslErrorStack;
        throw error;
      }
    }
    const publicEncrypt = (key, buffer) => crypt("sealBytes", key, buffer, false);
    const privateDecrypt = (key, buffer) => crypt("openBytes", key, buffer, true);

    // ---------- Signatures ----------

    const PKCS1 = 1, PSS = 6;
    // How options say it is done, with everything checked before the key is read.
    function mannerOf(options) {
      const padding = options.padding, { saltLength, dsaEncoding } = options;
      const isNumber = (value) => value === undefined || value === value << 0;
      if (!isNumber(padding)) throw invalidValue("options.padding", padding);
      if (!isNumber(saltLength)) throw invalidValue("options.saltLength", saltLength);
      if (dsaEncoding !== undefined && dsaEncoding !== "der" && dsaEncoding !== "ieee-p1363") throw invalidValue("options.dsaEncoding", dsaEncoding);
      return { padding, salt: saltLength, plain: dsaEncoding === "ieee-p1363" };
    }
    // The salt for the host; `undefined` is the other padding.
    function saltOf({ padding = PKCS1, salt = -2 }) {
      if (padding === PKCS1) return undefined;
      if (padding !== PSS) {
        throw padding === 3 ? openssl("1C8000A8", PROVIDER, "invalid padding mode") : openssl("1C8000A5", PROVIDER, "illegal or unsupported padding mode");
      }
      if (salt < -4) throw openssl("1C800070", PROVIDER, "invalid salt length");
      return salt;
    }
    function run(key, algorithm, digest, manner, signature) {
      const isRsa = host.aboutKey(key)[0] === "rsa", salt = isRsa ? saltOf(manner) : undefined;
      if (signature === undefined) return own(made(host.signHash(key, algorithm, digest, salt, manner.plain)));
      return made(host.verifyHash(key, algorithm, digest, signature, salt, manner.plain));
    }

    // Both are streams, but without what the others of `crypto` put off: whoever makes one uses it.
    const { Writable } = require("internal/streams");
    const kHash = Symbol("hash"), kName = Symbol("name");
    function start(self, algorithm, options) {
      wantString(algorithm, "algorithm");
      const hash = host.start(algorithm);
      if (hash === undefined) throw fail(TypeError, "ERR_CRYPTO_INVALID_DIGEST", "Invalid digest");
      for (const [name, value] of [[kHash, hash], [kName, algorithm]]) defineProperty(self, name, { value, writable: true });
      Writable.call(self, options);
    }
    function update(data, encoding) {
      if (typeof encoding === "string" && encoding.toLowerCase() === "hex" && typeof data === "string" && data.length % 2 !== 0) {
        throw fail(TypeError, "ERR_INVALID_ARG_VALUE", `The argument 'encoding' is invalid for data of length ${data.length}. Received '${encoding}'`);
      }
      const bytes = bytesOf(data, "data", DATA, encoding);
      if (this[kHash] === undefined) throw invalidState();
      host.update(this[kHash], bytes);
      return this;
    }
    function take(chunk, encoding, callback) {
      this.update(chunk, encoding);
      callback();
    }
    function finish(self) {
      const hash = self[kHash];
      if (hash === undefined) throw invalidState();
      self[kHash] = undefined;
      return host.finish(hash, Math.abs(host.sizeOf(self[kName])));
    }
    const isEd = (key) => host.aboutKey(key)[0] === "ed25519";
    const unsupported = () => fail(Error, "ERR_CRYPTO_UNSUPPORTED_OPERATION", "Unsupported crypto operation");
    function stream(Class, method) {
      setPrototypeOf(Class.prototype, Writable.prototype);
      setPrototypeOf(Class, Writable);
      Object.assign(Class.prototype, { _write: take, update, ...method });
    }

    function Sign(algorithm, options) {
      if (!new.target) return new Sign(algorithm, options);
      start(this, algorithm, options);
    }
    stream(Sign, {
      sign(options, encoding) {
        if (!options) throw keyRequired();
        const manner = mannerOf(options), key = read(options, true, true);
        if (this[kHash] === undefined) throw invalidState();
        if (isEd(key)) throw unsupported();
        const signature = run(key, this[kName], finish(this), manner);
        if (encoding && encoding !== "buffer" && !Buffer.isEncoding(encoding)) throw fail(TypeError, "ERR_UNKNOWN_ENCODING", `Unknown encoding: ${encoding}`);
        return written(signature, encoding);
      },
    });
    function Verify(algorithm, options) {
      if (!new.target) return new Verify(algorithm, options);
      start(this, algorithm, options);
    }
    stream(Verify, {
      verify(options, signature, encoding) {
        const manner = typeof options === "object" && options !== null ? mannerOf(options) : {};
        const key = read(options, false, true);
        signature = bytesOf(signature, "signature", ANY, encoding === "hex" && signature?.length % 2 ? "latin1" : encoding);
        if (this[kHash] === undefined) throw invalidState();
        if (isEd(key)) throw unsupported();
        return run(key, this[kName], finish(this), manner, signature);
      },
    });

    function wantAlgorithm(algorithm) {
      if (algorithm === null || algorithm === undefined) return undefined;
      wantString(algorithm, "algorithm");
      if (host.sizeOf(algorithm) === undefined) throw fail(TypeError, "ERR_CRYPTO_INVALID_DIGEST", `Invalid digest: ${algorithm}`);
      return algorithm;
    }
    // At once, or for a callback.
    function once(algorithm, data, key, manner, signature, callback) {
      const act = () => {
        if (isEd(key)) {
          if (algorithm !== undefined) throw invalidDigestHere();
          if (signature === undefined) return own(made(host.signBytes(key, data)));
          return made(host.verifyBytes(key, data, signature));
        }
        const name = algorithm ?? "sha256", size = host.sizeOf(name);
        if (size < 0 && host.aboutKey(key)[0] === "ec") throw invalidDigestHere();
        const hash = host.start(name);
        host.update(hash, data);
        return run(key, name, host.finish(hash, Math.abs(size)), manner, signature);
      };
      if (callback === undefined) return act();
      let result, error = null;
      try { result = act(); } catch (e) { error = e; }
      if (error === null) tell(callback, null, result);
      else tell(callback, error);
      return undefined;
    }
    function checked(options) {
      const manner = mannerOf(options);
      if (options.context !== undefined) throw fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", "Signatures with a context are not available in bmux js");
      return manner;
    }
    function signOneShot(algorithm, data, key, callback) {
      algorithm = wantAlgorithm(algorithm);
      if (callback !== undefined) wantFunction(callback, "callback");
      data = bytesOf(data, "data", ANY);
      if (!key) throw keyRequired();
      const manner = checked(key);
      return once(algorithm, data, read(key, true, true), manner, undefined, callback);
    }
    function verifyOneShot(algorithm, data, key, signature, callback) {
      algorithm = wantAlgorithm(algorithm);
      if (callback !== undefined) wantFunction(callback, "callback");
      data = bytesOf(data, "data", ANY);
      const manner = checked(key);
      signature = bytesOf(signature, "signature", ANY);
      return once(algorithm, data, read(key, false, true), manner, signature, callback);
    }
    return { createPrivateKey, createPublicKey, generateKey, generateKeySync, generateKeyPair, generateKeyPairSync, publicEncrypt, privateDecrypt, signOneShot, verifyOneShot, Sign, Verify };
  };
})
