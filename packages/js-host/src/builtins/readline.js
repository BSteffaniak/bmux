// Node's `readline`.
(function (natives, require) {
  "use strict";
  const { lazily } = require("internal/stand-ins");
  const { cursorTo, moveCursor, clearLine, clearScreenDown } = require("internal/cursor");
  const { emitKeypressEvents } = require("internal/keys");
  const { Interface: Lines } = require("internal/lines");
  const { aborted, wantSignal } = require("internal/errors");
  const { addAbortListener } = require("events");
  const { setPrototypeOf } = Object;

  function Interface(input, output, completer, terminal) {
    if (!(this instanceof Interface)) return new Interface(input, output, completer, terminal);
    Lines.call(this, input, output, completer, terminal);
  }
  setPrototypeOf(Interface.prototype, Lines.prototype);
  setPrototypeOf(Interface, Lines);

  Interface.prototype.question = function (query, options, callback) {
    if (typeof options === "function") [options, callback] = [undefined, options];
    const signal = options?.signal;
    if (signal) {
      wantSignal(signal, "options.signal");
      if (signal.aborted) return;
      const stop = addAbortListener(signal, () => { this._questionCancel(); });
      const answered = callback;
      callback = typeof answered === "function" ? (answer) => {
        stop[Symbol.dispose]();
        answered(answer);
      } : answered;
    }
    if (typeof callback === "function") this._question(query, callback);
  };
  Object.defineProperty(Interface.prototype.question, Symbol.for("nodejs.util.promisify.custom"), {
    value: function question(query, options) {
      const signal = options?.signal;
      if (signal?.aborted) return Promise.reject(aborted(signal));
      return new Promise((resolve, reject) => {
        let answered = resolve;
        if (signal) {
          const stop = addAbortListener(signal, () => { reject(aborted(signal)); });
          answered = (answer) => {
            stop[Symbol.dispose]();
            resolve(answer);
          };
        }
        this.question(query, options, answered);
      });
    },
  });

  return lazily({
    Interface, clearLine, clearScreenDown,
    createInterface(input, output, completer, terminal) { return new Interface(input, output, completer, terminal); },
    cursorTo, emitKeypressEvents, moveCursor,
  }, { promises: () => require("readline/promises") });
})
