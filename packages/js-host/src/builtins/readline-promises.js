// Node's `readline/promises`.
(function (natives, require, process) {
  "use strict";
  const { Interface: Lines } = require("internal/lines");
  const { clearLine, clearScreenDown, cursorTo, moveCursor } = require("internal/cursor");
  const { aborted, invalidType, wantBoolean, wantInteger, wantSignal } = require("internal/errors");
  const { addAbortListener } = require("events");
  const { Writable } = require("stream");

  class Interface extends Lines {
    get _isPromised() { return true; }
    question(query, options) {
      return new Promise((resolve, reject) => {
        const signal = options?.signal;
        let answered = resolve;
        if (signal) {
          wantSignal(signal, "options.signal");
          if (signal.aborted) throw aborted(signal);
          const stop = addAbortListener(signal, () => {
            this._questionCancel();
            reject(aborted(signal));
          });
          answered = (answer) => {
            stop[Symbol.dispose]();
            resolve(answer);
          };
        }
        this._question(query, answered);
      });
    }
  }

  // Collects what to write until `commit`.
  class Readline {
    #autoCommit = false;
    #stream;
    #todo = [];
    constructor(stream, options) {
      if (!(stream instanceof Writable) && !(typeof stream?.write === "function" && typeof stream.on === "function")) throw invalidType("stream", "Writable", stream);
      this.#stream = stream;
      if (options?.autoCommit != null) {
        wantBoolean(options.autoCommit, "options.autoCommit");
        this.#autoCommit = options.autoCommit;
      }
    }
    #add(act, ...args) {
      act({ write: (text) => {
        if (this.#autoCommit) process.nextTick(() => { this.#stream.write(text); });
        else this.#todo.push(text);
      } }, ...args);
      return this;
    }
    cursorTo(x, y) {
      wantInteger(x, "x");
      if (y != null) wantInteger(y, "y");
      return this.#add(cursorTo, x, y ?? undefined);
    }
    moveCursor(dx, dy) {
      if (dx || dy) {
        wantInteger(dx, "dx");
        wantInteger(dy, "dy");
      }
      return this.#add(moveCursor, dx, dy);
    }
    clearLine(dir) {
      wantInteger(dir, "dir", -1, 1);
      return this.#add(clearLine, dir);
    }
    clearScreenDown() { return this.#add(clearScreenDown); }
    commit() {
      return new Promise((resolve) => {
        this.#stream.write(this.#todo.join(""), resolve);
        this.#todo = [];
      });
    }
    rollback() {
      this.#todo = [];
      return this;
    }
  }

  return {
    Interface, Readline,
    createInterface(input, output, completer, terminal) { return new Interface(input, output, completer, terminal); },
  };
})
