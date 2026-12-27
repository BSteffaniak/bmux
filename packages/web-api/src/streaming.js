// What pages do with streams, transfers and bytes in pieces: compiled by prelude.js on first use.
(function (H, env) {
  "use strict";
  const { Promise, DOMException, clone, objectTag, AbortController, AbortSignal, TextDecoder } = env;

  // ---------- the Streams Standard ----------
  let made = null;
  const standard = () => made || (made = env.compile(H.streams("source")[0])({
    Promise, then: env.then, TextEncoder: env.TextEncoder, TextDecoder,
    newAbortController: () => new AbortController(),
    isAbortSignal: (v) => v instanceof AbortSignal && Object.hasOwn(v, "aborted"),
    onAbort(signal, listener) {
      signal.addEventListener("abort", listener);
      return () => signal.removeEventListener("abort", listener);
    },
    clone: (v) => clone(v, new Map()),
    compression: compression(),
  }));
  function compression() {
    // Lets go what a script opened and forgot.
    const forgotten = new FinalizationRegistry((id) => H.streams("close", id));
    return {
      open(isCompressing, format) {
        const id = +H.streams("open", isCompressing, format)[0];
        if (id === -1) return undefined;
        const handle = { id };
        forgotten.register(handle, id);
        return handle;
      },
      run({ id }, bytes, isEnd) {
        const [out, more] = H.streams("run", id, bytes, isEnd);
        if (out === "memory") throw new RangeError("The page's compressions take too much memory");
        if (typeof out === "string") throw new TypeError("The compressed data was not valid: " + out);
        return [out, more !== undefined];
      },
      close({ id }) { H.streams("close", id); },
    };
  }
  const isStream = (v) => made !== null && made.internals.isStream(v);

  // ---------- transfers ----------
  // The buffers of the `transfer` list in `options` move to the clone. Streams cannot.
  function transfer(value, options) {
    const given = options.transfer;
    const list = given === undefined ? [] : Array.from(given);
    for (const item of list) {
      if (isStream(item)) throw new DOMException(objectTag(item) + " object could not be transferred", "DataCloneError");
      if (objectTag(item) === "ArrayBuffer" && item.detached) throw new DOMException("ArrayBuffer at index " + list.indexOf(item) + " is already detached.", "DataCloneError");
    }
    const out = clone(value, new Map());
    // Cloned first, so that a failure transfers nothing.
    for (const item of list) if (objectTag(item) === "ArrayBuffer" && !item.detached) ArrayBuffer.prototype.transfer.call(item);
    return out;
  }

  // ---------- text in pieces ----------
  // How many bytes at the end of `bytes` begin a character that more bytes could finish.
  function unfinishedBytes(bytes, encoding) {
    const n = bytes.length;
    if (encoding === "utf-8") {
      for (let back = 1; back <= 3 && back <= n; back++) {
        const b = bytes[n - back];
        if (b >= 0x80 && b < 0xc0) continue;
        const size = b >= 0xf0 && b <= 0xf4 ? 4 : b >= 0xe0 && b < 0xf0 ? 3 : b >= 0xc2 && b < 0xe0 ? 2 : 1;
        if (size <= back) return 0;
        // The second byte can already be wrong.
        const second = back > 1 ? bytes[n - back + 1] : 0x90;
        const lower = b === 0xe0 ? 0xa0 : b === 0xf0 ? 0x90 : 0x80, upper = b === 0xed ? 0x9f : b === 0xf4 ? 0x8f : 0xbf;
        return back === 1 || (second >= lower && second <= upper) ? back : 0;
      }
      return 0;
    }
    if (encoding === "windows-1252") return 0;
    const odd = n % 2;
    if (n - odd < 2) return odd;
    const high = bytes[n - odd - (encoding === "utf-16le" ? 1 : 2)];
    return high >= 0xd8 && high <= 0xdb ? odd + 2 : odd;
  }
  // `decoder._started`: the bytes of a character that the last piece did not finish, and whether
  // the text is past where a byte order mark can be.
  function decode(decoder, bytes, more) {
    const { pending = null, isPast = false } = decoder._started || {};
    if (pending !== null) {
      const joined = new Uint8Array(pending.length + bytes.length);
      joined.set(pending);
      joined.set(bytes, pending.length);
      bytes = joined;
    }
    decoder._started = null;
    if (more) {
      const whole = bytes.length - unfinishedBytes(bytes, decoder._encoding);
      decoder._started = { pending: whole < bytes.length ? bytes.slice(whole) : null, isPast: isPast || whole > 0 };
      bytes = bytes.subarray(0, whole);
    }
    return env.decodeWhole(decoder, bytes, decoder._ignoreBOM || isPast);
  }

  // ---------- the bodies of requests and responses ----------
  // The stream of a body that is one, if it can still be read.
  function fresh(holder) {
    const { internals } = standard();
    if (internals.isDisturbed(holder._stream) || internals.isLocked(holder._stream)) throw new TypeError("Failed to execute: body stream already read");
    return holder._stream;
  }
  // Whether `body` is a stream, which is the body of `holder` then.
  function setBody(holder, body) {
    if (!standard().internals.isReadable(body)) return false;
    holder._stream = body;
    holder._body = null;
    fresh(holder);
    return true;
  }
  // Makes the stream of a body that is held as a whole.
  function open(holder) {
    const { internals } = standard();
    holder._stream = internals.ofBytes(holder._used ? new Uint8Array(0) : env.bodyBytes(holder._body));
    // Read already: such a stream is locked and at its end.
    if (holder._used) internals.readAll(holder._stream);
    holder._body = null;
    return holder._stream;
  }
  // Makes the stream of a body that is still in the network, for the first or another of those
  // that share it.
  function openRemote(holder) {
    const { internals } = standard();
    const remote = holder._remote;
    let stream;
    if (remote.whole) {
      let isRead = false;
      stream = internals.ofPieces(() => {
        if (isRead) return Promise.resolve();
        isRead = true;
        return env.then.call(remote.whole, (bytes) => (bytes.length === 0 ? undefined : { __proto__: null, bytes: bytes.slice() }));
      }, () => Promise.resolve());
    } else {
      stream = remote.rest || ofRemote(remote);
      remote.rest = null;
      if (remote.holders > 1) [stream, remote.rest] = internals.tee(stream);
    }
    remote.holders--;
    holder._remote = null;
    holder._stream = stream;
    return stream;
  }
  function ofRemote(remote) {
    const { internals } = standard();
    const read = () => new Promise((resolve, reject) => {
      env.network().readRemote(remote, "piece", (bytes) => resolve(bytes && { __proto__: null, bytes }), reject);
    });
    const stream = internals.ofPieces(read, () => { env.network().closeRemote(remote); return Promise.resolve(); });
    if (remote.failure) internals.fail(stream, remote.failure.reason);
    else remote.fail = (reason) => internals.fail(stream, reason);
    return stream;
  }
  function take(holder) {
    try { return standard().internals.readAll(fresh(holder)); } catch (e) { return Promise.reject(e); }
  }
  // Gives `to` a second body like the one of `from`.
  function tee(from, to) {
    [from._stream, to._stream] = standard().internals.tee(fresh(from));
  }
  function checkRequest(request, init) {
    if (init.duplex !== "half") throw new TypeError("Failed to construct 'Request': The `duplex` member must be specified for a request with a streaming body");
    if (request.keepalive) throw new TypeError("Failed to construct 'Request': a request with a streaming body cannot be kept alive");
  }
  // What is read from the request `to` is read from `from`.
  function move(from, to) {
    to._used = false;
    to._body = null;
    to._stream = fresh(from).pipeThrough(new (standard().classes.TransformStream)());
  }
  function cloneRequest(request, Request) {
    const stream = request._stream;
    request._stream = null;
    let copy;
    try { copy = new Request(request); } finally { request._stream = stream; }
    tee(request, copy);
    return copy;
  }

  return {
    classes: () => standard().classes,
    ofBytes: (bytes) => standard().internals.ofBytes(bytes),
    isUsed: (holder) => standard().internals.isDisturbed(holder._stream),
    isStream, transfer, decode, setBody, open, openRemote, take, tee, checkRequest, move, cloneRequest,
  };
})
