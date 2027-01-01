// Node's `crypto`: hashes, HMAC, random values and keys made of passwords. The host computes them.
(function (natives, require, process) {
  "use strict";
  const errors = require("internal/errors");
  const { fail, invalidType, invalidValue, outOfRange, wantBoolean, wantFunction, wantInteger, wantObject, wantString } = errors;
  const { Buffer } = require("buffer");
  const host = natives.crypto();
  const { defineProperty, defineProperties, setPrototypeOf } = Object;
  const { isView } = ArrayBuffer;
  const isBuffer = (value) => value instanceof ArrayBuffer || (typeof SharedArrayBuffer === "function" && value instanceof SharedArrayBuffer);
  const MOST = 2 ** 31 - 1;
  const BYTES = ["ArrayBuffer", "Buffer", "TypedArray", "DataView"];

  // A `Buffer` that has the bytes of the host for itself.
  const own = (bytes) => Buffer.from(bytes.buffer, bytes.byteOffset, bytes.length);
  // For what was given as a secret: says what it is and never its value, as errors are logged.
  function invalidSecret(name, expected, value) {
    const { message } = invalidType(name, expected, value);
    return fail(TypeError, "ERR_INVALID_ARG_TYPE", typeof value === "object" || value === undefined ? message : message.replace(/ Received [^]*$/, ` Received type ${typeof value}`));
  }
  // The bytes of what may be text, for the host: text that is UTF-8 stays that.
  function bytesOf(value, name, expected = ["string", ...BYTES], encoding = undefined, invalid = invalidType) {
    if (typeof value === "string") {
      if (encoding === undefined || encoding === "utf8" || encoding === "buffer" || !Buffer.isEncoding(encoding)) return value;
      if (`${encoding}`.toLowerCase() === "hex" && value.length % 2 !== 0) {
        throw invalidValue("encoding", encoding, `is invalid for data of length ${value.length}`);
      }
      return Buffer.from(value, encoding);
    }
    if (isView(value)) return value;
    if (expected.includes("ArrayBuffer") && isBuffer(value)) return new Uint8Array(value);
    throw invalid(name, expected, value);
  }
  const written = (buffer, encoding) => (encoding && encoding !== "buffer" && Buffer.isEncoding(encoding) ? buffer.toString(encoding) : buffer);
  const invalidDigest = (name) => fail(TypeError, "ERR_CRYPTO_INVALID_DIGEST", `Invalid digest: ${name}`);
  const DATA = ["string", "Buffer", "TypedArray", "DataView"];

  // ---------- Hashes ----------

  const kHandle = Symbol("kHandle"), kState = Symbol("kState"), kFinalized = Symbol("kFinalized");
  const kSize = Symbol("kSize");

  // They are streams too, which most programs never use: only then are those compiled.
  function lazyTransform(Class) {
    const { prototype } = Class;
    for (const name of ["_readableState", "_writableState", "_events", "_eventsCount"]) {
      defineProperty(prototype, name, {
        get() {
          if (this === prototype) return undefined;
          start(this);
          return this[name];
        },
        set(value) { defineProperty(this, name, { value, writable: true, enumerable: true, configurable: true }); },
        configurable: true,
      });
    }
    function start(stream) {
      const { Transform } = require("internal/streams");
      for (const name of ["_readableState", "_writableState", "_events", "_eventsCount"]) {
        defineProperty(stream, name, { value: undefined, writable: true, enumerable: true, configurable: true });
      }
      Transform.call(stream, stream._options);
    }
    prototype._transform = function (chunk, encoding, callback) {
      this.update(chunk, encoding);
      callback();
    };
    prototype._flush = function (callback) {
      this.push(this.digest());
      callback();
    };
    // Setting what no prototype has asks for the streams: these are set on each hash.
    for (const name of ["_options", kHandle, kState]) defineProperty(prototype, name, { value: undefined, writable: true, configurable: true });
    // Last, for the same reason.
    natives.later(prototype, () => {
      const { Transform } = require("internal/streams");
      setPrototypeOf(prototype, Transform.prototype);
      setPrototypeOf(Class, Transform);
    });
  }

  // How many bytes `algorithm` gives, checked with what is asked for.
  function sizeOf(size, wanted) {
    if (wanted === undefined) return Math.abs(size);
    if (size < 0 || wanted === size) return wanted;
    return undefined;
  }

  function Hash(algorithm, options) {
    if (!new.target) return new Hash(algorithm, options);
    const from = algorithm instanceof Hash ? algorithm : undefined;
    if (!from) wantString(algorithm, "algorithm");
    const wanted = typeof options === "object" && options !== null ? options.outputLength : undefined;
    if (wanted !== undefined) wantInteger(wanted, "options.outputLength", 0, 2 ** 32 - 1);
    const known = from ? from[kState][kSize] : host.sizeOf(algorithm);
    if (known === undefined) throw new Error("Digest method not supported");
    const size = sizeOf(known, wanted);
    if (size === undefined) {
      const reason = "not XOF or invalid length", library = "digital envelope routines";
      throw Object.assign(new Error(`error:030000B2:${library}::${reason}`), { library, reason, code: "ERR_OSSL_EVP_NOT_XOF_OR_INVALID_LENGTH" });
    }
    this._options = options;
    this[kHandle] = from ? host.copy(from[kHandle]) : host.start(algorithm);
    this[kState] = { [kFinalized]: false };
    defineProperty(this[kState], kSize, { value: known });
    defineProperty(this, kSize, { value: size });
  }
  const isOver = () => fail(Error, "ERR_CRYPTO_HASH_FINALIZED", "Digest already called");
  function update(data, encoding) {
    if (this[kState][kFinalized]) throw isOver();
    host.update(this[kHandle], bytesOf(data, "data", DATA, encoding));
    return this;
  }
  Hash.prototype.copy = function (options) {
    if (this[kState][kFinalized]) throw isOver();
    return new Hash(this, options);
  };
  Hash.prototype.update = update;
  Hash.prototype.digest = function (encoding) {
    if (this[kState][kFinalized]) throw isOver();
    this[kState][kFinalized] = true;
    return written(own(host.finish(this[kHandle], this[kSize])), encoding);
  };
  lazyTransform(Hash);

  const KEY = [...["string"], ...BYTES, "KeyObject", "CryptoKey"];
  function secretIn(key) {
    if (key.type !== "secret") throw fail(TypeError, "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE", `Invalid key object type ${key.type}, expected secret.`);
    return secretOf(key);
  }
  const keyBytes = (key, encoding) => (key instanceof KeyObject ? secretIn(key) : bytesOf(key, "key", KEY, encoding, invalidSecret));

  function Hmac(algorithm, key, options) {
    if (!new.target) return new Hmac(algorithm, key, options);
    wantString(algorithm, "hmac");
    const secret = keyBytes(key, options?.encoding);
    const handle = host.start(algorithm, secret);
    if (handle === undefined) {
      if (host.sizeOf(algorithm) === undefined) throw invalidDigest(algorithm);
      throw new Error("error:00000000:lib(0)::reason(0)");
    }
    this._options = options;
    this[kHandle] = handle;
    this[kState] = { [kFinalized]: false };
  }
  Hmac.prototype.update = update;
  Hmac.prototype.digest = function (encoding) {
    const state = this[kState];
    if (state[kFinalized]) return written(Buffer.from(""), encoding);
    state[kFinalized] = true;
    return written(own(host.finish(this[kHandle], 0)), encoding);
  };
  lazyTransform(Hmac);

  function hash(algorithm, input, options) {
    wantString(algorithm, "algorithm");
    const bytes = bytesOf(input, "input", DATA);
    let encoding = "hex", wanted;
    if (typeof options === "string") encoding = options;
    else if (options !== undefined) {
      wantObject(options, "options");
      ({ outputEncoding: encoding = "hex", outputLength: wanted } = options);
    }
    wantString(encoding, "outputEncoding");
    if (encoding !== "buffer" && !Buffer.isEncoding(encoding)) throw invalidValue("outputEncoding", encoding);
    if (wanted !== undefined) wantInteger(wanted, "outputLength", 0, 2 ** 32 - 1);
    const known = host.sizeOf(algorithm);
    if (known === undefined) throw new Error(`Digest method ${algorithm} is not supported`);
    const size = sizeOf(known, wanted);
    if (size === undefined) throw new Error(`Output length ${wanted} is invalid for ${algorithm}, which does not support XOF`);
    const handle = host.start(algorithm);
    host.update(handle, bytes);
    return written(own(host.finish(handle, size)), encoding);
  }

  // ---------- Keys ----------

  let secretOf;
  const secret = Symbol("secret");
  class KeyObject {
    #type;
    constructor(type, bytes, by = undefined) {
      if (type !== "secret" && type !== "public" && type !== "private") throw invalidValue("type", type);
      if (by !== secret) throw invalidType("handle", "object", bytes);
      this.#type = type;
    }
    get type() { return this.#type; }
    static from() { throw fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", "Node's crypto.KeyObject.from() is not available in bmux js"); }
    equals(other) {
      if (!(other instanceof KeyObject)) throw invalidType("otherKeyObject", "KeyObject", other);
      if (other.type !== "secret") return false;
      const mine = secretOf(this), theirs = secretOf(other);
      return mine.length === theirs.length && host.equal(mine, theirs);
    }
  }
  defineProperty(KeyObject.prototype, Symbol.toStringTag, { value: "KeyObject", configurable: true });
  class SecretKeyObject extends KeyObject {
    #bytes;
    static { secretOf = (key) => key.#bytes; }
    constructor(bytes) {
      super("secret", bytes, secret);
      this.#bytes = bytes;
    }
    get symmetricKeySize() { return this.#bytes.length; }
    export(options) {
      if (options !== undefined) {
        wantObject(options, "options");
        errors.wantOneOf(options.format, "options.format", [undefined, "buffer", "jwk"]);
        if (options.format === "jwk") return { kty: "oct", k: this.#bytes.toString("base64url") };
      }
      return Buffer.from(this.#bytes);
    }
  }
  function createSecretKey(key, encoding) {
    const bytes = bytesOf(key, "key", typeof key === "string" ? ["string"] : BYTES, encoding, invalidSecret);
    // A copy: what becomes of the other bytes is nothing to the key.
    return new SecretKeyObject(typeof bytes === "string" ? Buffer.from(bytes) : Buffer.from(new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength)));
  }

  // Keys with two halves and their signatures.
  let pairs;
  const withPairs = () => pairs ??= require("internal/key-pairs")({ KeyObject, by: secret, bytesOf, invalidSecret, own, written, tell, createSecretKey, BYTES, DATA });
  function createPrivateKey(key) { return withPairs().createPrivateKey(key); }
  function createPublicKey(key) { return withPairs().createPublicKey(key); }
  function signOneShot(algorithm, data, key, callback) { return withPairs().signOneShot(algorithm, data, key, callback); }
  function verifyOneShot(algorithm, data, key, signature, callback) { return withPairs().verifyOneShot(algorithm, data, key, signature, callback); }
  function createSign(algorithm, options) { return new (withPairs().Sign)(algorithm, options); }
  function createVerify(algorithm, options) { return new (withPairs().Verify)(algorithm, options); }

  let ciphers;
  const withCiphers = () => ciphers ??= require("internal/ciphers")({ KeyObject, secretIn, bytesOf, own, lazyTransform, BYTES, DATA, KEY });
  function createCipheriv(cipher, key, iv, options) { return new (withCiphers().Cipheriv)(cipher, key, iv, options); }
  function createDecipheriv(cipher, key, iv, options) { return new (withCiphers().Decipheriv)(cipher, key, iv, options); }
  function getCipherInfo(nameOrNid, options) { return withCiphers().getCipherInfo(nameOrNid, options); }

  function publicEncrypt(key, buffer) { return withPairs().publicEncrypt(key, buffer); }
  function privateDecrypt(key, buffer) { return withPairs().privateDecrypt(key, buffer); }
  function generateKeyPair(type, options, callback) { withPairs().generateKeyPair(type, options, callback); }
  defineProperty(generateKeyPair, Symbol.for("nodejs.util.promisify.custom"), {
    value: (type, options) => new Promise((resolve, reject) => {
      generateKeyPair(type, options, (error, publicKey, privateKey) => { if (error) reject(error); else resolve({ publicKey, privateKey }); });
    }),
  });
  function generateKeyPairSync(type, options) { return withPairs().generateKeyPairSync(type, options); }
  function generateKey(type, options, callback) { withPairs().generateKey(type, options, callback); }
  function generateKeySync(type, options) { return withPairs().generateKeySync(type, options); }

  function timingSafeEqual() {
    const [a, b] = [0, 1].map((i) => {
      const value = arguments[i];
      if (isBuffer(value)) return new Uint8Array(value);
      if (isView(value)) return value;
      throw fail(TypeError, "ERR_INVALID_ARG_TYPE", `The "buf${i + 1}" argument must be an instance of ArrayBuffer, Buffer, TypedArray, or DataView.`);
    });
    if (a.byteLength !== b.byteLength) throw fail(RangeError, "ERR_CRYPTO_TIMING_SAFE_EQUAL_LENGTH", "Input buffers must have the same byte length");
    return host.equal(a, b);
  }

  // ---------- Random values ----------

  // Calls back later with what is there already.
  const tell = (callback, ...args) => { setImmediate(() => { callback(...args); }); };
  function wantCount(value, name, most) {
    if (typeof value !== "number") throw invalidType(name, "number", value);
    if (Number.isNaN(value) || value > most || value < 0) throw outOfRange(name, `>= 0 && <= ${most}`, value);
    return Math.trunc(value);
  }

  function randomBytes(size, callback) {
    size = wantCount(size, "size", MOST);
    if (callback !== undefined) wantFunction(callback, "callback");
    const bytes = Buffer.from(new ArrayBuffer(size));
    host.random(bytes, 0, size);
    if (callback === undefined) return bytes;
    tell(callback, null, bytes);
    return undefined;
  }
  function fill(buffer, offset, size) {
    if (!isBuffer(buffer) && !isView(buffer)) throw invalidType("buf", ["ArrayBuffer", "ArrayBufferView"], buffer);
    const unit = buffer.BYTES_PER_ELEMENT ?? 1, all = buffer.byteLength;
    const from = offset === undefined ? 0 : wantCount(offset * (typeof offset === "number" ? unit : 1) || offset, "offset", all);
    const count = size === undefined ? all - from : wantCount(typeof size === "number" ? size * unit : size, "size", MOST);
    if (from + count > all) throw outOfRange("size + offset", `<= ${all}`, from + count);
    host.random(isView(buffer) ? buffer : new Uint8Array(buffer), from, count);
    return buffer;
  }
  function randomFillSync(buffer, offset = 0, size) { return fill(buffer, offset, size); }
  function randomFill(buffer, offset, size, callback) {
    if (!isBuffer(buffer) && !isView(buffer)) throw invalidType("buf", ["ArrayBuffer", "ArrayBufferView"], buffer);
    if (typeof offset === "function") [offset, size, callback] = [undefined, undefined, offset];
    else if (typeof size === "function") [size, callback] = [undefined, size];
    else wantFunction(callback, "callback");
    fill(buffer, offset, size);
    tell(callback, null, buffer);
  }

  // Bytes for small values, as asking the system for each takes longer than the rest.
  let pool, used = 0;
  function some(count) {
    if (!pool || used + count > pool.length) {
      // Nothing is left of the old ones if the system has none now.
      pool = undefined;
      const bytes = new Uint8Array(4096);
      host.random(bytes, 0, bytes.length);
      pool = bytes;
      used = 0;
    }
    const bytes = pool.slice(used, used + count);
    // Nobody finds them there later.
    pool.fill(0, used, used += count);
    return bytes;
  }
  const RANGE = 2 ** 48;
  function randomInt(min, max, callback) {
    if (max === undefined || typeof max === "function") [min, max, callback] = [0, min, max];
    if (callback !== undefined) wantFunction(callback, "callback");
    for (const [value, name] of [[min, "min"], [max, "max"]]) if (!Number.isSafeInteger(value)) throw invalidType(name, "a safe integer", value);
    if (max <= min) throw outOfRange("max", `greater than the value of "min" (${min})`, max);
    const range = max - min;
    if (range > RANGE - 1) throw outOfRange("max - min", `<= ${RANGE - 1}`, range);
    // What is above the last whole multiple would make the first numbers more likely.
    const limit = RANGE - (RANGE % range);
    let value;
    do value = some(6).reduce((all, byte) => all * 256 + byte, 0); while (value >= limit);
    value = (value % range) + min;
    if (callback === undefined) return value;
    tell(callback, undefined, value);
    return undefined;
  }

  const HEX = Array.from({ length: 256 }, (_, i) => i.toString(16).padStart(2, "0"));
  function identifier(bytes, version) {
    bytes[6] = (bytes[6] & 0x0f) | (version << 4);
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let text = "";
    for (let i = 0; i < 16; i++) text += i === 4 || i === 6 || i === 8 || i === 10 ? `-${HEX[bytes[i]]}` : HEX[bytes[i]];
    return text;
  }
  function randomFor(options) {
    if (options !== undefined) {
      wantObject(options, "options");
      if (options.disableEntropyCache !== undefined) wantBoolean(options.disableEntropyCache, "options.disableEntropyCache");
    }
    if (!options?.disableEntropyCache) return some(16);
    const bytes = new Uint8Array(16);
    host.random(bytes, 0, 16);
    return bytes;
  }
  function randomUUID(options) { return identifier(randomFor(options), 4); }
  function randomUUIDv7(options) {
    const bytes = randomFor(options);
    let time = Date.now();
    for (let i = 5; i >= 0; i--) {
      bytes[i] = time % 256;
      time = Math.floor(time / 256);
    }
    return identifier(bytes, 7);
  }

  // ---------- Keys made of others ----------

  // What the host did, as the error or the value of a callback.
  const failed = () => new Error("Deriving bits failed");
  function derive(name, make, callback, ...args) {
    if (callback === undefined) {
      const bytes = host[name](...args);
      if (typeof bytes === "number") throw failed();
      return make(bytes);
    }
    host.later[name]((error, bytes) => {
      if (error !== undefined || typeof bytes === "number") callback(error ?? failed());
      else callback(null, make(bytes));
    }, ...args);
    return undefined;
  }

  function pbkdf2With(password, salt, iterations, keylen, digest, callback) {
    wantString(digest, "digest");
    password = bytesOf(password, "password", undefined, undefined, invalidSecret);
    salt = bytesOf(salt, "salt");
    wantInteger(iterations, "iterations", 1, MOST);
    wantInteger(keylen, "keylen", 0, MOST);
    const known = host.sizeOf(digest);
    if (known === undefined || known < 0) throw invalidDigest(digest);
    if (keylen === 0) {
      if (callback === undefined) throw failed();
      tell(callback, failed());
      return undefined;
    }
    return derive("pbkdf2", own, callback, digest, password, salt, iterations, keylen);
  }
  function pbkdf2(password, salt, iterations, keylen, digest, callback) {
    if (typeof digest === "function") [digest, callback] = [undefined, digest];
    if (digest === undefined) wantString(digest, "digest");
    wantFunction(callback, "callback");
    pbkdf2With(password, salt, iterations, keylen, digest, callback);
  }
  function pbkdf2Sync(password, salt, iterations, keylen, digest) { return pbkdf2With(password, salt, iterations, keylen, digest); }

  function hkdfWith(digest, key, salt, info, length, callback) {
    wantString(digest, "digest");
    key = key instanceof KeyObject ? secretIn(key) : bytesOf(key, "ikm", KEY, undefined, invalidSecret);
    salt = bytesOf(salt, "salt");
    info = bytesOf(info, "info");
    wantInteger(length, "length", 0, MOST);
    const size = typeof info === "string" ? Buffer.byteLength(info) : info.byteLength;
    if (size > 1024) throw outOfRange("info", "must not contain more than 1024 bytes", size);
    const known = host.sizeOf(digest);
    if (known === undefined || known < 0) throw invalidDigest(digest);
    if (length > known * 255) throw fail(RangeError, "ERR_CRYPTO_INVALID_KEYLEN", "Invalid key length");
    if (length === 0) {
      if (callback === undefined) throw failed();
      tell(callback, failed());
      return undefined;
    }
    return derive("hkdf", (bytes) => bytes.buffer, callback, digest, key, salt, info, length);
  }
  function hkdf(digest, key, salt, info, length, callback) {
    wantFunction(callback, "callback");
    hkdfWith(digest, key, salt, info, length, callback);
  }
  function hkdfSync(digest, key, salt, info, length) { return hkdfWith(digest, key, salt, info, length); }

  const COSTS = [["N", "cost", 16384], ["r", "blockSize", 8], ["p", "parallelization", 1]];
  function scryptWith(password, salt, keylen, options, callback) {
    let maxmem = 32 * 1024 * 1024;
    const costs = COSTS.map(([short, long, usual]) => {
      let value = usual;
      for (const name of [short, long]) {
        if (options?.[name] === undefined) continue;
        wantInteger(options[name], name, 0, 2 ** 32 - 1);
        if (name === long && options[short] !== undefined) {
          throw fail(TypeError, "ERR_INCOMPATIBLE_OPTION_PAIR", `Option "${short}" cannot be used in combination with option "${long}"`);
        }
        value = options[name] || usual;
      }
      return value;
    });
    if (options?.maxmem !== undefined) {
      wantInteger(options.maxmem, "maxmem", 0);
      maxmem = options.maxmem || maxmem;
    }
    password = bytesOf(password, "password", undefined, undefined, invalidSecret);
    salt = bytesOf(salt, "salt");
    wantInteger(keylen, "keylen", 0, MOST);
    const wrong = host.checkScrypt(...costs, maxmem);
    if (wrong !== 0) {
      throw fail(RangeError, "ERR_CRYPTO_INVALID_SCRYPT_PARAMS", `Invalid scrypt params${wrong === 2 ? ": error:030000AC:digital envelope routines::memory limit exceeded" : ""}`);
    }
    return derive("scrypt", own, callback, password, salt, keylen, ...costs);
  }
  function scrypt(password, salt, keylen, options, callback = undefined) {
    if (callback === undefined) [options, callback] = [undefined, options];
    wantFunction(callback, "callback");
    scryptWith(password, salt, keylen, options, callback);
  }
  defineProperty(scrypt, "length", { value: 4 });
  function scryptSync(password, salt, keylen, options = undefined) { return scryptWith(password, salt, keylen, options); }

  // Those of OpenSSL, which packages look up even where nothing uses them.
  const CIPHERS = "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:DHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-SHA256:DHE-RSA-AES128-SHA256:ECDHE-RSA-AES256-SHA384:DHE-RSA-AES256-SHA384:ECDHE-RSA-AES256-SHA256:DHE-RSA-AES256-SHA256:HIGH:!aNULL:!eNULL:!EXPORT:!DES:!RC4:!MD5:!PSK:!SRP:!CAMELLIA";
  const constants = { __proto__: null };
  for (const entry of ("OPENSSL_VERSION_NUMBER=811597856 SSL_OP_ALL=2147485776 SSL_OP_ALLOW_NO_DHE_KEX=1024 SSL_OP_ALLOW_UNSAFE_LEGACY_RENEGOTIATION=262144 "
    + "SSL_OP_CIPHER_SERVER_PREFERENCE=4194304 SSL_OP_CISCO_ANYCONNECT=32768 SSL_OP_COOKIE_EXCHANGE=8192 SSL_OP_CRYPTOPRO_TLSEXT_BUG=2147483648 "
    + "SSL_OP_DONT_INSERT_EMPTY_FRAGMENTS=2048 SSL_OP_LEGACY_SERVER_CONNECT=4 SSL_OP_NO_COMPRESSION=131072 SSL_OP_NO_ENCRYPT_THEN_MAC=524288 "
    + "SSL_OP_NO_QUERY_MTU=4096 SSL_OP_NO_RENEGOTIATION=1073741824 SSL_OP_NO_SESSION_RESUMPTION_ON_RENEGOTIATION=65536 SSL_OP_NO_SSLv2=0 "
    + "SSL_OP_NO_SSLv3=33554432 SSL_OP_NO_TICKET=16384 SSL_OP_NO_TLSv1=67108864 SSL_OP_NO_TLSv1_1=268435456 SSL_OP_NO_TLSv1_2=134217728 "
    + "SSL_OP_NO_TLSv1_3=536870912 SSL_OP_PRIORITIZE_CHACHA=2097152 SSL_OP_TLS_ROLLBACK_BUG=8388608 ENGINE_METHOD_RSA=1 ENGINE_METHOD_DSA=2 "
    + "ENGINE_METHOD_DH=4 ENGINE_METHOD_RAND=8 ENGINE_METHOD_EC=2048 ENGINE_METHOD_CIPHERS=64 ENGINE_METHOD_DIGESTS=128 "
    + "ENGINE_METHOD_PKEY_METHS=512 ENGINE_METHOD_PKEY_ASN1_METHS=1024 ENGINE_METHOD_ALL=65535 ENGINE_METHOD_NONE=0 DH_CHECK_P_NOT_SAFE_PRIME=2 "
    + "DH_CHECK_P_NOT_PRIME=1 DH_UNABLE_TO_CHECK_GENERATOR=4 DH_NOT_SUITABLE_GENERATOR=8 RSA_PKCS1_PADDING=1 RSA_NO_PADDING=3 "
    + "RSA_PKCS1_OAEP_PADDING=4 RSA_X931_PADDING=5 RSA_PKCS1_PSS_PADDING=6 RSA_PSS_SALTLEN_DIGEST=-1 RSA_PSS_SALTLEN_MAX_SIGN=-2 "
    + "RSA_PSS_SALTLEN_AUTO=-2 defaultCoreCipherList= TLS1_VERSION=769 TLS1_1_VERSION=770 TLS1_2_VERSION=771 TLS1_3_VERSION=772 "
    + "POINT_CONVERSION_COMPRESSED=2 POINT_CONVERSION_UNCOMPRESSED=4 POINT_CONVERSION_HYBRID=6 defaultCipherList=").split(" ")) {
    const [name, value] = entry.split("=");
    constants[name] = value === "" ? CIPHERS : Number(value);
  }

  const exports = {
    createHash(algorithm, options) { return new Hash(algorithm, options); },
    createHmac(algorithm, key, options) { return new Hmac(algorithm, key, options); },
    createSecretKey, getHashes: () => host.names(), hkdf, hkdfSync, pbkdf2, pbkdf2Sync, randomBytes, randomFill, randomFillSync,
    randomInt, randomUUID, randomUUIDv7, scrypt, scryptSync, timingSafeEqual, getFips: () => 0, hash, Hash, Hmac, KeyObject,
    createPrivateKey, createPublicKey, createSign, createVerify, sign: signOneShot, verify: verifyOneShot,
    publicEncrypt, privateDecrypt, generateKey, generateKeySync, generateKeyPair, generateKeyPairSync,
    createCipheriv, createDecipheriv, getCipherInfo, getCiphers: (0, () => withCiphers().getCiphers()),
    constants: Object.freeze(constants),
  };
  for (const name of ["prng", "pseudoRandomBytes", "rng"]) defineProperty(exports, name, { value: randomBytes, writable: true, configurable: true });
  for (const [name, all] of [["Sign", withPairs], ["Verify", withPairs], ["Cipheriv", withCiphers], ["Decipheriv", withCiphers]]) {
    defineProperty(exports, name, {
      get: () => all()[name],
      set(value) { defineProperty(exports, name, { value, writable: true }); },
      enumerable: true, configurable: true,
    });
  }
  defineProperties(exports, {
    fips: { get: () => 0, configurable: true },
    webcrypto: { get: () => globalThis.crypto, enumerable: true, configurable: true },
    subtle: { get: () => globalThis.crypto.subtle, enumerable: true, configurable: true },
    getRandomValues: {
      get: () => function getRandomValues(array) { return globalThis.crypto.getRandomValues(array); },
      enumerable: true, configurable: true,
    },
  });
  return exports;
})
