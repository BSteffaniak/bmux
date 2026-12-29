// `BroadcastChannel`: what one member of a name tells, all others hear, in every thread.
(function (natives, require) {
  "use strict";
  const { fail } = require("internal/errors");
  const { MessageEvent, kit } = require("internal/messages");
  const { open, pack } = require("internal/crossing");
  const { defineProperty } = Object;
  const threads = natives.threads();

  class BroadcastChannel extends EventTarget {
    #name; #member; #half; #id;
    #handlers = { __proto__: null };
    constructor(name) {
      if (arguments.length === 0) throw fail(TypeError, "ERR_MISSING_ARGS", 'The "name" argument must be specified');
      super();
      this.#name = `${name}`;
      [this.#member, this.#half] = threads.join(this.#name);
      this.#id = natives.openPort(() => this.#hear());
      threads.hear(this.#half, this.#id);
    }
    #hear() {
      if (this.#id === undefined) return;
      const letter = threads.receive(this.#half);
      if (letter === undefined || letter === null) return;
      let event;
      try {
        event = new MessageEvent("message", { data: open(letter, kit).data });
      } catch (error) {
        event = new MessageEvent("messageerror", { data: error });
      }
      this.dispatchEvent(event);
    }
    get name() { return this.#name; }
    close() {
      if (this.#id === undefined) return;
      natives.closePort(this.#id);
      this.#id = undefined;
      threads.close(this.#half);
      threads.leave(this.#name, this.#member);
    }
    postMessage(message) {
      if (arguments.length === 0) throw fail(TypeError, "ERR_MISSING_ARGS", 'The "message" argument must be specified');
      if (this.#id === undefined) throw new DOMException("BroadcastChannel is closed.", "InvalidStateError");
      const [bytes, , , shared] = pack(message, [], kit);
      threads.tellOthers(this.#name, this.#member, bytes, shared);
    }
    ref() {
      if (this.#id !== undefined) natives.keepPort(this.#id, true);
      return this;
    }
    unref() {
      if (this.#id !== undefined) natives.keepPort(this.#id, false);
      return this;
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
    [natives.show]() { return ["BroadcastChannel", { name: this.#name, active: this.#id !== undefined }]; }
  }
  for (const name of ["name", "close", "postMessage", "ref", "unref", "onmessage", "onmessageerror"]) defineProperty(BroadcastChannel.prototype, name, { enumerable: true });
  defineProperty(BroadcastChannel.prototype, Symbol.toStringTag, { value: "BroadcastChannel", configurable: true });
  return { BroadcastChannel };
})
