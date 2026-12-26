// The `crypto` of browsers: random values and hashes.
(function (natives, require, process) {
  "use strict";
  const { fail } = require("internal/errors");
  const { defineProperty } = Object;
  const host = natives.crypto();
  const secret = {};
  const refused = (code, message) => fail(TypeError, code, message);
  const illegal = () => refused("ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor");
  const wrongThis = (type) => refused("ERR_INVALID_THIS", `Value of "this" must be of type ${type}`);
  function wantArguments(count, given, method, Class) {
    if (given < count) throw refused("ERR_MISSING_ARGS", `Failed to execute '${method}' on '${Class}': ${count} argument${count === 1 ? "" : "s"} required, but only ${given} present.`);
  }
  const HASHES = { "SHA-1": "sha1", "SHA-256": "sha256", "SHA-384": "sha384", "SHA-512": "sha512", "SHA3-256": "sha3-256", "SHA3-384": "sha3-384", "SHA3-512": "sha3-512" };
  const INTEGERS = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, BigInt64Array, BigUint64Array];

  class SubtleCrypto {
    #is = true;
    constructor(by) { if (by !== secret) throw illegal(); }
    async digest(algorithm, data) {
      if (!(#is in this)) throw wrongThis("SubtleCrypto");
      wantArguments(2, arguments.length, "digest", "SubtleCrypto");
      const isBuffer = data instanceof ArrayBuffer;
      if (!isBuffer && !ArrayBuffer.isView(data)) {
        throw refused("ERR_INVALID_ARG_TYPE", "Failed to execute 'digest' on 'SubtleCrypto': 2nd argument is not instance of ArrayBuffer, Buffer, TypedArray, or DataView.");
      }
      const name = `${typeof algorithm === "object" && algorithm !== null ? algorithm.name : algorithm}`.toUpperCase();
      if (!Object.hasOwn(HASHES, name)) throw new DOMException("Unrecognized algorithm name", "NotSupportedError");
      const hash = host.start(HASHES[name]);
      host.update(hash, isBuffer ? new Uint8Array(data) : data);
      return host.finish(hash, 0).buffer;
    }
  }
  for (const name of ["encrypt", "decrypt", "sign", "verify", "generateKey", "deriveKey", "deriveBits", "importKey", "exportKey", "wrapKey", "unwrapKey"]) {
    const method = { async [name]() { throw fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", `crypto.subtle.${name}() is not available in bmux js`); } }[name];
    defineProperty(SubtleCrypto.prototype, name, { value: method, writable: true, configurable: true });
  }
  const subtle = new SubtleCrypto(secret);

  class Crypto {
    #is = true;
    constructor(by) { if (by !== secret) throw illegal(); }
    get subtle() {
      if (!(#is in this)) throw wrongThis("Crypto");
      return subtle;
    }
    getRandomValues(array) {
      if (!(#is in this)) throw wrongThis("Crypto");
      wantArguments(1, arguments.length, "getRandomValues", "Crypto");
      if (!INTEGERS.some((Class) => array instanceof Class)) {
        throw new DOMException("The data argument must be an integer-type TypedArray", "TypeMismatchError");
      }
      if (array.byteLength > 65536) throw new DOMException("The requested length exceeds 65,536 bytes", "QuotaExceededError");
      host.random(array, 0, array.byteLength);
      return array;
    }
    randomUUID(options) {
      if (!(#is in this)) throw wrongThis("Crypto");
      return require("crypto").randomUUID(options);
    }
  }
  for (const [Class, names] of [[SubtleCrypto, Object.getOwnPropertyNames(SubtleCrypto.prototype)], [Crypto, ["subtle", "getRandomValues", "randomUUID"]]]) {
    for (const name of names) if (name !== "constructor") defineProperty(Class.prototype, name, { enumerable: true });
    defineProperty(Class.prototype, Symbol.toStringTag, { value: Class.name, configurable: true });
  }
  return { Crypto, SubtleCrypto, crypto: new Crypto(secret) };
})
