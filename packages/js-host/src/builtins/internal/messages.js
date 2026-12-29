// `MessageChannel`, `MessagePort` and `MessageEvent`. While both ends are in this thread, messages
// are values in its memory. An end that goes to another thread, and then its peer, have the `half` of
// a channel of the host (`internal/crossing`).
(function (natives, require) {
  "use strict";
  const { fail } = require("internal/errors");
  const { defineProperty } = Object;
  const { countOf, copyOf } = natives;
  const secret = {};
  const NONE = [];

  function wantArguments(what, count, given) {
    if (given < count) throw fail(TypeError, "ERR_MISSING_ARGS", `Not enough arguments to ${what}`);
  }
  function finish(Class, name, members) {
    for (const key of members) defineProperty(Class.prototype, key, { enumerable: true });
    defineProperty(Class.prototype, Symbol.toStringTag, { value: name, configurable: true });
  }

  class MessageEvent extends Event {
    #data; #origin; #lastEventId; #source; #ports;
    constructor(type, options = undefined) {
      if (arguments.length < 1) throw new TypeError("MessageEvent constructor: 1 argument required, but only 0 found.");
      super(type, options);
      const { data = null, lastEventId = "", origin = "", ports = [], source = null } = options ?? {};
      if (source !== null && !(source instanceof MessagePort)) throw new TypeError("MessageEvent constructor: Expected eventInitDict.source to be an instance of MessagePort.");
      this.#data = data;
      this.#origin = `${origin}`;
      this.#lastEventId = `${lastEventId}`;
      this.#source = source;
      const all = [...ports];
      for (const port of all) if (!(port instanceof MessagePort)) throw new TypeError("MessageEvent constructor: Expected eventInitDict.ports to be instances of MessagePort.");
      this.#ports = Object.freeze(all);
    }
    get data() { return this.#data; }
    get origin() { return this.#origin; }
    get lastEventId() { return this.#lastEventId; }
    get source() { return this.#source; }
    get ports() { return this.#ports; }
    [natives.show]() { return ["MessageEvent", super[natives.show]()[1]]; }
  }
  finish(MessageEvent, "MessageEvent", ["data", "origin", "lastEventId", "source", "ports"]);

  // An end of a channel, whichever object has it: `queue` has what came and nobody took,
  // `{ data, ports }` or `CLOSE`, and `half` what came from another thread since. `id` is the event loop's number for it, while it has one.
  const CLOSE = { data: undefined, ports: NONE };
  const newEnd = () => ({ wrapper: undefined, peer: undefined, half: undefined, queue: [], id: undefined, isStarted: false, isClosed: false, isKept: false, hasOnly: false });
  // Has the event loop call `deliver` once for each of what waits.
  function wake(end, count = 1) {
    if (end.id === undefined) {
      end.id = natives.openPort(() => deliver(end));
      natives.keepPort(end.id, end.isKept);
    }
    for (let i = 0; i < count; i++) natives.tellPort(end.id);
  }
  function keep(end, isKept) {
    if (end.isClosed) return;
    end.isKept = isKept;
    if (end.id === undefined && isKept) wake(end, 0);
    if (end.id !== undefined) natives.keepPort(end.id, isKept);
  }
  const threads = natives.threads;
  let crossing;
  function cross() {
    if (crossing === undefined) {
      crossing = require("internal/crossing");
      crossing.use(kit);
    }
    return crossing;
  }
  // Has the event loop tell of what comes from another thread.
  function hear(end) {
    cross();
    if (end.id === undefined) wake(end, 0);
    threads().hear(end.half, end.id);
  }
  // The next message, if there is one. What cannot be read is one with an `error`.
  function next(end) {
    if (end.queue.length > 0) return end.queue.shift();
    if (end.half === undefined) return undefined;
    let letter;
    try {
      letter = threads().receive(end.half);
    } catch (error) {
      return { data: error, ports: [], error };
    }
    return letter === null ? CLOSE : letter === undefined ? undefined : { data: letter[1], ports: letter[2] };
  }
  // Takes the end of `port` out of it, for another thread.
  function giveHalf(port) {
    const end = giveEnd(port);
    if (end.id !== undefined) natives.closePort(end.id);
    end.id = undefined;
    if (end.half === undefined) {
      const [here, there] = threads().pair();
      const { peer, queue } = end;
      for (const message of queue) if (message !== CLOSE) cross().send(here, message.data, message.ports);
      end.half = there;
      if (peer === undefined) threads().close(here);
      else {
        peer.peer = undefined;
        peer.half = here;
        hear(peer);
      }
    }
    return end.half;
  }
  // For `internal/crossing`.
  const kit = {
    isPort: (value) => endOf(value) !== undefined,
    isClosed: (port) => endOf(port).isClosed,
    give: giveHalf,
    portOf(half) {
      const end = newEnd();
      end.half = half;
      const port = new MessagePort(secret, end);
      hear(end);
      return port;
    },
  };
  // Whether nothing comes any more but the end, which each port hears of, also if it did not start.
  function isOver(end) {
    if (end.queue.length > 0) return end.queue[0] === CLOSE;
    return end.half !== undefined && threads().isClosed(end.half) && threads().waiting(end.half) === 1;
  }
  function tellEnd(end) {
    keep(end, true);
    wake(end);
  }
  function send(end, message) {
    if (end.isClosed) return;
    end.queue.push(message);
    if (message === CLOSE && (end.isStarted || isOver(end))) tellEnd(end);
    else if (end.isStarted) wake(end);
  }
  function deliver(end) {
    if (end.isClosed || !end.isStarted && !isOver(end)) return;
    const message = next(end);
    if (message === undefined) return;
    if (message === CLOSE) {
      end.isClosed = true;
      natives.closePort(end.id);
      end.id = undefined;
      if (end.half !== undefined) threads().close(end.half);
      end.wrapper.dispatchEvent(new Event("close"));
      return;
    }
    const { wrapper } = end;
    if (end.hasOnly && message.error === undefined) {
      tellOnly(wrapper, message.data);
      return;
    }
    const had = countOf(wrapper, "message");
    wrapper.dispatchEvent(new MessageEvent(message.error === undefined ? "message" : "messageerror", { data: message.data, ports: message.ports }));
    // The last may have been there for one message only.
    if (had > 0 && countOf(wrapper, "message") === 0) keep(end, false);
  }
  function close(end) {
    if (end.isClosed || end.queue[end.queue.length - 1] === CLOSE) return;
    const { peer } = end;
    // (What came before is still told.)
    if (end.half !== undefined) {
      for (let message; (message = next({ ...end, queue: [] })) !== undefined && message !== CLOSE;) end.queue.push(message);
      threads().close(end.half);
      end.half = undefined;
    }
    end.peer = undefined;
    // (One that did not start does not tell of messages.)
    if (!end.isStarted) end.queue = [];
    send(end, CLOSE);
    if (peer !== undefined && peer.peer === end) {
      peer.peer = undefined;
      send(peer, CLOSE);
    }
  }

  const theEnd = (port) => {
    const end = endOf(port);
    if (end === undefined) throw fail(TypeError, "ERR_INVALID_THIS", 'Value of "this" must be of type MessagePort');
    return end;
  };
  let endOf, giveEnd, tellOnly;
  class MessagePort extends EventTarget {
    #end;
    // The functions behind `onmessage` and so on, and those that `on` added, by type.
    #handlers = { __proto__: null };
    #added = [];
    // If nothing but one function that `on` added listens to messages, that is it, and `hasOnly` of
    // the end says so: it wants no event. It is called as a method, which is the fastest.
    #only = undefined;
    static {
      tellOnly = (port, value) => {
        try { port.#only(value); } catch (error) { natives.nextTick(() => { throw error; }); }
      };
      endOf = (value) => (typeof value === "object" && value !== null && #end in value ? value.#end : undefined);
      // Another object gets the end; this one has none any longer, which looks closed.
      giveEnd = (port) => {
        const end = port.#end;
        port.#end = newEnd();
        port.#end.isClosed = true;
        port.#end.wrapper = port;
        return end;
      };
    }
    constructor(by = undefined, end = undefined) {
      if (by !== secret) throw fail(TypeError, "ERR_CONSTRUCT_CALL_INVALID", "Constructor cannot be called");
      super();
      this.#end = end;
      end.wrapper = this;
    }
    postMessage(...given) {
      const end = typeof this === "object" && this !== null && #end in this ? this.#end : theEnd(this);
      wantArguments("MessagePort.postMessage", 1, given.length);
      const message = given[0], options = given[1];
      if (options === undefined || options === null) {
        if (end.half !== undefined) crossing.send(end.half, message);
        else {
          const data = copyOf(message);
          if (end.peer !== undefined) send(end.peer, { data, ports: NONE });
        }
        return;
      }
      const isList = typeof options === "object" && typeof options[Symbol.iterator] === "function";
      const list = [...((isList ? options : options.transfer) ?? [])];
      if (list.includes(this)) throw new DOMException("Transfer list contains source port", "DataCloneError");
      if (crossing !== undefined) crossing.checkList(list);
      if (end.half !== undefined) {
        cross().send(end.half, message, list);
        return;
      }
      const [data, moved] = natives.clone(message, list);
      if (end.peer !== undefined) send(end.peer, { data, ports: moved.filter((one) => endOf(one) !== undefined) });
    }
    start() {
      const end = theEnd(this);
      if (end.isStarted || end.isClosed) return;
      end.isStarted = true;
      const count = end.queue.length + (end.half === undefined ? 0 : threads().waiting(end.half));
      if (count > 0) wake(end, count);
      if (end.queue[end.queue.length - 1] === CLOSE) keep(end, true);
    }
    close() { close(theEnd(this)); }
    ref() { keep(theEnd(this), true); }
    unref() { keep(theEnd(this), false); }
    hasRef() {
      const end = theEnd(this);
      return end.isKept && !end.isClosed;
    }
    get onmessage() { return this.#handlers.message?.callback ?? null; }
    set onmessage(callback) { this.#handle("message", callback); }
    get onmessageerror() { return this.#handlers.messageerror?.callback ?? null; }
    set onmessageerror(callback) { this.#handle("messageerror", callback); }
    #handle(type, callback) {
      const known = this.#handlers[type];
      if (typeof callback !== "function") {
        if (known !== undefined) this.removeEventListener(type, known.listener);
        delete this.#handlers[type];
      } else if (known !== undefined) known.callback = callback;
      else {
        const handler = { callback, listener: (event) => Reflect.apply(handler.callback, this, [event]) };
        this.#handlers[type] = handler;
        this.addEventListener(type, handler.listener);
      }
    }
    // Who listens to messages wants them, and the program goes on for that.
    addEventListener(type, listener, options) {
      const had = countOf(this, "message");
      super.addEventListener(type, listener, options);
      this.#findOnly();
      if (had > 0 || countOf(this, "message") === 0) return;
      this.ref();
      this.start();
    }
    removeEventListener(type, listener, options) {
      const had = countOf(this, "message");
      super.removeEventListener(type, listener, options);
      this.#findOnly();
      if (had > 0 && countOf(this, "message") === 0) this.unref();
    }
    // As an emitter of Node's: listeners get the message itself.
    on(type, listener) { return this.#add(type, listener, false); }
    once(type, listener) { return this.#add(type, listener, true); }
    #findOnly() {
      const own = this.#added.filter((one) => one.type === "message");
      const has = own.length === 1 && !own[0].isOnce && countOf(this, "message") === 1 && natives.listenersOf(this, "message")[0] === own[0].own;
      this.#only = has ? own[0].listener : undefined;
      this.#end.hasOnly = has;
    }
    #add(type, listener, isOnce) {
      if (typeof listener !== "function") throw require("internal/errors").invalidType("listener", "Function", listener);
      const added = {
        type, listener, isOnce,
        own: (event) => {
          if (isOnce) this.off(type, listener);
          Reflect.apply(listener, this, event instanceof MessageEvent ? [event.data] : type === "close" ? [] : [event]);
        },
      };
      this.#added.push(added);
      this.addEventListener(type, added.own);
      return this;
    }
    off(type, listener) {
      const at = this.#added.findLastIndex((one) => one.type === type && one.listener === listener);
      if (at >= 0) this.removeEventListener(type, this.#added.splice(at, 1)[0].own);
      return this;
    }
    removeAllListeners(type = undefined) {
      for (const one of [...this.#added]) if (type === undefined || one.type === type) this.off(one.type, one.listener);
      return this;
    }
    emit(type, value) {
      const has = countOf(this, type) > 0;
      if (has) this.dispatchEvent(type === "message" ? new MessageEvent(type, { data: value }) : new Event(type));
      return has;
    }
    listenerCount(type) { return countOf(this, type); }
    eventNames() { return [...new Set(this.#added.map(({ type }) => type))]; }
    [natives.show]() {
      const end = theEnd(this);
      return ["MessagePort", { active: !end.isClosed, refed: this.hasRef() }];
    }
  }
  for (const [alias, name] of [["addListener", "on"], ["removeListener", "off"]]) {
    defineProperty(MessagePort.prototype, alias, { value: MessagePort.prototype[name], writable: true, configurable: true });
  }
  finish(MessagePort, "MessagePort", ["postMessage", "start", "close", "ref", "unref", "hasRef", "onmessage", "onmessageerror"]);

  class MessageChannel {
    #ports;
    constructor() {
      const [first, second] = [newEnd(), newEnd()];
      first.peer = second;
      second.peer = first;
      this.#ports = [new MessagePort(secret, first), new MessagePort(secret, second)];
    }
    get port1() { return this.#ports[0]; }
    get port2() { return this.#ports[1]; }
    [natives.show]() { return ["MessageChannel", { port1: this.port1, port2: this.port2 }]; }
  }
  finish(MessageChannel, "MessageChannel", ["port1", "port2"]);

  // What clones of values do with ports.
  natives.extendClones((value) => {
    if (value instanceof MessageEvent) throw new DOMException("Cannot clone object of unsupported type.", "DataCloneError");
    if (endOf(value) === undefined && !(value instanceof MessageChannel)) return undefined;
    throw new DOMException("Object that needs transfer was found in message but not listed in transferList", "DataCloneError");
  }, (port) => {
    const end = endOf(port);
    if (end === undefined) return undefined;
    if (end.isClosed) throw new DOMException("MessagePort in transfer list is already detached", "DataCloneError");
    // The object is there before anything moves, since moving must not fail.
    const made = new MessagePort(secret, newEnd());
    return [made, () => {
      const moved = giveEnd(port);
      if (moved.id !== undefined) natives.closePort(moved.id);
      moved.id = undefined;
      moved.isStarted = moved.isKept = false;
      const own = endOf(made);
      Object.assign(own, { peer: moved.peer, half: moved.half, queue: moved.queue });
      if (moved.peer !== undefined) moved.peer.peer = own;
      if (own.half !== undefined) hear(own);
      if (own.queue[own.queue.length - 1] === CLOSE) wake(own);
    }];
  });

  // For `worker_threads`: the next message, without waiting.
  function receiveMessageOnPort(port) {
    const end = endOf(port);
    if (end === undefined) throw fail(TypeError, "ERR_INVALID_ARG_TYPE", 'The "port" argument must be a MessagePort instance');
    if (end.isClosed || end.queue[0] === CLOSE) return undefined;
    const message = next(end);
    if (message === undefined || message === CLOSE) return undefined;
    if (!end.isStarted && isOver(end)) tellEnd(end);
    return { message: message.data };
  }

  return { cross, kit, MessageChannel, MessageEvent, MessagePort, receiveMessageOnPort };
})
