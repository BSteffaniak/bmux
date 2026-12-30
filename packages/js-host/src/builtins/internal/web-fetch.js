// `fetch` and its classes, which pages have too: the script for both, with what it needs of this
// host, and how servers are asked. What errors say follows undici, which is Node's `fetch` (MIT
// licensed, © Matteo Collina and Undici contributors), since packages look at that.
(function (natives, require, process) {
  "use strict";
  const { errors } = require("internal/system");
  const { defineProperty } = Object;
  const toBase64 = Function.prototype.call.bind(Uint8Array.prototype.toBase64);
  const { fromBase64 } = Uint8Array;

  let host;
  const network = () => (host ??= natives.network());
  const random = () => {
    const bytes = new Uint8Array(12);
    natives.crypto().random(bytes, 0, 12);
    return bytes.toHex();
  };
  const encoder = new TextEncoder(), decoder = new TextDecoder(), exact = new TextDecoder("utf-8", { ignoreBOM: true }), narrow = new TextDecoder("latin1");
  const { encode } = TextEncoder.prototype, { decode } = TextDecoder.prototype;
  const call = Reflect.apply;

  // The streams, once something needs them. Before that no value is one.
  let streams;
  const theStreams = () => (streams ??= require("internal/web-streams"));

  // ---------- what goes wrong ----------
  const failed = (cause, message = "fetch failed") => new TypeError(message, { cause });
  const ERRORS = { __proto__: null, refused: "ECONNREFUSED", reset: "ECONNRESET", unreachable: "EHOSTUNREACH", "no network": "ENETUNREACH", late: "ETIMEDOUT", broken: "EPIPE", "no address": "EADDRNOTAVAIL" };
  const LATE = { __proto__: null, connecting: ["UND_ERR_CONNECT_TIMEOUT", "ConnectTimeoutError", "Connect Timeout Error"], head: ["UND_ERR_HEADERS_TIMEOUT", "HeadersTimeoutError", "Headers Timeout Error"], body: ["UND_ERR_BODY_TIMEOUT", "BodyTimeoutError", "Body Timeout Error"] };
  function named(name, code, message) {
    const error = new Error(message);
    defineProperty(error, "name", { value: name, writable: true, enumerable: false, configurable: true });
    error.code = code;
    return error;
  }
  // The cause for `[kind, text, number]` of the host, as `machine/network.rs` has them.
  // What is wrong with the certificate of a server, as Node says it.
  const UNTRUSTED = {
    __proto__: null,
    CERT_HAS_EXPIRED: "certificate has expired",
    CERT_NOT_YET_VALID: "certificate is not yet valid or the system clock is incorrect",
    CERT_REVOKED: "certificate revoked",
    CERT_SIGNATURE_FAILURE: "certificate signature failure",
    DEPTH_ZERO_SELF_SIGNED_CERT: "self-signed certificate",
    ERR_TLS_CERT_ALTNAME_INVALID: "Hostname/IP does not match certificate's altnames",
    SELF_SIGNED_CERT_IN_CHAIN: "self-signed certificate in certificate chain",
    UNABLE_TO_GET_ISSUER_CERT_LOCALLY: "unable to get local issuer certificate",
    UNABLE_TO_VERIFY_LEAF_SIGNATURE: "unable to verify the first certificate",
  };
  function causeOf([kind, text, number], url) {
    const { hostname, host: place, port, protocol } = new URL(url);
    switch (kind) {
      case "lookup": {
        const code = /temporary/i.test(text) ? "EAI_AGAIN" : "ENOTFOUND";
        return Object.assign(new Error(`getaddrinfo ${code} ${hostname}`), { code, syscall: "getaddrinfo", hostname });
      }
      case "connect": case "read": {
        const code = ERRORS[text] ?? errors.get(number)?.[0];
        if (code === undefined) return new Error(text);
        const error = new Error(`${kind} ${code}${kind === "connect" ? ` ${port === "" ? `${place}:${protocol === "https:" ? 443 : 80}` : place}` : ""}`);
        if (number !== undefined) error.errno = number;
        return Object.assign(error, { code, syscall: kind });
      }
      case "timeout": {
        const [code, name, message] = LATE[text];
        return named(name, code, message);
      }
      case "closed": return named("SocketError", "UND_ERR_SOCKET", "other side closed");
      case "too large": return named("HeadersOverflowError", "UND_ERR_HEADERS_OVERFLOW", "Headers Overflow Error");
      case "unpacking": return Object.assign(new Error(text), { errno: number, code: number === -5 ? "Z_BUF_ERROR" : "Z_DATA_ERROR" });
      case "certificate": return Object.assign(new Error(UNTRUSTED[text]), { code: text });
      // The system has none that it trusts, or does not tell.
      case "roots": {
        const code = "UNABLE_TO_GET_ISSUER_CERT_LOCALLY";
        return Object.assign(new Error(`${UNTRUSTED[code]} (${text})`), { code });
      }
      case "protocol": return named("HTTPParserError", "HPE_INVALID", `Response does not match the HTTP/1.1 protocol (${text})`);
      default: return new Error(text);
    }
  }

  // ---------- asking servers ----------
  const MOST_HOPS = 20;
  // Ports of other protocols, which must not get a request (the standard's "bad ports").
  const BAD_PORTS = new Set([
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101, 102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139,
    143, 161, 179, 389, 427, 465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990, 993, 995, 1719, 1720, 1723, 2049, 3659, 4045,
    4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667, 6668, 6669, 6679, 6697, 10080,
  ]);
  const isRedirect = (status) => status === 301 || status === 302 || status === 303 || status === 307 || status === 308;
  const isNullBody = (status) => status === 204 || status === 205 || status === 304;
  const without = (headers, names) => headers.filter(([name]) => !names.includes(name.toLowerCase()));

  const ended = () => failed(new Error("canceled"));
  // One request to `url` through `handle`: `[status, header, value, ...]`.
  const ask = (handle, url, { method, headers, body }) => new Promise((resolve, reject) => {
    const lines = [];
    for (const [name, value] of headers) lines.push(name, value);
    network().later.open((error, answer) => {
      // The host lets the request go with its handle, which is needed until here.
      void handle;
      if (error) reject(error);
      else if (typeof answer === "number") reject(ended());
      else if (typeof answer[0] === "string") reject(failed(causeOf(answer, url)));
      else resolve(answer);
    }, handle, method, url, lines.join("\n"), body ?? undefined);
  });
  const read = (handle, url) => new Promise((resolve, reject) => {
    network().later.read((error, piece) => {
      void handle;
      if (error) reject(error);
      else if (typeof piece === "number") reject(ended());
      else if (piece === null) resolve(undefined);
      else if (Array.isArray(piece)) reject(failed(causeOf(piece, url), "terminated"));
      else resolve({ __proto__: null, bytes: piece });
    }, handle);
  });

  // "HTTP-network fetch" and "HTTP-redirect fetch". `job.handle` is what works now.
  async function askServers(request, job) {
    const { redirect } = request;
    let { method, body } = request;
    let url = new URL(request.url);
    let headers = request.headers.slice();
    const add = (name, value) => { if (!headers.some(([given]) => given.toLowerCase() === name)) headers.push([name, value]); };
    add("accept", "*/*");
    add("accept-language", "*");
    add("sec-fetch-mode", request.mode);
    add("user-agent", AGENT);
    for (let hops = 0; ; hops++) {
      if (job.isOver) throw ended();
      if (BAD_PORTS.has(url.port === "" ? -1 : Number(url.port))) throw failed(new Error("bad port"));
      let handle;
      try { handle = job.handle = network().request(process.env.NODE_USE_ENV_PROXY === "1"); } catch (error) {
        // That it may not is said as for files.
        throw error.code === undefined ? failed(error) : error;
      }
      const own = headers.some(([name]) => name.toLowerCase() === "accept-encoding") ? headers : [...headers, ["accept-encoding", url.protocol === "https:" ? "br, gzip, deflate" : "gzip, deflate"]];
      const [status, ...flat] = await ask(handle, url.href, { method, headers: own, body });
      const received = [];
      for (let i = 0; i < flat.length; i += 2) received.push([flat[i], flat[i + 1]]);
      const location = received.find(([name]) => name.toLowerCase() === "location")?.[1];
      if (!isRedirect(status) || redirect === "manual" || (location === undefined && redirect !== "error")) {
        const isEmpty = method === "HEAD" || isNullBody(status);
        if (isEmpty) network().close(handle);
        const response = {
          __proto__: null, type: "basic", url: url.href, redirected: hops > 0, status, statusText: network().reason(status), headers: received,
          body: isEmpty ? null : { read: () => read(handle, url.href), cancel() { network().close(handle); } },
        };
        // (An address in a response has no fragment.)
        const end = response.url.indexOf("#");
        if (end >= 0) response.url = response.url.slice(0, end);
        return request.integrity === "" ? response : checked(response, request.integrity);
      }
      network().close(handle);
      if (redirect === "error") throw failed(new Error("unexpected redirect"));
      let next;
      try {
        // The header has the bytes of UTF-8, one in each character.
        const bytes = Uint8Array.from(location, (c) => c.charCodeAt(0));
        next = new URL(call(decode, decoder, [bytes]), url);
      } catch (error) { throw failed(error); }
      if (next.protocol !== "http:" && next.protocol !== "https:") throw failed(new Error("URL scheme must be a HTTP(S) scheme"));
      if (hops === MOST_HOPS) throw failed(new Error("redirect count exceeded"));
      if (next.hash === "") next.hash = url.hash;
      const isElsewhere = next.origin !== url.origin;
      if (next.username !== "" || next.password !== "") throw failed(new Error('URL cannot contain credentials for request mode "cors"'));
      if (status !== 303 && body !== null && request.isStream) throw failed(new Error("a stream cannot be sent again"));
      if (((status === 301 || status === 302) && method === "POST") || (status === 303 && method !== "GET" && method !== "HEAD")) {
        method = "GET";
        body = null;
        headers = without(headers, ["content-encoding", "content-language", "content-location", "content-type", "content-length"]);
      }
      // What is only meant for the first server.
      if (isElsewhere) headers = without(headers, ["authorization", "proxy-authorization", "cookie", "host"]);
      url = next;
    }
  }

  // Subresource Integrity: reads the whole body, and fails if none of the strongest hashes fits.
  async function checked(response, integrity) {
    const wanted = integrity.split(/[\t\n\f\r ]+/).map((one) => /^(sha256|sha384|sha512)-([A-Za-z0-9+/_-]+={0,2})(\?|$)/.exec(one)).filter((one) => one !== null);
    if (wanted.length === 0) return response;
    const strongest = wanted.reduce((most, one) => (one[1] > most ? one[1] : most), "");
    const crypto = natives.crypto();
    const hash = crypto.start(strongest);
    const pieces = [];
    let size = 0;
    if (response.body !== null) {
      for (let piece; (piece = await response.body.read()) !== undefined; size += piece.bytes.length) {
        crypto.update(hash, piece.bytes);
        pieces.push(piece.bytes);
      }
    }
    const digest = toBase64(crypto.finish(hash, 0), { omitPadding: true });
    const fits = wanted.some(([, kind, value]) => kind === strongest && value.replaceAll("-", "+").replaceAll("_", "/").replace(/=+$/, "") === digest);
    if (!fits) throw failed(new Error("integrity mismatch"));
    if (response.body === null) return response;
    const body = new Uint8Array(size);
    let at = 0;
    for (const piece of pieces) {
      body.set(piece, at);
      at += piece.length;
    }
    return { __proto__: null, ...response, body };
  }

  const AGENT = `bmux-js/${natives.version}`;

  // ---------- other schemes ----------
  // Blobs with an address, by their ids.
  const blobs = new Map();
  const ofBlobs = "blob:nodedata:";
  function createObjectURL(blob) {
    if (!internals.isBlob(blob)) throw require("internal/errors").invalidType("obj", "Blob", blob);
    const id = require("crypto").randomUUID();
    blobs.set(id, blob);
    return `${ofBlobs}${id}`;
  }
  function revokeObjectURL(url) {
    const id = idOf(`${url}`);
    if (id !== undefined) blobs.delete(id);
  }
  const idOf = (url) => (url.startsWith(ofBlobs) ? url.slice(ofBlobs.length).split("#")[0] : undefined);
  const resolveObjectURL = (url) => blobs.get(idOf(`${url}`));

  const local = (request, headers, body, more = {}) => ({ __proto__: null, type: "basic", url: request.url.split("#")[0], redirected: false, status: 200, statusText: "OK", headers, body: request.method === "HEAD" ? null : body, ...more });
  function fromBlob(request) {
    const blob = request.method === "GET" ? resolveObjectURL(request.url) : undefined;
    if (blob === undefined) throw failed(new Error(request.method === "GET" ? "there is no blob at this address" : "invalid method"));
    const [bytes, type] = internals.readBlob(blob);
    const range = request.headers.find(([name]) => name.toLowerCase() === "range")?.[1];
    if (range === undefined) return local(request, [["Content-Length", String(bytes.length)], ["Content-Type", type]], bytes);
    const found = /^bytes[\t ]*=[\t ]*(\d*)[\t ]*-[\t ]*(\d*)$/.exec(range);
    if (found === null || (found[1] === "" && found[2] === "")) throw failed(new Error("invalid range"));
    let from = Number(found[1]), to = found[2] === "" ? bytes.length - 1 : Math.min(Number(found[2]), bytes.length - 1);
    if (found[1] === "") [from, to] = [Math.max(bytes.length - Number(found[2]), 0), bytes.length - 1];
    if (from > to) throw failed(new Error("Range start is greater than the blob's size."));
    const body = bytes.subarray(from, to + 1);
    return local(request, [["Content-Length", String(body.length)], ["Content-Type", type], ["Content-Range", `bytes ${from}-${to}/${bytes.length}`]], body, { status: 206, statusText: "Partial Content" });
  }

  // The bytes that `%xx` in text stand for.
  function unescape(text) {
    const bytes = call(encode, encoder, [text]);
    const value = (at) => {
      const unit = bytes[at];
      if (unit >= 48 && unit <= 57) return unit - 48;
      const letter = unit | 32;
      return letter >= 97 && letter <= 102 ? letter - 87 : -1;
    };
    let size = 0;
    for (let i = 0; i < bytes.length; i++) {
      const high = bytes[i] === 37 ? value(i + 1) : -1, low = high < 0 ? -1 : value(i + 2);
      bytes[size++] = low < 0 ? bytes[i] : high * 16 + low;
      if (low >= 0) i += 2;
    }
    return bytes.subarray(0, size);
  }
  function fromData(request) {
    const broken = () => failed(new Error("failed to fetch the data URL"));
    const text = request.url.split("#")[0].slice("data:".length);
    const comma = text.indexOf(",");
    if (comma < 0) throw broken();
    let type = text.slice(0, comma).replace(/^[\t\n\f\r ]+|[\t\n\f\r ]+$/g, "");
    let body = unescape(text.slice(comma + 1));
    const marked = /;[ ]*base64$/i.exec(type);
    if (marked !== null) {
      type = type.slice(0, marked.index);
      try { body = fromBase64(call(decode, narrow, [body])); } catch { throw broken(); }
    }
    if (type.startsWith(";")) type = `text/plain${type}`;
    const mime = internals.parseMime(type);
    return local(request, [["Content-Type", mime === undefined ? "text/plain;charset=US-ASCII" : internals.mimeText(mime)]], body);
  }

  async function answer(request, job) {
    switch (request.url.slice(0, request.url.indexOf(":") + 1)) {
      case "http:": case "https:": return askServers(request, job);
      case "blob:": return fromBlob(request);
      case "data:": return fromData(request);
      case "about:": throw failed(new Error("about scheme is not supported"));
      case "file:": throw failed(new Error("not implemented... yet..."));
      default: throw failed(new Error("unknown scheme"));
    }
  }

  const { then } = Promise.prototype;
  const { aborted, reason } = Object.getOwnPropertyDescriptors(AbortSignal.prototype);
  const { addEventListener, removeEventListener } = EventTarget.prototype;
  const isSignal = (value) => { try { call(aborted.get, value, []); } catch { return false; } return true; };
  const { any } = AbortSignal;
  const { classes, fetch, internals } = natives.webFetch()({
    Promise, then, URL, URLSearchParams, DOMException,
    encode: (text) => call(encode, encoder, [text]),
    decode: (bytes, keepsMark) => call(decode, keepsMark ? exact : decoder, [bytes]),
    units: (bytes) => call(decode, narrow, [bytes]),
    streams: theStreams,
    isStream: (value) => natives.web !== undefined && natives.web.isReadable(value),
    signals: {
      is: isSignal,
      abortedBy: (signal) => (call(aborted.get, signal, []) ? [call(reason.get, signal, [])] : undefined),
      listen(signal, listener) {
        call(addEventListener, signal, ["abort", listener, { __proto__: null, once: true }]);
        return () => call(removeEventListener, signal, ["abort", listener]);
      },
      follow: (list) => call(any, AbortSignal, [list]),
    },
    boundary: random,
    takesIterables: true,
    lineEnd: process.platform === "win32" ? "\r\n" : "\n",
    show: natives.show,
    send(request) {
      const job = { handle: undefined, isOver: false };
      return {
        promise: answer(request, job),
        cancel() {
          job.isOver = true;
          if (job.handle !== undefined) network().close(job.handle);
        },
      };
    },
  });
  natives.extendClones(internals.clone);

  return { ...classes, fetch, createObjectURL, revokeObjectURL, resolveObjectURL, internals: { ...internals, AGENT, BAD_PORTS, causeOf } };
})
