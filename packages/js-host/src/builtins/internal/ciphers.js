// Ciphers for Node's `crypto`, which is where they come from when a program first asks for one.
(function (natives, require, process) {
  "use strict";
  return ({ KeyObject, secretIn, bytesOf, own, lazyTransform, BYTES, DATA, KEY }) => {
    const { fail, invalidType, invalidValue, wantInteger, wantObject, wantString } = require("internal/errors");
    const host = natives.crypto();
    const kHandle = Symbol("kHandle"), kState = Symbol("kState");
    const ANY = ["string", ...BYTES];

    const openssl = (reason, number) => Object.assign(new Error(`error:${number}:Provider routines::${reason}`), {
      library: "Provider routines", reason, code: `ERR_OSSL_${reason.replaceAll(" ", "_").toUpperCase()}`,
      opensslErrorStack: [`error:${number}:Provider routines::${reason}`],
    });
    const invalidState = (name) => fail(Error, "ERR_CRYPTO_INVALID_STATE", `Invalid state${name === undefined ? "" : ` for operation ${name}`}`);
    const invalidTag = (size) => fail(TypeError, "ERR_CRYPTO_INVALID_AUTH_TAG", `Invalid authentication tag length: ${size}`);
    const FAULTS = [
      undefined,
      () => fail(Error, "ERR_CRYPTO_UNKNOWN_CIPHER", "Unknown cipher"),
      () => fail(TypeError, "ERR_CRYPTO_INVALID_IV", "Invalid initialization vector"),
      () => fail(RangeError, "ERR_CRYPTO_INVALID_KEYLEN", "Invalid key length"),
      () => openssl("wrong final block length", "1C80006B"),
      () => openssl("bad decrypt", "1C800064"),
      () => new Error("Unsupported state or unable to authenticate data"),
      () => new Error("Trying to add data in unsupported state"),
    ];
    function made(value) {
      if (typeof value === "number") throw FAULTS[value]();
      return value;
    }

    // What follows is the same for both: `this` is one of them.
    function begin(cipher, name, key, iv, options, encrypts) {
      wantString(name, "cipher");
      const encoding = options?.encoding, wanted = options?.authTagLength ?? undefined;
      if (wanted !== undefined && wanted !== wanted >>> 0) throw invalidValue("options.authTagLength", wanted);
      key = key instanceof KeyObject ? secretIn(key) : bytesOf(key, "key", KEY, encoding);
      iv = iv === null ? "" : bytesOf(iv, "iv", ANY);
      const handle = made(host.startCipher(name, key, iv, encrypts));
      const isGcm = host.aboutCipher(name)[2] === "gcm";
      if (isGcm && wanted !== undefined && !host.isTagSize(wanted)) throw invalidTag(wanted);
      cipher._decoder = null;
      cipher._options = options ?? undefined;
      const state = { handle, isGcm, encrypts, size: wanted, tag: undefined, isOver: false, hasData: false };
      // Not seen by `inspect`, as the tag is nothing for a log.
      Object.defineProperty(cipher, kState, { value: state });
      cipher[kHandle] = {};
    }
    function decoded(cipher, bytes, encoding, isLast) {
      if (!encoding || encoding === "buffer") return bytes;
      const { StringDecoder } = require("string_decoder");
      if (cipher._decoder === null) cipher._decoder = new StringDecoder(encoding);
      else if (cipher._decoder.encoding !== new StringDecoder(encoding).encoding) throw fail(Error, "ERR_INTERNAL_ASSERTION", "Cannot change encoding");
      return isLast ? cipher._decoder.end(bytes) : cipher._decoder.write(bytes);
    }
    const methods = {
      _transform(chunk, encoding, callback) {
        this.push(this.update(chunk, encoding));
        callback();
      },
      _flush(callback) {
        try { this.push(this.final()); } catch (error) {
          callback(error);
          return;
        }
        callback();
      },
      update(data, inputEncoding, outputEncoding) {
        const state = this[kState];
        const bytes = bytesOf(data, "data", DATA, inputEncoding);
        if (state.isOver) throw FAULTS[7]();
        if (bytes.length !== 0 && bytes.byteLength !== 0) state.hasData = true;
        return decoded(this, own(made(host.updateCipher(state.handle, bytes))), outputEncoding, false);
      },
      final(outputEncoding) {
        const state = this[kState];
        if (state.isOver) throw invalidState();
        state.isOver = true;
        const [last, tag] = made(host.finishCipher(state.handle, state.tag));
        if (tag !== undefined) state.tag = own(tag).subarray(0, state.size ?? 16);
        return decoded(this, own(last), outputEncoding, true);
      },
      setAutoPadding(autoPadding) {
        const state = this[kState];
        if (state.isOver) throw invalidState("setAutoPadding");
        host.padCipher(state.handle, Boolean(autoPadding));
        return this;
      },
    };
    function setAAD(aadbuf, options) {
      const state = this[kState], size = options?.plaintextLength;
      const bytes = bytesOf(aadbuf, "aadbuf", ANY, options?.encoding);
      if (size !== undefined && size !== null && !(Number.isInteger(size) && size >= 0 && size < 2 ** 32)) throw invalidValue("options.plaintextLength", size);
      if (!state.isGcm || state.isOver || state.hasData) throw invalidState("setAAD");
      made(host.extraOfCipher(state.handle, bytes));
      return this;
    }

    function Cipheriv(cipher, key, iv, options) {
      if (!new.target) return new Cipheriv(cipher, key, iv, options);
      begin(this, cipher, key, iv, options, true);
    }
    function Decipheriv(cipher, key, iv, options) {
      if (!new.target) return new Decipheriv(cipher, key, iv, options);
      begin(this, cipher, key, iv, options, false);
    }
    for (const Class of [Cipheriv, Decipheriv]) {
      lazyTransform(Class);
      Object.assign(Class.prototype, methods);
    }
    Cipheriv.prototype.getAuthTag = function getAuthTag() {
      const { isGcm, isOver, tag } = this[kState];
      if (!isGcm || !isOver || tag === undefined) throw invalidState("getAuthTag");
      return Buffer.from(tag);
    };
    let hasWarned = false;
    Decipheriv.prototype.setAuthTag = function setAuthTag(tag, encoding) {
      const state = this[kState];
      const bytes = bytesOf(tag, "buffer", ANY, encoding);
      if (!state.isGcm || state.isOver || state.tag !== undefined) throw invalidState("setAuthTag");
      const own = typeof bytes === "string" ? Buffer.from(bytes) : Buffer.from(new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength));
      if (!host.isTagSize(own.length) || (state.size !== undefined && state.size !== own.length)) throw invalidTag(own.length);
      if (own.length < 16 && state.size === undefined && !hasWarned) {
        hasWarned = true;
        process.emitWarning("Using AES-GCM authentication tags of less than 128 bits without specifying the authTagLength option when initializing decryption is deprecated.", "DeprecationWarning", "DEP0182");
      }
      state.tag = own;
      return this;
    };
    const { Buffer } = require("buffer");
    for (const Class of [Cipheriv, Decipheriv]) Class.prototype.setAAD = setAAD;

    function getCipherInfo(nameOrNid, options) {
      if (typeof nameOrNid !== "string" && typeof nameOrNid !== "number") throw invalidType("nameOrNid", ["string", "number"], nameOrNid);
      if (typeof nameOrNid === "number") wantInteger(nameOrNid, "nameOrNid", -(2 ** 31), 2 ** 31 - 1);
      let wantedKey, wantedIv;
      if (options !== undefined) {
        wantObject(options, "options");
        ({ keyLength: wantedKey, ivLength: wantedIv } = options);
        if (wantedKey !== undefined) wantInteger(wantedKey, "options.keyLength", -(2 ** 31), 2 ** 31 - 1);
        if (wantedIv !== undefined) wantInteger(wantedIv, "options.ivLength", -(2 ** 31), 2 ** 31 - 1);
      }
      const about = host.aboutCipher(nameOrNid);
      if (about === undefined) return undefined;
      const [name, nid, mode, keyLength] = about, isGcm = mode === "gcm";
      if (wantedKey !== undefined && wantedKey !== keyLength) return undefined;
      // Node says yes here to longer ones than it takes.
      if (wantedIv !== undefined && (isGcm ? wantedIv < 0 : wantedIv !== 16)) return undefined;
      const ivLength = wantedIv ?? (isGcm ? 12 : 16);
      return { mode, name, nid, blockSize: mode === "cbc" ? 16 : 1, ...(ivLength > 0 ? { ivLength } : {}), keyLength };
    }
    return { Cipheriv, Decipheriv, getCipherInfo, getCiphers: () => host.cipherNames() };
  };
})
