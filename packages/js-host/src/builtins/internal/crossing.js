// How values get to other threads: the host writes them down as `v8.serialize` does (copies.rs), but
// for ports, which move, and for what `structuredClone` knows of the web's objects. `kit` is of
// `internal/messages`: `isPort(value)` tells ports, `isClosed(port)` those without an end,
// `give(port)` takes a port's end out of it, and `portOf(half)` makes a port of an end of a channel.
(function (natives, require) {
  "use strict";
  const types = require("util/types");
  const { toString } = Object.prototype;
  const threads = natives.threads();

  const NEEDS_MOVE = "Object that needs transfer was found in message but not listed in transferList";
  const BLOB = 0, ERROR = 1;
  // Objects of ours that are more than their properties, by what they call themselves.
  const UNCLONEABLE = new Set(["Headers", "URL", "URLSearchParams", "FormData", "Request", "Response", "MessageEvent", "KeyObject", "PublicKeyObject", "PrivateKeyObject", "SecretKeyObject", "CryptoKey"].map((name) => `[object ${name}]`));

  // Those that move, or have ports, which none of these does yet.
  const MOVED = new Set(["ReadableStream", "WritableStream", "TransformStream", "MessageChannel"].map((name) => `[object ${name}]`));

  const refused = (message) => new DOMException(message, "DataCloneError");
  // What `worker_threads` was told to keep here.
  const fixed = new WeakSet(), alone = new WeakSet();
  let kit;

  // Fails if one of `list` cannot move, or if it is there twice.
  function checkList(list) {
    const seen = new Set();
    for (const item of list) {
      const isBuffer = types.isArrayBuffer(item);
      if (!isBuffer && !kit.isPort(item)) throw refused("Found invalid value in transferList.");
      if (fixed.has(item) || isBuffer && item.detached) throw refused("Cannot transfer object of unsupported type.");
      if (seen.has(item)) throw refused(isBuffer ? "Transfer list contains duplicate ArrayBuffer" : "Transfer list contains duplicate host object");
      if (!isBuffer && kit.isClosed(item)) throw refused("MessagePort in transfer list is already detached");
      seen.add(item);
    }
  }

  // The number of a port in `ports`, or what `make` makes another object of; nothing for one that
  // is only its properties.
  function own(value, ports) {
    if (alone.has(value)) throw refused("Cannot clone object of unsupported type.");
    if (kit.isPort(value)) {
      const at = ports === undefined ? -1 : ports.indexOf(value);
      if (at < 0) throw refused(NEEDS_MOVE);
      return at;
    }
    if (value instanceof DOMException) return [ERROR, value.message, value.name, value.stack];
    const name = toString.call(value);
    if (name === "[object Blob]" || name === "[object File]") {
      const { internals } = require("internal/web-fetch");
      if (!internals.isBlob(value)) return undefined;
      const [bytes, type] = internals.readBlob(value);
      return [BLOB, bytes, type, value.name, value.lastModified];
    }
    if (MOVED.has(name)) throw refused(NEEDS_MOVE);
    if (UNCLONEABLE.has(name)) throw refused("Cannot clone object of unsupported type.");
    return undefined;
  }
  function make([kind, ...parts]) {
    if (kind === ERROR) {
      const [message, name, stack] = parts;
      const error = new DOMException(message, name);
      Object.defineProperty(error, "stack", { value: stack, writable: true, configurable: true });
      return error;
    }
    const [bytes, type, name, lastModified] = parts;
    return name === undefined ? new Blob([bytes], { type }) : new File([bytes], name, { type, lastModified });
  }

  return {
    checkList, fixed,
    // Has the host cross with the ports of `internal/messages`.
    use(ports) {
      kit = ports;
      threads.crossing(own, (what, isText) => refused(isText ? what : `${natives.told(what)} could not be cloned.`), make, kit.give, kit.portOf);
    },
    // Sends `value`, and what of `list` moves with it. If it fails, nothing moved.
    send(half, value, list) {
      if (list === undefined || list.length === 0) {
        threads.send(half, value);
        return;
      }
      checkList(list);
      threads.send(half, value, list.filter((item) => types.isArrayBuffer(item)), list.filter((item) => kit.isPort(item)));
    },
    // Whether it can be written down.
    canSend(value) {
      try {
        threads.tryOut(value);
        return true;
      } catch {
        return false;
      }
    },
    keepHere(value) {
      alone.add(value);
      threads.askAll();
    },
  };
})
