// What pages do with requests, beacons and forms with files: compiled by prelude.js on first use.
(function (H, env) {
  "use strict";
  const {
    EventTarget, Event, ProgressEvent, DOMException, URL, Request, Response, Blob, File, FormData, BYTES, fire, streaming,
    baseHref, extractBody, bodyBytes, blobParts, blobUrlEntry, makeBlob, blobType, fromUtf8, latin1, B64, recordResource, later,
    clearLater, clock, defineHandlers,
  } = env;

  // ---------- forms with files ----------
  // multipart/form-data (HTML): names and filenames escape LF, CR and `"`; string values
  // normalise line endings to CRLF.
  function multipart(formData) {
    const boundary = "----bmuxFormBoundary" + Array.from({ length: 16 }, () => B64[Math.floor(Math.random() * 62)]).join("");
    const esc = (s) => s.replace(/\n/g, "%0A").replace(/\r/g, "%0D").replace(/"/g, "%22");
    const parts = [];
    for (const [name, value] of formData._list) {
      let head = "--" + boundary + "\r\nContent-Disposition: form-data; name=\"" + esc(name.replace(/\r\n|\r|\n/g, "\r\n")) + "\"";
      if (value instanceof File) {
        head += "; filename=\"" + esc(value.name) + "\"\r\nContent-Type: " + (value.type || "application/octet-stream") + "\r\n\r\n";
        parts.push(head, value[BYTES], "\r\n");
      } else parts.push(head + "\r\n\r\n" + value.replace(/\r\n|\r|\n/g, "\r\n") + "\r\n");
    }
    parts.push("--" + boundary + "--\r\n");
    return { bytes: blobParts(parts, "transparent"), type: "multipart/form-data; boundary=" + boundary };
  }
  function parseMultipart(bytes, type) {
    const m = /boundary=(?:"([^"]+)"|([^;\s]+))/i.exec(type);
    if (!m) throw new TypeError("Failed to fetch: invalid multipart/form-data body");
    const text = latin1(bytes);
    const fd = new FormData();
    for (const part of text.split("--" + (m[1] || m[2]))) {
      if (!part || part.startsWith("--")) continue;
      const split = part.indexOf("\r\n\r\n");
      if (split < 0) continue;
      const head = part.slice(0, split);
      const body = part.slice(split + 4).replace(/\r\n$/, "");
      const name = /name="([^"]*)"/i.exec(head);
      if (!name) continue;
      const file = /filename="([^"]*)"/i.exec(head);
      const raw = Uint8Array.from(body, (c) => c.charCodeAt(0));
      if (file) {
        const ct = /content-type:\s*([^\r\n]*)/i.exec(head);
        fd.append(name[1], new File([raw], file[1], { type: ct ? ct[1] : "" }));
      } else fd.append(name[1], fromUtf8(raw));
    }
    return fd;
  }

  // A blob URL's response, from the document's blob URL store (Fetch "scheme fetch").
  function blobFetch(method, url) {
    if (method !== "GET") throw new TypeError("blob: URLs only support GET");
    const blob = blobUrlEntry(url);
    if (!blob) throw new TypeError("no blob for " + url);
    return { type: "basic", url, redirected: false, status: 200, statusText: "OK", body: blob[BYTES], headers: [["content-length", String(blob.size)], ["content-type", blob.type]] };
  }
  const headerPairs = (headers) => {
    const pairs = [];
    if (headers) for (const [k, v] of headers) pairs.push(k, v);
    return pairs;
  };
  // A response as the host gives it, from `at` on.
  function responseParts(r, at) {
    const headers = [];
    for (let i = at + 6; i + 1 < r.length; i += 2) headers.push([r[i], r[i + 1]]);
    return { type: r[at], url: r[at + 1], redirected: r[at + 2] === "1", status: Number(r[at + 3]), statusText: r[at + 4], body: r[at + 5], headers };
  }
  function hostFetch(method, url, headers, body, mode, credentials, integrity, initiator) {
    // Throws a TypeError for network errors (policy, CORS, CSP, transport).
    url = String(url);
    const started = clock();
    if (url.startsWith("blob:")) return blobFetch(method, url);
    const r = H.fetchRequest(method, url, headerPairs(headers), body === null || body === undefined ? null : body, mode || "cors", credentials || "same-origin", integrity || "");
    recordResource(url, initiator || "fetch", started, r[5].length);
    return responseParts(r, 0);
  }

  // What scripts get when a request failed. Why it did is for the console only: they could tell
  // from it which hosts and ports of the local network there are.
  function failedFetch(reason) {
    H.log(2, "Failed to fetch: " + reason);
    return new TypeError("Failed to fetch");
  }

  // Requests that go on beside the page ("remotes"), where the host can do that. Of those here a
  // script waits for something. The others are not here: what scripts forgot is closed.
  const waiting = new Map(); // number -> { remote, done }
  const Registry = FinalizationRegistry, Ref = WeakRef;
  let forgotten = null;
  // Opens a request, whose head `done(kind, fields)` gets, or gives `undefined`: then only
  // `hostFetch` can do it.
  function openRemote(method, url, headers, body, mode, credentials, integrity, initiator, done) {
    if (url.startsWith("blob:")) return undefined;
    const id = H.fetchOpen(method, url, headerPairs(headers), body === undefined ? null : body, mode, credentials, integrity);
    if (id < 0) return undefined;
    // `end` is what is left to do when it ends, without the remote itself.
    const end = { id, stop: null };
    // `holders` share the body until one of them reads: then `whole` promises all of it, or
    // `rest` is the stream for the others. `fail` breaks its stream.
    const remote = { id, url, initiator, started: clock(), size: 0, end, holders: 1, whole: null, rest: null, fail: null, failure: null };
    if (forgotten === null) forgotten = new Registry((end) => { H.fetchClose(end.id); if (end.stop) end.stop(); });
    forgotten.register(remote, end);
    waiting.set(id, { remote, done });
    return remote;
  }
  function stopRemote({ end }) {
    if (end.stop) end.stop();
    end.stop = null;
  }
  function closeRemote(remote) {
    waiting.delete(remote.id);
    H.fetchClose(remote.id);
    stopRemote(remote);
  }
  // Ends a request because of its signal: whoever waits for it or reads its body gets `reason`.
  function abortRemote(remote, reason) {
    const wait = waiting.get(remote.id);
    closeRemote(remote);
    remote.failure = { reason };
    if (remote.fail) remote.fail(reason);
    if (wait) wait.done("aborted", reason);
  }
  // Aborts a remote with `signal`, which must not keep it (nor may a scope that has it).
  function abortWith(signal, ref, end) {
    const onAbort = () => { const remote = ref.deref(); if (remote) abortRemote(remote, abortReason(signal)); };
    signal.addEventListener("abort", onAbort);
    end.stop = () => signal.removeEventListener("abort", onAbort);
  }
  // `resolve` gets the next piece of a body, or `undefined` at its end; or all of it (`how`:
  // see `fetchRead`).
  function readRemote(remote, how, resolve, reject) {
    if (remote.failure) { reject(remote.failure.reason); return; }
    waiting.set(remote.id, { remote, done(kind, value) {
      if (kind === "aborted") reject(value);
      else if (kind === "failed") {
        remote.failure = { reason: failedFetch(value[2]) };
        reject(remote.failure.reason);
      } else resolve(value[2]);
    } });
    H.fetchRead(remote.id, how);
  }
  // All of the body of `holder`, once for all that share it.
  function takeRemote(holder) {
    const remote = holder._remote;
    if (remote.rest) {
      streaming().openRemote(holder);
      return streaming().take(holder);
    }
    holder._remote = null;
    holder._used = true;
    holder._body = "";
    if (!remote.whole) remote.whole = new Promise((resolve, reject) => readRemote(remote, "whole", resolve, reject));
    return remote.whole;
  }
  // What the host has for a request: `[number, kind, ...]`.
  function onAnswer(fields) {
    if (fields.length === 0) return;
    const id = Number(fields[0]), kind = fields[1];
    const wait = waiting.get(id);
    if (!wait) return;
    waiting.delete(id);
    const { remote, done } = wait;
    if (remote === null) { done(kind, fields); return; }
    if (kind === "piece" || kind === "whole") remote.size += fields[2].length;
    if (kind === "whole" || kind === "end" || kind === "empty") recordResource(remote.url, remote.initiator, remote.started, remote.size);
    if (kind !== "piece" && kind !== "body") stopRemote(remote);
    done(kind, fields);
  }
  // For requests that are none of those here: `done(kind, fields)` gets the next answer of
  // request `id`.
  function expect(id, done) { waiting.set(id, { remote: null, done }); }
  function close(id) {
    waiting.delete(id);
    H.fetchClose(id);
  }
  function abortReason(signal) {
    return signal && signal.reason !== undefined ? signal.reason : new DOMException("The operation was aborted.", "AbortError");
  }
  function fetch(input, init) {
    let request;
    try { request = new Request(input, init); } catch (e) { return Promise.reject(e); }
    const signal = request.signal;
    if (signal.aborted) return Promise.reject(abortReason(signal));
    return new Promise((resolve, reject) => {
      let settled = false, remote;
      const onAbort = () => {
        if (settled) return;
        settled = true;
        if (remote) closeRemote(remote);
        reject(abortReason(signal));
      };
      signal.addEventListener("abort", onAbort);
      const settle = () => {
        settled = true;
        signal.removeEventListener("abort", onAbort);
      };
      const fail = (message) => { settle(); reject(failedFetch(message)); };
      // At once if it goes on beside the page: the script can go on for long. Otherwise the page
      // waits for it, which is not for the script that asks.
      const send = (body) => {
        const { method, url, headers, mode, credentials, integrity } = request;
        const attempt = (run) => {
          try { return run(); } catch (e) { fail(e && e.message ? e.message : String(e)); return null; }
        };
        remote = attempt(() => openRemote(method, url, headers, body, mode, credentials, integrity, "fetch", (kind, fields) => {
          if (kind === "failed") fail(fields[2]); else done(responseParts(fields, 2), kind === "body");
        }));
        if (remote !== undefined) return;
        later(() => {
          if (settled) return;
          const r = attempt(() => hostFetch(method, url, headers, body, mode, credentials, integrity));
          if (r !== null) done(r, false);
        }, 0);
      };
      const done = (r, isRemote) => {
        settle();
        const nullBody = request.method === "HEAD" || r.status === 101 || r.status === 204 || r.status === 205 || r.status === 304 || r.type === "opaque" || r.type === "opaqueredirect";
        const response = new Response(null, { status: 200, headers: r.headers, url: r.url, _type: r.type });
        response._body = nullBody || isRemote ? null : r.body;
        if (isRemote) {
          response._remote = remote;
          abortWith(signal, new Ref(remote), remote.end);
        }
        response.status = r.status;
        response.statusText = r.statusText;
        response.redirected = r.redirected;
        resolve(response);
      };
      // The host sends whole bodies: a stream is read to its end first.
      if (request._stream) request._take().then(send, (e) => {
        if (!settled) { settle(); reject(e); }
      });
      else send(request._body);
    });
  }
  const FORBIDDEN_HEADER = /^(accept-charset|accept-encoding|access-control-request-headers|access-control-request-method|connection|content-length|cookie|cookie2|date|dnt|expect|host|keep-alive|origin|referer|set-cookie|te|trailer|transfer-encoding|upgrade|via)$|^(proxy-|sec-)/;
  // How many bytes at the start of `bytes` are whole characters: the last may still be coming.
  function wholeCharacters(bytes) {
    const n = bytes.length;
    for (let back = 1; back <= 3 && back <= n; back++) {
      const b = bytes[n - back];
      if (b >= 0xc0) return (b >= 0xf0 ? 4 : b >= 0xe0 ? 3 : 2) > back ? n - back : n;
      if (b < 0x80) break;
    }
    return n;
  }
  function joinPieces(pieces) {
    if (pieces.length === 1) return pieces[0];
    let size = 0;
    for (const piece of pieces) size += piece.length;
    const all = new Uint8Array(size);
    size = 0;
    for (const piece of pieces) { all.set(piece, size); size += piece.length; }
    return all;
  }
  const PROGRESS_MS = 50;
  class XMLHttpRequestEventTarget extends EventTarget {}
  defineHandlers(XMLHttpRequestEventTarget, "loadstart progress abort error load timeout loadend");
  class XMLHttpRequestUpload extends XMLHttpRequestEventTarget {}
  class XMLHttpRequest extends XMLHttpRequestEventTarget {
    constructor() {
      super();
      this.readyState = 0; this.status = 0; this.statusText = "";
      this.responseType = ""; this.responseURL = ""; this.timeout = 0; this.withCredentials = false; this.responseXML = null;
      this.upload = new XMLHttpRequestUpload();
      this._headers = {};
      this._send = 0;
      this._remote = null;
      this._timer = 0;
      this._forget();
    }
    // What was received.
    _forget() {
      this._pieces = []; // of a text: what is not decoded yet
      this._text = "";
      this._loaded = 0;
      this._total = 0;
      this._response = null;
    }
    _isText() { return this.responseType === "" || this.responseType === "text"; }
    get responseText() {
      if (this._pieces.length > 0 && this._isText()) {
        const bytes = joinPieces(this._pieces);
        const whole = this.readyState === 4 ? bytes.length : wholeCharacters(bytes);
        const isMark = this._text !== "" && bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf;
        this._text += (isMark ? "\ufeff" : "") + fromUtf8(bytes.subarray(0, whole));
        this._pieces = whole < bytes.length ? [bytes.subarray(whole)] : [];
      }
      return this._text;
    }
    get response() { return this._isText() ? this.responseText : this._response; }
    open(method, url, async) {
      this._method = String(method).toUpperCase();
      this._url = new URL(String(url), baseHref()).href;
      this._async = async !== false;
      this._headers = {};
      this._stop();
      this._forget();
      this._sending = false;
      this.status = 0; this.statusText = ""; this.responseURL = ""; this._responseHeaders = null;
      this._state(1);
    }
    _state(n) { this.readyState = n; fire(this, new Event("readystatechange")); }
    setRequestHeader(k, v) {
      if (this.readyState !== 1) throw new DOMException("Failed to execute 'setRequestHeader' on 'XMLHttpRequest': The object's state must be OPENED.", "InvalidStateError");
      const name = String(k).toLowerCase();
      if (FORBIDDEN_HEADER.test(name)) return;
      this._headers[name] = this._headers[name] === undefined ? String(v) : this._headers[name] + ", " + v;
    }
    overrideMimeType(m) { this._mime = String(m); }
    getAllResponseHeaders() {
      if (this.readyState < 2 || !this._responseHeaders) return "";
      return this._responseHeaders.map(([k, v]) => k + ": " + v + "\r\n").join("");
    }
    getResponseHeader(n) {
      return this.readyState < 2 || !this._responseHeaders ? null : this._header(String(n).toLowerCase());
    }
    _header(name) {
      const found = this._responseHeaders.find(([k]) => k === name);
      return found ? found[1] : null;
    }
    // Ends what goes on; nothing of it comes any more.
    _stop() {
      this._send++;
      if (this._remote) closeRemote(this._remote);
      this._remote = null;
      clearLater(this._timer);
    }
    _progress(type) {
      const known = this._total > 0 && this._loaded <= this._total;
      fire(this, new ProgressEvent(type, { lengthComputable: known, loaded: this._loaded, total: known ? this._total : 0 }));
    }
    abort() {
      this._stop();
      this._forget();
      if (this.readyState === 1 && this._sending || this.readyState === 2 || this.readyState === 3) {
        this._sending = false;
        this._state(4);
        fire(this, new ProgressEvent("abort"));
        fire(this, new ProgressEvent("loadend"));
      }
      this.readyState = 0;
      this.status = 0;
    }
    send(body) {
      if (this.readyState !== 1 || this._sending) throw new DOMException("Failed to execute 'send' on 'XMLHttpRequest': The object's state must be OPENED.", "InvalidStateError");
      const generation = this._send;
      const isCurrent = () => generation === this._send;
      this._sending = true;
      const send = () => {
        if (!isCurrent()) return;
        try {
          const extracted = this._method === "GET" || this._method === "HEAD" ? { body: null, type: null } : extractBody(body);
          const headers = Object.keys(this._headers).map((k) => [k, this._headers[k]]);
          if (extracted.type !== null && this._headers["content-type"] === undefined) headers.push(["content-type", extracted.type]);
          const credentials = this.withCredentials ? "include" : "same-origin";
          if (this._async) {
            this._remote = openRemote(this._method, this._url, headers, extracted.body, "cors", credentials, "", "xmlhttprequest", (kind, fields) => {
              if (kind === "failed") this._fail("error", fields[2]);
              else this._head(responseParts(fields, 2), kind === "body");
            }) || null;
            if (this._remote) return;
          }
          const r = hostFetch(this._method, this._url, headers, extracted.body, "cors", credentials, "", "xmlhttprequest");
          this._head(r, false);
          if (!isCurrent()) return;
          if (this._method !== "HEAD" && r.body.length > 0) this._piece(r.body);
          if (isCurrent()) this._end();
        } catch (e) {
          if (isCurrent()) this._fail("error", e && e.message ? e.message : String(e));
        }
      };
      if (!this._async) { send(); return; }
      fire(this, new ProgressEvent("loadstart"));
      if (!isCurrent()) return;
      later(send, 0);
      const wait = Number(this.timeout);
      if (wait > 0) this._timer = later(() => { if (isCurrent()) this._fail("timeout", "timeout"); }, wait);
    }
    // The head came. If `isRemote`, the body is still to be read.
    _head(r, isRemote) {
      this.status = r.status; this.statusText = r.statusText;
      this._responseHeaders = r.headers;
      this._type = this._mime || this._header("content-type");
      this.responseURL = r.url;
      this._total = this._header("content-encoding") === null ? Number(this._header("content-length")) || 0 : 0;
      const generation = this._send;
      this._state(2);
      if (this._remote === null || generation !== this._send) return;
      if (isRemote) this._read(generation, -Infinity);
      else this._end();
    }
    // Reads piece after piece. Scripts hear of them every 50 ms at most.
    _read(generation, told) {
      let isTelling = false;
      const tell = () => {
        isTelling = false;
        if (generation !== this._send || !this._sending) return;
        told = clock();
        this._tell();
      };
      const read = () => readRemote(this._remote, "kept", (bytes) => {
        if (bytes === undefined) { this._end(); return; }
        this._pieces.push(bytes);
        this._loaded += bytes.length;
        // Asked for before scripts hear of this one, as they may end it.
        read();
        if (clock() - told >= PROGRESS_MS) tell();
        else if (!isTelling) { isTelling = true; later(tell, told + PROGRESS_MS - clock()); }
      }, (e) => this._fail("error", e && e.message ? e.message : String(e)));
      read();
    }
    _piece(bytes) {
      this._pieces.push(bytes);
      this._loaded += bytes.length;
      this._tell();
    }
    _tell() {
      const generation = this._send;
      this._state(3);
      if (this._async && generation === this._send) this._progress("progress");
    }
    // The whole response is there.
    _end() {
      const generation = this._send;
      if (this._async) this._progress("progress");
      if (generation !== this._send) return;
      this._remote = null;
      if (!this._isText()) {
        const bytes = this._pieces.length === 0 ? new Uint8Array(0) : joinPieces(this._pieces);
        this._pieces = [];
        if (this.responseType === "json") { try { this._response = JSON.parse(fromUtf8(bytes)); } catch (e) { this._response = null; } }
        else if (this.responseType === "arraybuffer") this._response = bytes.slice().buffer;
        else if (this.responseType === "blob") this._response = makeBlob(Blob, bytes, blobType(this._type || ""));
      }
      this._over("load");
    }
    _fail(type, message) {
      this._stop();
      this._forget();
      this.status = 0; this.statusText = ""; this._responseHeaders = null;
      H.log(2, "XMLHttpRequest failed: " + message);
      this._over(type);
    }
    _over(type) {
      const generation = this._send;
      this._sending = false;
      clearLater(this._timer);
      this._state(4);
      if (generation === this._send) this._progress(type);
      if (generation === this._send) this._progress("loadend");
    }
  }
  defineHandlers(XMLHttpRequest, "readystatechange");
  XMLHttpRequest.UNSENT = 0; XMLHttpRequest.OPENED = 1; XMLHttpRequest.HEADERS_RECEIVED = 2; XMLHttpRequest.LOADING = 3; XMLHttpRequest.DONE = 4;

  // ---------- beacons ----------
  let beaconBytes = 0;
  // Sends a body to `url`, if the ones on their way leave room for it.
  function sendBeacon(url, extracted) {
    const body = extracted.body === null ? null : bodyBytes(extracted.body);
    const size = body === null ? 0 : body.length;
    if (beaconBytes + size > 65536) return false;
    const headers = [];
    let mode = "no-cors";
    if (extracted.type !== null) {
      headers.push(["content-type", extracted.type]);
      // A type that is not CORS-safelisted makes the beacon a CORS request.
      if (!/^(application\/x-www-form-urlencoded|multipart\/form-data|text\/plain)(;|$)/i.test(extracted.type)) mode = "cors";
    }
    // (Beside the page, it goes on when the page is left, which is when most are sent.)
    if (H.fetchSend("POST", url, headerPairs(headers), body, mode, "include", "")) {
      recordResource(url, "beacon", clock(), 0);
      return true;
    }
    beaconBytes += size;
    later(() => {
      beaconBytes -= size;
      try { hostFetch("POST", url, headers, body, mode, "include", "", "beacon"); } catch (e) {
        H.log(0, "sendBeacon to " + url + " failed: " + (e && e.message ? e.message : String(e)));
      }
    }, 0);
    return true;
  }

  return {
    XMLHttpRequest, fetch, sendBeacon, multipart, parseMultipart, onAnswer, readRemote, closeRemote, takeRemote, expect, close,
  };
})
