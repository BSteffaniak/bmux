// Node's `zlib`. The names and errors follow its documentation; the messages and what comes in
// which event also Node's lib/zlib.js (MIT licensed, © Node.js contributors), since packages look
// at them.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, outOfRange, wantFunction, wantInteger } = require("internal/errors");
  const { Buffer, kMaxLength } = require("buffer");
  const { defineProperty, setPrototypeOf, freeze } = Object;
  const { isView } = ArrayBuffer;
  const host = natives.zlib();

  const constants = Object.assign(Object.create(null), {
    Z_NO_FLUSH: 0, Z_PARTIAL_FLUSH: 1, Z_SYNC_FLUSH: 2, Z_FULL_FLUSH: 3, Z_FINISH: 4, Z_BLOCK: 5, Z_OK: 0, Z_STREAM_END: 1, Z_NEED_DICT: 2,
    Z_ERRNO: -1, Z_STREAM_ERROR: -2, Z_DATA_ERROR: -3, Z_MEM_ERROR: -4, Z_BUF_ERROR: -5, Z_VERSION_ERROR: -6, Z_NO_COMPRESSION: 0, Z_BEST_SPEED: 1,
    Z_BEST_COMPRESSION: 9, Z_DEFAULT_COMPRESSION: -1, Z_FILTERED: 1, Z_HUFFMAN_ONLY: 2, Z_RLE: 3, Z_FIXED: 4, Z_DEFAULT_STRATEGY: 0,
    ZLIB_VERNUM: 4896, DEFLATE: 1, INFLATE: 2, GZIP: 3, GUNZIP: 4, DEFLATERAW: 5, INFLATERAW: 6, UNZIP: 7, BROTLI_DECODE: 8, BROTLI_ENCODE: 9,
    ZSTD_DECOMPRESS: 11, ZSTD_COMPRESS: 10, Z_MIN_WINDOWBITS: 8, Z_MAX_WINDOWBITS: 15, Z_DEFAULT_WINDOWBITS: 15, Z_MIN_CHUNK: 64,
    Z_MAX_CHUNK: Infinity, Z_DEFAULT_CHUNK: 16384, Z_MIN_MEMLEVEL: 1, Z_MAX_MEMLEVEL: 9, Z_DEFAULT_MEMLEVEL: 8, Z_MIN_LEVEL: -1, Z_MAX_LEVEL: 9,
    Z_DEFAULT_LEVEL: -1, BROTLI_OPERATION_PROCESS: 0, BROTLI_OPERATION_FLUSH: 1, BROTLI_OPERATION_FINISH: 2, BROTLI_OPERATION_EMIT_METADATA: 3,
    BROTLI_PARAM_MODE: 0, BROTLI_MODE_GENERIC: 0, BROTLI_MODE_TEXT: 1, BROTLI_MODE_FONT: 2, BROTLI_DEFAULT_MODE: 0, BROTLI_PARAM_QUALITY: 1,
    BROTLI_MIN_QUALITY: 0, BROTLI_MAX_QUALITY: 11, BROTLI_DEFAULT_QUALITY: 11, BROTLI_PARAM_LGWIN: 2, BROTLI_MIN_WINDOW_BITS: 10,
    BROTLI_MAX_WINDOW_BITS: 24, BROTLI_LARGE_MAX_WINDOW_BITS: 30, BROTLI_DEFAULT_WINDOW: 22, BROTLI_PARAM_LGBLOCK: 3, BROTLI_MIN_INPUT_BLOCK_BITS: 16,
    BROTLI_MAX_INPUT_BLOCK_BITS: 24, BROTLI_PARAM_DISABLE_LITERAL_CONTEXT_MODELING: 4, BROTLI_PARAM_SIZE_HINT: 5, BROTLI_PARAM_LARGE_WINDOW: 6,
    BROTLI_PARAM_NPOSTFIX: 7, BROTLI_PARAM_NDIRECT: 8, BROTLI_DECODER_RESULT_ERROR: 0, BROTLI_DECODER_RESULT_SUCCESS: 1,
    BROTLI_DECODER_RESULT_NEEDS_MORE_INPUT: 2, BROTLI_DECODER_RESULT_NEEDS_MORE_OUTPUT: 3, BROTLI_DECODER_PARAM_DISABLE_RING_BUFFER_REALLOCATION: 0,
    BROTLI_DECODER_PARAM_LARGE_WINDOW: 1, BROTLI_DECODER_NO_ERROR: 0, BROTLI_DECODER_SUCCESS: 1, BROTLI_DECODER_NEEDS_MORE_INPUT: 2,
    BROTLI_DECODER_NEEDS_MORE_OUTPUT: 3, BROTLI_DECODER_ERROR_FORMAT_EXUBERANT_NIBBLE: -1, BROTLI_DECODER_ERROR_FORMAT_RESERVED: -2,
    BROTLI_DECODER_ERROR_FORMAT_EXUBERANT_META_NIBBLE: -3, BROTLI_DECODER_ERROR_FORMAT_SIMPLE_HUFFMAN_ALPHABET: -4,
    BROTLI_DECODER_ERROR_FORMAT_SIMPLE_HUFFMAN_SAME: -5, BROTLI_DECODER_ERROR_FORMAT_CL_SPACE: -6, BROTLI_DECODER_ERROR_FORMAT_HUFFMAN_SPACE: -7,
    BROTLI_DECODER_ERROR_FORMAT_CONTEXT_MAP_REPEAT: -8, BROTLI_DECODER_ERROR_FORMAT_BLOCK_LENGTH_1: -9,
    BROTLI_DECODER_ERROR_FORMAT_BLOCK_LENGTH_2: -10, BROTLI_DECODER_ERROR_FORMAT_TRANSFORM: -11, BROTLI_DECODER_ERROR_FORMAT_DICTIONARY: -12,
    BROTLI_DECODER_ERROR_FORMAT_WINDOW_BITS: -13, BROTLI_DECODER_ERROR_FORMAT_PADDING_1: -14, BROTLI_DECODER_ERROR_FORMAT_PADDING_2: -15,
    BROTLI_DECODER_ERROR_FORMAT_DISTANCE: -16, BROTLI_DECODER_ERROR_DICTIONARY_NOT_SET: -19, BROTLI_DECODER_ERROR_INVALID_ARGUMENTS: -20,
    BROTLI_DECODER_ERROR_ALLOC_CONTEXT_MODES: -21, BROTLI_DECODER_ERROR_ALLOC_TREE_GROUPS: -22, BROTLI_DECODER_ERROR_ALLOC_CONTEXT_MAP: -25,
    BROTLI_DECODER_ERROR_ALLOC_RING_BUFFER_1: -26, BROTLI_DECODER_ERROR_ALLOC_RING_BUFFER_2: -27, BROTLI_DECODER_ERROR_ALLOC_BLOCK_TYPE_TREES: -30,
    BROTLI_DECODER_ERROR_UNREACHABLE: -31, ZSTD_e_continue: 0, ZSTD_e_flush: 1, ZSTD_e_end: 2, ZSTD_fast: 1, ZSTD_dfast: 2, ZSTD_greedy: 3,
    ZSTD_lazy: 4, ZSTD_lazy2: 5, ZSTD_btlazy2: 6, ZSTD_btopt: 7, ZSTD_btultra: 8, ZSTD_btultra2: 9, ZSTD_c_compressionLevel: 100,
    ZSTD_c_windowLog: 101, ZSTD_c_hashLog: 102, ZSTD_c_chainLog: 103, ZSTD_c_searchLog: 104, ZSTD_c_minMatch: 105, ZSTD_c_targetLength: 106,
    ZSTD_c_strategy: 107, ZSTD_c_enableLongDistanceMatching: 160, ZSTD_c_ldmHashLog: 161, ZSTD_c_ldmMinMatch: 162, ZSTD_c_ldmBucketSizeLog: 163,
    ZSTD_c_ldmHashRateLog: 164, ZSTD_c_contentSizeFlag: 200, ZSTD_c_checksumFlag: 201, ZSTD_c_dictIDFlag: 202, ZSTD_c_nbWorkers: 400,
    ZSTD_c_jobSize: 401, ZSTD_c_overlapLog: 402, ZSTD_d_windowLogMax: 100, ZSTD_CLEVEL_DEFAULT: 3, ZSTD_error_no_error: 0, ZSTD_error_GENERIC: 1,
    ZSTD_error_prefix_unknown: 10, ZSTD_error_version_unsupported: 12, ZSTD_error_frameParameter_unsupported: 14,
    ZSTD_error_frameParameter_windowTooLarge: 16, ZSTD_error_corruption_detected: 20, ZSTD_error_checksum_wrong: 22,
    ZSTD_error_literals_headerWrong: 24, ZSTD_error_dictionary_corrupted: 30, ZSTD_error_dictionary_wrong: 32,
    ZSTD_error_dictionaryCreation_failed: 34, ZSTD_error_parameter_unsupported: 40, ZSTD_error_parameter_combination_unsupported: 41,
    ZSTD_error_parameter_outOfBound: 42, ZSTD_error_tableLog_tooLarge: 44, ZSTD_error_maxSymbolValue_tooLarge: 46,
    ZSTD_error_maxSymbolValue_tooSmall: 48, ZSTD_error_stabilityCondition_notRespected: 50, ZSTD_error_stage_wrong: 60, ZSTD_error_init_missing: 62,
    ZSTD_error_memory_allocation: 64, ZSTD_error_workSpace_tooSmall: 66, ZSTD_error_dstSize_tooSmall: 70, ZSTD_error_srcSize_wrong: 72,
    ZSTD_error_dstBuffer_null: 74, ZSTD_error_noForwardProgress_destFull: 80, ZSTD_error_noForwardProgress_inputEmpty: 82,
  });
  const codes = {
    Z_OK: 0, Z_STREAM_END: 1, Z_NEED_DICT: 2, Z_ERRNO: -1, Z_STREAM_ERROR: -2, Z_DATA_ERROR: -3,
    Z_MEM_ERROR: -4, Z_BUF_ERROR: -5, Z_VERSION_ERROR: -6,
  };
  for (const name of Object.keys(codes)) codes[codes[name]] = name;
  freeze(codes);

  const { DEFLATE, INFLATE, GZIP, GUNZIP, DEFLATERAW, INFLATERAW, UNZIP, BROTLI_DECODE, BROTLI_ENCODE } = constants;
  const { Z_SYNC_FLUSH, Z_FINISH } = constants;
  // What a function with a callback makes at once, and how many of those work at a time: the rest
  // waits, so that they do not all hold memory.
  const STEP = 256 * 1024, MOST = 4;

  // ---------- Options ----------

  const isGiven = (value, name) => {
    if (value === undefined || Number.isNaN(value)) return false;
    if (typeof value !== "number") throw invalidType(name, "number", value);
    if (!Number.isFinite(value)) throw outOfRange(name, "a finite number", value);
    return true;
  };
  function numberOf(value, name, min, max, other) {
    if (!isGiven(value, name)) return other;
    if (value < min || value > max) throw outOfRange(name, `>= ${min} and <= ${max}`, value);
    return value;
  }
  const isBuffer = (value) => natives.typeOf(value) === "ArrayBuffer" || natives.typeOf(value) === "SharedArrayBuffer";
  const NONE = new Uint32Array(0);
  // As a view, for the host.
  const viewed = (value) => (isView(value) ? value : new Uint8Array(value));

  // What every stream and function checks. `mine`: the names of its flags and their most.
  function common(options, brotli) {
    const { BROTLI_OPERATION_FINISH, BROTLI_OPERATION_FLUSH, Z_FULL_FLUSH, Z_BLOCK } = constants;
    const most = brotli ? constants.BROTLI_OPERATION_EMIT_METADATA : Z_BLOCK;
    const found = {
      chunkSize: constants.Z_DEFAULT_CHUNK, flush: 0,
      finishFlush: brotli ? BROTLI_OPERATION_FINISH : Z_FINISH,
      fullFlush: brotli ? BROTLI_OPERATION_FLUSH : Z_FULL_FLUSH,
      maxOutputLength: kMaxLength, info: false,
    };
    if (!options) return found;
    const { chunkSize } = options;
    if (isGiven(chunkSize, "options.chunkSize")) {
      if (chunkSize < constants.Z_MIN_CHUNK) throw outOfRange("options.chunkSize", `>= ${constants.Z_MIN_CHUNK}`, chunkSize);
      found.chunkSize = chunkSize;
    }
    found.flush = numberOf(options.flush, "options.flush", 0, most, 0);
    found.finishFlush = numberOf(options.finishFlush, "options.finishFlush", 0, most, found.finishFlush);
    found.maxOutputLength = numberOf(options.maxOutputLength, "options.maxOutputLength", 1, Number.MAX_SAFE_INTEGER, kMaxLength);
    found.info = !!options.info;
    return found;
  }

  function openZlib(mode, options, found) {
    const { Z_DEFAULT_WINDOWBITS, Z_DEFAULT_LEVEL, Z_DEFAULT_MEMLEVEL, Z_DEFAULT_STRATEGY } = constants;
    let windowBits = Z_DEFAULT_WINDOWBITS, level = Z_DEFAULT_LEVEL, memLevel = Z_DEFAULT_MEMLEVEL, strategy = Z_DEFAULT_STRATEGY, dictionary;
    if (options != null) {
      const bits = options.windowBits;
      if ((bits == null || bits === 0) && (mode === INFLATE || mode === GUNZIP || mode === UNZIP)) windowBits = 0;
      // zlib cannot do raw data with 8.
      else if (bits === 8 && mode === DEFLATERAW) windowBits = 9;
      else windowBits = numberOf(bits, "options.windowBits", mode === GZIP ? 9 : 8, 15, windowBits);
      level = numberOf(options.level, "options.level", -1, 9, level);
      memLevel = numberOf(options.memLevel, "options.memLevel", 1, 9, memLevel);
      strategy = numberOf(options.strategy, "options.strategy", 0, 4, strategy);
      ({ dictionary } = options);
      if (dictionary !== undefined && !isView(dictionary)) {
        if (!isBuffer(dictionary)) throw invalidType("options.dictionary", ["Buffer", "TypedArray", "DataView", "ArrayBuffer"], dictionary);
        dictionary = new Uint8Array(dictionary);
      }
    }
    Object.assign(found, { level, strategy });
    return host.open(mode, windowBits, level, memLevel, strategy, dictionary ?? NONE, NONE);
  }

  function openBrotli(mode, options) {
    const params = [];
    if (options?.params) {
      for (const key of Object.keys(options.params)) {
        if (!/^[0-8]$/.test(key)) throw fail(RangeError, "ERR_BROTLI_INVALID_PARAM", `${key} is not a valid Brotli parameter`);
        const value = options.params[key];
        if (typeof value !== "number" && typeof value !== "boolean") throw invalidType("options.params[key]", "number", value);
        // That stands for none.
        if (value >>> 0 !== 0xffffffff) params.push(Number(key), value);
      }
    }
    const wrong = mode === BROTLI_DECODE ? params.some((key, at) => at % 2 === 0 && key > 1) : params.some((value, at) => at % 2 === 1 && params[at - 1] === 4 && value >>> 0 > 1);
    if (wrong) throw fail(Error, "ERR_ZLIB_INITIALIZATION_FAILED", "Initialization failed");
    return host.open(mode, 0, 0, 0, 0, NONE, new Uint32Array(params));
  }

  // ---------- One time ----------

  const tooLarge = (most) => fail(RangeError, "ERR_BUFFER_TOO_LARGE", `Cannot create a Buffer larger than ${most} bytes`);
  let brotliCodes;
  // The error for the number and message that the host gives.
  function failure(number, message = "Zlib error", brotli = false) {
    // What the system calls so: work that could not be done at all.
    let code = codes[number] ?? "Z_ERRNO";
    if (brotli && message !== "unexpected end of file") {
      const start = "BROTLI_DECODER_ERROR_";
      brotliCodes ??= new Map(Object.keys(constants).filter((name) => name.startsWith(start)).map((name) => [constants[name], `ERR__ERROR_${name.slice(start.length)}`]));
      code = message === "Compression failed" ? "ERR_BROTLI_COMPRESSION_FAILED" : brotliCodes.get(number) ?? code;
    }
    const error = new Error(message);
    error.errno = number;
    error.code = code;
    return error;
  }
  // A `Buffer` that has the bytes of the host for itself.
  const own = (bytes) => Buffer.from(bytes.buffer, bytes.byteOffset, bytes.length);

  // All of the output.
  function runAll(handle, bytes, flush, most, brotli) {
    // One more byte shows that it is too much.
    const [out, left, , number, message] = host.run(handle, bytes, flush, most + 1);
    if (number !== undefined) throw failure(number, message, brotli);
    if (out.length > most) throw tooLarge(most);
    return { out: own(out), used: bytes.byteLength - left };
  }

  let working = 0;
  const waiting = [];
  function next() {
    if (working < MOST && waiting.length > 0) {
      working++;
      waiting.shift()();
    }
  }
  function runLater(handle, bytes, flush, most, brotli, callback) {
    const parts = [];
    let size = 0;
    const end = (error, buffer, used) => {
      host.close(handle);
      working--;
      next();
      callback(error, buffer, used);
    };
    const step = (input) => {
      host.later.step((error, result) => {
        if (error !== undefined) return end(error);
        if (typeof result === "number") return end(failure(result));
        const [out, left, isFull, number, message] = result;
        if (number !== undefined) return end(failure(number, message, brotli));
        size += out.length;
        if (size > most) return end(tooLarge(most));
        if (out.length > 0) parts.push(own(out));
        if (isFull) return step();
        return end(null, parts.length === 1 ? parts[0] : Buffer.concat(parts, size), bytes.byteLength - left);
      }, handle, input, flush, Math.min(STEP, most - size + 1));
    };
    waiting.push(() => step(bytes));
    next();
  }

  // ---------- Streams ----------

  const kFlush = Symbol("kFlush"), kBusy = Symbol("kBusy"), kBrotli = Symbol("kBrotli");
  const noHandle = () => fail(Error, "ERR_INTERNAL_ASSERTION", "zlib binding closed");

  // Most programs only use the functions above: what the streams need is compiled when somebody
  // uses one.
  const kId = Symbol("kId");
  // What a stream has as `_handle`. The package `minizlib`, which reads and writes the archives of
  // npm, puts another `close` in its place to go on after `_processChunk`.
  class Handle {
    constructor(id) { defineProperty(this, kId, { value: id }); }
    close() { host.close(this[kId]); }
    reset() { host.reset(this[kId]); }
    params(level, strategy) { host.params(this[kId], level, strategy); }
  }

  let Transform;
  function streams() {
    if (Transform) return;
    ({ Transform } = require("internal/streams"));
    setPrototypeOf(ZlibBase.prototype, Transform.prototype);
    setPrototypeOf(ZlibBase, Transform);
  }

  const empty = [];
  // An empty chunk that says how to flush.
  const flushing = (kind) => {
    if (!Number.isInteger(kind) || kind < 0 || kind > 5) return undefined;
    return empty[kind] ??= defineProperty(Buffer.alloc(0), kFlush, { value: kind });
  };

  function ZlibBase(options, mode, handle, found) {
    streams();
    if (options && (options.encoding || options.objectMode || options.writableObjectMode)) {
      options = { ...options, encoding: null, objectMode: false, writableObjectMode: false };
    }
    Transform.call(this, { autoDestroy: true, ...options });
    this.bytesWritten = 0;
    this._handle = new Handle(handle);
    this._outOffset = 0;
    this._chunkSize = found.chunkSize;
    this._defaultFlushFlag = found.flush;
    this._finishFlushFlag = found.finishFlush;
    this._defaultFullFlushFlag = found.fullFlush;
    this._info = found.info;
    this._maxOutputLength = found.maxOutputLength;
    defineProperty(this, kBusy, { value: false, writable: true });
    defineProperty(this, kBrotli, { value: mode === BROTLI_DECODE || mode === BROTLI_ENCODE });
  }

  // Which of two flags does more. (As numbers, `Z_BLOCK` would be the most.)
  const ORDER = [0, 1, 3, 4, 5, 2];
  const stronger = (a, b) => (ORDER[a] > ORDER[b] ? a : b);

  function work(engine, chunk, flush, callback) {
    if (!engine._handle) return process.nextTick(callback);
    if (engine[kBusy]) throw fail(Error, "ERR_INTERNAL_ASSERTION", "write already in progress");
    let left = chunk.byteLength;
    const step = (input) => {
      const room = engine._chunkSize - engine._outOffset;
      engine[kBusy] = true;
      host.later.step((error, result) => {
        engine[kBusy] = false;
        if (engine.destroyed || !engine._handle) return callback();
        if (error !== undefined || typeof result === "number") return engine.destroy(error ?? failure(result));
        const [out, rest, isFull, number, message] = result;
        if (number !== undefined) return engine.destroy(failure(number, message, engine[kBrotli]));
        engine.bytesWritten += left - rest;
        left = rest;
        let goesOn = true;
        if (out.length > 0) {
          engine._outOffset = isFull ? 0 : engine._outOffset + out.length;
          goesOn = engine.push(own(out));
        }
        if (engine.destroyed) return callback();
        if (isFull) {
          // Not before somebody reads what there is: that keeps the memory small.
          if (goesOn) return step();
          const read = engine._read;
          engine._read = function (size) {
            engine._read = read;
            step();
            return this._read(size);
          };
          return undefined;
        }
        // It wants no more: what is left is not part of it.
        if (rest > 0) engine.push(null);
        return callback();
      }, engine._handle[kId], input, flush, room);
    };
    return step(chunk);
  }

  defineProperty(ZlibBase.prototype, "_closed", { get() { return !this._handle; }, configurable: true, enumerable: true });
  const methods = {
    reset() {
      if (!this._handle) throw noHandle();
      this._handle.reset();
    },
    // `Transform` calls it with nothing left.
    _flush(callback) { this._transform(Buffer.alloc(0), "", callback); },
    // `_flush` ends the output, later.
    _final(callback) { callback(); },
    flush(kind, callback) {
      if (typeof kind === "function" || (kind === undefined && !callback)) {
        callback = kind;
        kind = this._defaultFullFlushFlag;
      }
      if (this.writableFinished) {
        if (callback) process.nextTick(callback);
      } else if (this.writableEnded) {
        if (callback) this.once("end", callback);
      } else this.write(flushing(kind), "", callback);
    },
    close(callback) {
      if (callback) require("internal/streams").finished(this, callback);
      this.destroy();
    },
    _destroy(error, callback) {
      closeHandle(this);
      callback(error);
    },
    _transform(chunk, encoding, callback) {
      let flush = this._defaultFlushFlag;
      if (typeof chunk[kFlush] === "number") flush = chunk[kFlush];
      // The last one: then the end can come with it.
      else if (this.writableEnded && this.writableLength === chunk.byteLength) flush = stronger(flush, this._finishFlushFlag);
      work(this, chunk, flush, callback);
    },
    // Old programs use it.
    _processChunk(chunk, flush, callback) {
      if (typeof callback === "function") return work(this, chunk, flush, callback);
      if (!this._handle) throw noHandle();
      try {
        const { out, used } = runAll(this._handle[kId], chunk, flush, this._maxOutputLength, this[kBrotli]);
        this.bytesWritten = used;
        return out;
      } finally {
        closeHandle(this);
      }
    },
  };
  for (const name of Object.keys(methods)) defineProperty(ZlibBase.prototype, name, { value: methods[name], writable: true, enumerable: true, configurable: true });
  function closeHandle(engine) {
    if (engine._handle) engine._handle.close();
    engine._handle = null;
  }

  function Zlib(options, mode) {
    const found = {};
    // These are checked first.
    const handle = openZlib(mode, options, found);
    ZlibBase.call(this, options, mode, handle, common(options, false));
    this._level = found.level;
    this._strategy = found.strategy;
    this._mode = mode;
  }
  function Brotli(options, mode) {
    const handle = openBrotli(mode, options);
    ZlibBase.call(this, options, mode, handle, common(options, true));
  }
  function extend(Class, Base) {
    setPrototypeOf(Class.prototype, Base.prototype);
    setPrototypeOf(Class, Base);
  }
  extend(Zlib, ZlibBase);
  extend(Brotli, Zlib);
  Zlib.prototype.params = function (level, strategy, callback) {
    level = numberOf(level, "level", -1, 9, constants.Z_DEFAULT_LEVEL);
    strategy = numberOf(strategy, "strategy", 0, 4, constants.Z_DEFAULT_STRATEGY);
    if (level === this._level && strategy === this._strategy) {
      if (callback) process.nextTick(callback);
      return;
    }
    // What came before still gets the old ones.
    this.flush(Z_SYNC_FLUSH, () => {
      if (!this._handle) throw noHandle();
      this._handle.params(level, strategy);
      if (this.destroyed) return;
      this._level = level;
      this._strategy = strategy;
      if (callback) callback();
    });
  };

  // ---------- What there is of each kind ----------

  const exports = {
    crc32(data, value = 0) {
      if (typeof data !== "string" && !isView(data)) throw invalidType("data", ["string", "Buffer", "TypedArray", "DataView"], data);
      wantInteger(value, "value", 0, 0xffffffff);
      return host.crc32(typeof data === "string" ? Buffer.from(data) : data, value);
    },
  };
  const KINDS = [
    ["Deflate", DEFLATE], ["Inflate", INFLATE], ["Gzip", GZIP], ["Gunzip", GUNZIP], ["DeflateRaw", DEFLATERAW], ["InflateRaw", INFLATERAW],
    ["Unzip", UNZIP], ["BrotliCompress", BROTLI_ENCODE], ["BrotliDecompress", BROTLI_DECODE],
  ];
  let hasWarned = false;
  const deprecated = (Class, name) => {
    if (hasWarned || process.noDeprecation) return;
    hasWarned = true;
    process.emitWarning(`Instantiating ${name} without the 'new' keyword has been deprecated.`, "DeprecationWarning", "DEP0184", Class);
  };
  for (const [name, mode] of KINDS) {
    const Base = mode === BROTLI_DECODE || mode === BROTLI_ENCODE ? Brotli : Zlib;
    const Class = { [name]: function (options) {
      if (!(this instanceof Class)) {
        deprecated(Class, name);
        return new Class(options);
      }
      Base.call(this, options, mode);
    } }[name];
    extend(Class, Base);
    exports[name] = Class;
  }

  const EXPECTED = ["string", "Buffer", "TypedArray", "DataView"];
  function asked(mode, options) {
    const brotli = mode === BROTLI_DECODE || mode === BROTLI_ENCODE;
    const handle = brotli ? openBrotli(mode, options) : openZlib(mode, options, {});
    return { brotli, handle, ...common(options, brotli) };
  }
  // What goes with `info`.
  function informed(Class, options, buffer, bytesWritten) {
    const engine = new Class(options);
    closeHandle(engine);
    engine.bytesWritten = bytesWritten;
    return { buffer, engine };
  }
  for (const [Name, mode] of KINDS) {
    const Class = exports[Name], name = Name[0].toLowerCase() + Name.slice(1);
    exports[name] = function asyncBufferWrapper(buffer, options, callback) {
      if (typeof options === "function") {
        callback = options;
        options = {};
      }
      const { brotli, handle, finishFlush, maxOutputLength, info } = asked(mode, options);
      wantFunction(callback, "callback");
      if (typeof buffer === "string") buffer = Buffer.from(buffer);
      else if (isBuffer(buffer)) buffer = viewed(buffer);
      else if (buffer === null) throw fail(TypeError, "ERR_STREAM_NULL_VALUES", "May not write null values to stream");
      else if (!isView(buffer)) throw invalidType("chunk", EXPECTED, buffer);
      runLater(handle, buffer, finishFlush, maxOutputLength, brotli, (error, out, used) => {
        if (error) callback(error);
        else callback(null, info ? informed(Class, options, out, used) : out);
      });
    };
    exports[`${name}Sync`] = function syncBufferWrapper(buffer, options) {
      const { brotli, handle, finishFlush, maxOutputLength, info } = asked(mode, options);
      if (typeof buffer === "string") buffer = Buffer.from(buffer);
      else if (isBuffer(buffer)) buffer = viewed(buffer);
      else if (!isView(buffer)) throw invalidType("buffer", [...EXPECTED, "ArrayBuffer"], buffer);
      try {
        const { out, used } = runAll(handle, buffer, finishFlush, maxOutputLength, brotli);
        return info ? informed(Class, options, out, used) : out;
      } finally {
        host.close(handle);
      }
    };
  }
  for (const [name] of KINDS) {
    const Class = exports[name];
    const value = function (options) { return new Class(options); };
    defineProperty(exports, `create${name}`, { value, enumerable: true, configurable: true });
  }
  defineProperty(exports, "constants", { value: constants, enumerable: true });
  // (An older way to the constants, which programs still use.)
  for (const name of Object.keys(constants)) if (!name.startsWith("BROTLI_")) defineProperty(exports, name, { value: constants[name] });
  defineProperty(exports, "codes", { value: codes, enumerable: true });

  // Last: from here on, a property that is not there asks for the streams.
  natives.later(ZlibBase.prototype, streams);
  return exports;
})
