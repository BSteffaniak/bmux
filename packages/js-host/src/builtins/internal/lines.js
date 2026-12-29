// What `readline` and `readline/promises` have in common: lines from a stream, which a person can
// edit if it is a terminal.
(function (natives, require, process) {
  "use strict";
  const { StringDecoder } = require("string_decoder");
  const EventEmitter = require("events");
  const { emitKeypressEvents } = require("internal/keys");
  const { clearScreenDown, cursorTo, moveCursor } = require("internal/cursor");
  const { fail, invalidType, invalidValue, wantInteger, wantNumber, wantSignal } = require("internal/errors");
  const { isArray } = Array;
  const { defineProperty, setPrototypeOf } = Object;

  const ENDS = /\r\n|[\n\r\u2028\u2029]/;
  const LEAST_CRLF_DELAY = 100;
  const MOST_CHANGES = 2048, MOST_KILLED = 32;
  const HIGH_WATER_MARK = 1024;
  // Before each line of an entry of the history that has some, but the first.
  const MORE = "| ";
  const wantOpen = (lines) => {
    if (lines.closed) throw fail(Error, "ERR_USE_AFTER_CLOSE", "readline was closed");
  };
  // `lines` in the history are in one, from the last to the first.
  const turned = (text, from, to) => (text.includes(from) ? text.split(from).reverse().join(to) : text);
  const isDumb = () => process.env.TERM === "dumb";

  function Interface(input, output, completer, terminal) {
    EventEmitter.call(this);
    let options = {};
    if (input?.input) {
      options = input;
      ({ input, output, completer, terminal } = options);
    }
    const { history = [], historySize = 30, escapeCodeTimeout = 500, tabSize = 8, signal, prompt = "> ", crlfDelay } = options;
    wantSignal(signal, "options.signal");
    if (completer !== undefined && typeof completer !== "function") throw invalidValue("completer", completer);
    if (!Number.isFinite(escapeCodeTimeout)) throw invalidValue("input.escapeCodeTimeout", escapeCodeTimeout);
    wantInteger(tabSize, "tabSize", 1, 2 ** 32 - 1);
    if (!isArray(history)) throw invalidType("history", "Array", history);
    wantNumber(historySize, "size", 0);
    if (terminal === undefined) terminal = output?.isTTY;

    // What is not for others; Node's names that start with `_` lead to some of it.
    defineProperty(this, kState, { value: {
      prompt, oldPrompt: undefined, onAnswer: null, returnAt: 0, rows: 0, buffered: "",
      previousKey: undefined, search: null, column: undefined, undo: [], redo: [],
      killed: [], killedAt: 0, isYanking: false, sawKeyPress: false, dedupes: !!options.removeHistoryDuplicates,
      iterator: undefined, decoder: new StringDecoder("utf8"),
    } });
    this.isCompletionEnabled = true;
    this.escapeCodeTimeout = escapeCodeTimeout;
    this.tabSize = tabSize;
    this.history = history;
    this.historyIndex = -1;
    this.historySize = historySize;
    this.line = "";
    this.output = output;
    this.input = input;
    this.crlfDelay = crlfDelay ? Math.max(LEAST_CRLF_DELAY, crlfDelay) : LEAST_CRLF_DELAY;
    this.completer = completer;
    this.terminal = !!terminal;

    const listen = (stream, name, listener) => {
      stream.on(name, listener);
      this.once("close", () => { stream.removeListener(name, listener); });
    };
    const failed = (error) => { this.emit("error", error); };
    input.on("error", failed);
    this.once("close", () => { input.removeListener("error", failed); });
    if (this.terminal) {
      emitKeypressEvents(input, this);
      listen(input, "keypress", (text, key) => { this._ttyWrite(text, key); });
      listen(input, "end", () => {
        if (this.line.length > 0) this._onLine(this.line);
        this.close();
      });
      this._setRawMode(true);
      this.cursor = 0;
      if (output != null) listen(output, "resize", () => { this._refreshLine(); });
    } else {
      listen(input, "data", (data) => { this._normalWrite(data); });
      listen(input, "end", () => {
        const { buffered } = this[kState];
        if (buffered !== "") this._onLine(buffered);
        this.close();
      });
    }
    if (signal) {
      const close = () => { this.close(); };
      if (signal.aborted) {
        process.nextTick(close);
      } else {
        const stop = EventEmitter.addAbortListener(signal, close);
        this.once("close", () => { stop[Symbol.dispose](); });
      }
    }
    input.resume();
  }
  setPrototypeOf(Interface.prototype, EventEmitter.prototype);
  setPrototypeOf(Interface, EventEmitter);
  const kState = Symbol("kState");

  // Methods like those of a class, but which `Interface` can be called without `new` for.
  const methods = class {
    get columns() { return this.output?.columns || Infinity; }
    getPrompt() { return this[kState].prompt; }
    setPrompt(prompt) { this[kState].prompt = prompt; }
    prompt(preserveCursor) {
      if (this.paused) this.resume();
      if (this.terminal && !isDumb()) {
        if (!preserveCursor) this.cursor = 0;
        this._refreshLine();
      } else {
        this._writeToOutput(this[kState].prompt);
      }
    }
    pause() {
      wantOpen(this);
      if (this.paused) return this;
      this.input.pause();
      this.paused = true;
      this.emit("pause");
      return this;
    }
    resume() {
      wantOpen(this);
      if (!this.paused) return this;
      this.input.resume();
      this.paused = false;
      this.emit("resume");
      return this;
    }
    write(data, key) {
      wantOpen(this);
      if (this.paused) this.resume();
      if (this.terminal) this._ttyWrite(data, key);
      else this._normalWrite(data);
    }
    close() {
      if (this.closed) return;
      this.pause();
      if (this.terminal) this._setRawMode(false);
      this.closed = true;
      this.emit("close");
    }
    [Symbol.dispose]() { this.close(); }
    [Symbol.asyncIterator]() {
      const state = this[kState];
      if (state.iterator) return state.iterator;
      // It may have paused lines that ended since.
      const source = {
        on: (...args) => { this.on(...args); },
        removeListener: (...args) => { this.removeListener(...args); },
        pause: () => { if (!this.closed) this.pause(); },
        resume: () => { if (!this.closed) this.resume(); },
        listenerCount: (name) => this.listenerCount(name),
      };
      const iterator = EventEmitter.on(source, "line", { close: ["close"], highWaterMark: HIGH_WATER_MARK, [Symbol.for("nodejs.unwrapArgs")]: true });
      const stop = iterator.return;
      iterator.return = () => {
        this.close();
        return stop.call(iterator);
      };
      return state.iterator = iterator;
    }

    // ---------- Questions ----------

    _question(query, onAnswer) {
      wantOpen(this);
      const state = this[kState];
      if (!state.onAnswer) {
        state.oldPrompt = state.prompt;
        this.setPrompt(query);
        state.onAnswer = onAnswer;
      }
      this.prompt();
    }
    _questionCancel() {
      const state = this[kState];
      if (!state.onAnswer) return;
      state.onAnswer = null;
      this.setPrompt(state.oldPrompt);
      this.clearLine();
    }
    _onLine(line) {
      const state = this[kState], { onAnswer } = state;
      if (!onAnswer) {
        this.emit("line", line);
        return;
      }
      state.onAnswer = null;
      this.setPrompt(state.oldPrompt);
      onAnswer(line);
    }

    // ---------- Without a terminal ----------

    _normalWrite(data) {
      if (data === undefined) return;
      const state = this[kState];
      let text = state.decoder.write(data);
      if (text === "") return;
      if (state.returnAt) {
        if (text[0] === "\n" && Date.now() - state.returnAt <= this.crlfDelay) text = text.slice(1);
        state.returnAt = 0;
        if (text === "") return;
      }
      if (text.endsWith("\r")) state.returnAt = Date.now();
      if (!ENDS.test(text)) {
        state.buffered += text;
        return;
      }
      const lines = (state.buffered + text).split(ENDS);
      state.buffered = lines.pop();
      for (const line of lines) this._onLine(line);
    }

    // ---------- What is shown ----------

    _setRawMode(mode) {
      const { input } = this, before = input.isRaw;
      if (typeof input.setRawMode === "function") input.setRawMode(mode);
      return before;
    }
    _writeToOutput(text) {
      if (typeof text !== "string") text = `${text}`;
      if (this.output != null) this.output.write(text);
    }
    // Where the cursor is after `text`.
    _getDisplayPos(text) {
      const { columns, tabSize } = this;
      let offset = 0, rows = 0;
      if (text.includes("\x1b") || text.includes("\x9b")) text = require("util").stripVTControlCharacters(text);
      for (const c of text) {
        if (c === "\n") {
          rows += Math.ceil(offset / columns) || 1;
          offset = 0;
        } else if (c === "\t") {
          offset += tabSize - (offset % tabSize);
        } else if (c >= " " && c <= "~") {
          offset++;
        } else {
          const width = natives.textWidth(c);
          // It does not begin in the last column.
          if (width === 2 && (offset + 1) % columns === 0) offset++;
          offset += width;
        }
      }
      const cols = columns === Infinity ? offset : offset % columns;
      if (columns !== Infinity) rows += (offset - cols) / columns;
      return { cols, rows };
    }
    // The text with what stands before each of its lines.
    _shown(text) { return text.includes("\n") ? text.replaceAll("\n", `\n${MORE}`) : text; }
    getCursorPos() { return this._getDisplayPos(`${this[kState].prompt}${this._shown(this.line.slice(0, this.cursor))}`); }
    _getCursorPos() { return this.getCursorPos(); }
    _refreshLine() {
      const state = this[kState], { output } = this;
      const text = `${state.prompt}${this._shown(this.line)}`;
      const end = this._getDisplayPos(text), at = this.getCursorPos();
      if (state.rows > 0) moveCursor(output, 0, -state.rows);
      cursorTo(output, 0);
      clearScreenDown(output);
      this._writeToOutput(text);
      // Terminals stay in the last column until more comes.
      if (end.cols === 0) this._writeToOutput(" ");
      cursorTo(output, at.cols);
      if (end.rows > at.rows) moveCursor(output, 0, at.rows - end.rows);
      state.rows = at.rows;
    }
    clearLine() {
      this._moveCursor(Infinity);
      this._writeToOutput("\r\n");
      this.line = "";
      this.cursor = 0;
      this[kState].rows = 0;
    }
    _moveCursor(by) {
      if (by === 0) return;
      const before = this.getCursorPos();
      this.cursor = Math.min(Math.max(this.cursor + by, 0), this.line.length);
      const after = this.getCursorPos();
      if (before.rows === after.rows) moveCursor(this.output, after.cols - before.cols, 0);
      else this._refreshLine();
    }
    _set(line, cursor = line.length) {
      this.line = line;
      this.cursor = cursor;
      this._refreshLine();
    }

    // ---------- Changes ----------

    // Notes how it was, for `_undo`.
    _beforeEdit() {
      const { undo } = this[kState];
      undo.push([this.line, this.cursor]);
      if (undo.length > MOST_CHANGES) undo.shift();
    }
    _exchange(from, to) {
      if (from.length === 0) return;
      to.push([this.line, this.cursor]);
      this._set(...from.pop());
    }
    _undo() { this._exchange(this[kState].undo, this[kState].redo); }
    _redo() { this._exchange(this[kState].redo, this[kState].undo); }
    _insertString(text) {
      const { line, cursor } = this;
      this._beforeEdit();
      const isEnd = cursor === line.length;
      const before = this.getCursorPos();
      this.line = isEnd ? line + text : line.slice(0, cursor) + text + line.slice(cursor);
      this.cursor = cursor + text.length;
      // Of what is pasted, all is drawn with the last character.
      if (this.isCompletionEnabled && (!isEnd || before.rows < this.getCursorPos().rows)) this._refreshLine();
      else this._writeToOutput(text);
    }
    // Deletes what is between the cursor and `to`.
    _delete(to) {
      const { line, cursor } = this;
      this._beforeEdit();
      const [start, end] = to < cursor ? [to, cursor] : [cursor, to];
      this._set(line.slice(0, start) + line.slice(end), start);
      return line.slice(start, end);
    }
    _leftOf() { return this.cursor > 1 && this.line.codePointAt(this.cursor - 2) > 0xffff ? 2 : 1; }
    _rightOf() { return this.line.codePointAt(this.cursor) > 0xffff ? 2 : 1; }
    _deleteLeft() { if (this.cursor > 0 && this.line.length > 0) this._delete(this.cursor - this._leftOf()); }
    _deleteRight() { if (this.cursor < this.line.length) this._delete(this.cursor + this._rightOf()); }
    _toLeftWord() {
      const before = [...this.line.slice(0, this.cursor)].reverse().join("");
      return this.cursor - /^\s*(?:[^\w\s]+|\w+)?/.exec(before)[0].length;
    }
    _wordLeft() { if (this.cursor > 0) this._moveCursor(this._toLeftWord() - this.cursor); }
    _wordRight() {
      if (this.cursor < this.line.length) this._moveCursor(/^(?:\s+|[^\w\s]+|\w+)\s*/.exec(this.line.slice(this.cursor))[0].length);
    }
    _deleteWordLeft() { if (this.cursor > 0) this._delete(this._toLeftWord()); }
    _deleteWordRight() {
      if (this.cursor < this.line.length) this._delete(this.cursor + /^(?:\s+|\W+|\w+)\s*/.exec(this.line.slice(this.cursor))[0].length);
    }
    _deleteLineLeft() { this._kill(this._delete(0)); }
    _deleteLineRight() { this._kill(this._delete(this.line.length)); }
    _kill(text) {
      const state = this[kState];
      if (!text || text === state.killed[0]) return;
      state.killed.unshift(text);
      state.killedAt = 0;
      if (state.killed.length > MOST_KILLED) state.killed.pop();
    }
    _yank() {
      const state = this[kState];
      if (state.killed.length === 0) return;
      state.isYanking = true;
      this._insertString(state.killed[state.killedAt]);
    }
    _yankPop() {
      const state = this[kState], { killed } = state;
      if (!state.isYanking || killed.length < 2) return;
      const start = this.cursor - killed[state.killedAt].length;
      state.killedAt = (state.killedAt + 1) % killed.length;
      const text = killed[state.killedAt];
      this._set(this.line.slice(0, start) + text + this.line.slice(this.cursor), start + text.length);
    }

    // ---------- History ----------

    _addHistory() {
      const { line, history, historySize } = this;
      if (historySize === 0 || line.trim().length === 0) return line;
      const entry = turned(line, "\n", "\r");
      if (history[0] !== entry) {
        if (this[kState].dedupes) {
          const at = history.indexOf(entry);
          if (at >= 0) history.splice(at, 1);
        }
        history.unshift(entry);
        if (history.length > historySize) history.pop();
      }
      this.historyIndex = -1;
      this.emit("history", history);
      return turned(entry, "\r", "\r");
    }
    // The next entry that starts with what was typed, `by` (1: older) from this one.
    _historyMove(by) {
      const { history, line } = this, search = this[kState].search ?? "";
      let at = this.historyIndex + by;
      while (at >= 0 && at < history.length && (!history[at].startsWith(search) || line === history[at])) at += by;
      this.historyIndex = at;
      this._beforeEdit();
      this._set(at >= 0 && at < history.length ? turned(history[at], "\r", "\n") : search);
    }
    _historyPrev() { if (this.historyIndex < this.history.length && this.history.length > 0) this._historyMove(1); }
    _historyNext() { if (this.historyIndex >= 0) this._historyMove(-1); }
    // To the line above (-1) or below in an entry that has some. Whether there is one.
    _lineMove(by) {
      const { line, cursor } = this, state = this[kState];
      if (!line.includes("\n")) return false;
      const lines = line.split("\n");
      const start = line.lastIndexOf("\n", cursor - 1) + 1;
      const row = line.slice(0, start).split("\n").length - 1;
      const to = lines[row + by];
      if (to === undefined) return false;
      state.column ??= cursor - start;
      let at = Math.min(state.column, to.length);
      for (let i = 0; i < row + by; i++) at += lines[i].length + 1;
      this.cursor = at;
      this._refreshLine();
      return true;
    }

    // ---------- Completion ----------

    _tabComplete(isAgain) {
      const { completer } = this;
      const done = (error, value) => {
        this.resume();
        if (error) this._writeToOutput(`Tab completion error: ${require("util").inspect(error)}`);
        else this._completed(value, isAgain);
      };
      this.pause();
      const before = this.line.slice(0, this.cursor);
      if (this._isPromised) (async () => completer(before))().then((value) => done(null, value), done);
      else if (completer.length === 2) completer(before, done);
      else done(null, completer(before));
    }
    _completed([all, typed], isAgain) {
      if (!all || all.length === 0) return;
      const { cursor, line } = this;
      const known = all.filter((one) => one !== "").sort();
      // All between the first and the last have what these two begin with.
      const [first = "", last = ""] = [known[0], known.at(-1)];
      let end = 0;
      while (end < first.length && first[end] === last[end]) end++;
      const prefix = first.slice(0, end);
      if (prefix.startsWith(typed) && prefix.length > typed.length) {
        this._insertString(prefix.slice(typed.length));
        return;
      }
      if (!typed.startsWith(prefix)) {
        const start = cursor - typed.length;
        this._set(line.slice(0, start) + prefix + line.slice(cursor), start + prefix.length);
        return;
      }
      if (!isAgain) return;
      const widths = all.map((one) => natives.textWidth(one));
      const width = Math.max(...widths) + 2;
      const columns = this.columns === Infinity ? 1 : Math.floor(this.columns / width) || 1;
      let text = "\r\n", column = 0, space = 0;
      all.forEach((one, i) => {
        if (one === "" || column === columns) {
          text += "\r\n";
          column = space = 0;
        } else {
          text += " ".repeat(space);
        }
        if (one === "") {
          text += "\r\n";
        } else {
          text += one;
          space = width - widths[i];
          column++;
        }
      });
      if (column !== 0) text += "\r\n\r\n";
      this._writeToOutput(text);
      this._refreshLine();
    }

    // ---------- Keys ----------

    _line() {
      const line = this._addHistory(), state = this[kState];
      state.undo = [];
      state.redo = [];
      this.clearLine();
      this._onLine(line);
    }
    _interrupted() {
      if (this.listenerCount("SIGINT") > 0) this.emit("SIGINT");
      else this.close();
    }
    // Ctrl-Z: as nobody else hears of the key, this program stops itself.
    _suspend() {
      if (process.platform === "win32") return;
      if (this.listenerCount("SIGTSTP") > 0) {
        this.emit("SIGTSTP");
        return;
      }
      process.once("SIGCONT", () => {
        if (this.closed) return;
        // Other programs may have read from the terminal since.
        if (!this.paused) {
          this.pause();
          this.emit("SIGCONT");
        }
        this._setRawMode(true);
        this._refreshLine();
      });
      this._setRawMode(false);
      process.kill(process.pid, "SIGTSTP");
    }
    _typed(text) {
      if (typeof text !== "string" || text === "") return;
      const parts = text.split(ENDS);
      const rest = parts.pop();
      for (const part of parts) {
        if (part) this._insertString(part);
        this._line();
      }
      if (rest) this._insertString(rest);
    }
    _ttyWriteDumb(text, key) {
      if (key.name === "escape") return;
      if (key.ctrl && key.name === "c") this._interrupted();
      else if (key.ctrl && key.name === "d") this.close();
      else if (key.name === "return" || key.name === "enter") this._enter(key.name);
      else if (typeof text === "string" && text) {
        this.line += text;
        this.cursor += text.length;
        this._writeToOutput(text);
      }
    }
    // A line end can be two characters.
    _enter(name) {
      const state = this[kState];
      const isSecond = name === "enter" && Date.now() - state.returnAt <= this.crlfDelay && state.returnAt !== 0;
      state.returnAt = name === "return" ? Date.now() : 0;
      if (!isSecond) this._line();
    }
    _ttyWrite(text, key) {
      const state = this[kState], previous = state.previousKey;
      key ||= {};
      state.previousKey = key;
      if (key.name !== "enter") state.returnAt = 0;
      if (isDumb()) {
        this._ttyWriteDumb(text, key);
        return;
      }
      const { name, ctrl, meta, shift } = key;
      if (!(meta && name === "y")) state.isYanking = false;
      const isVertical = (name === "up" || name === "down") && !ctrl && !meta && !shift;
      if (!isVertical) state.column = undefined;
      if (isVertical) {
        if (!this.line.includes("\n")) state.search ??= this.line.slice(0, this.cursor);
      } else if (state.search !== null) {
        state.search = null;
        if (this.historyIndex === this.history.length) this.historyIndex = -1;
      }
      if (key.sequence === "\x1f") this._undo();
      else if (key.sequence === "\x1e") this._redo();
      else if (name === "escape") return;
      else if (ctrl && shift) act(this, both, name);
      else if (ctrl) act(this, controlled, name);
      else if (meta) act(this, escaped, name);
      else if (name === "return" || name === "enter") this._enter(name);
      else if (name === "tab" && typeof this.completer === "function" && this.isCompletionEnabled) this._tabComplete(previous?.name === "tab");
      else if (!act(this, plain, name)) this._typed(text);
    }
  };
  for (const name of Reflect.ownKeys(methods.prototype)) {
    if (name === "constructor") continue;
    const property = Object.getOwnPropertyDescriptor(methods.prototype, name);
    defineProperty(Interface.prototype, name, property);
  }

  const act = (lines, keys, name) => {
    const action = keys[name];
    action?.(lines);
    return action !== undefined;
  };
  const toLeft = (it) => { it._wordLeft(); }, toRight = (it) => { it._wordRight(); };
  const eraseWordLeft = (it) => { it._deleteWordLeft(); }, eraseWordRight = (it) => { it._deleteWordRight(); };
  const toStart = (it) => { it._moveCursor(-Infinity); }, toEnd = (it) => { it._moveCursor(Infinity); };
  const back = (it) => { if (it.cursor > 0) it._moveCursor(-it._leftOf()); };
  const forward = (it) => { if (it.cursor < it.line.length) it._moveCursor(it._rightOf()); };
  const eraseLeft = (it) => { it._deleteLeft(); }, eraseRight = (it) => { it._deleteRight(); };
  const older = (it) => { it._historyPrev(); }, newer = (it) => { it._historyNext(); };
  const both = {
    __proto__: null,
    backspace: (it) => { it._deleteLineLeft(); },
    delete: (it) => { it._deleteLineRight(); },
  };
  const controlled = {
    __proto__: null,
    c: (it) => { it._interrupted(); },
    d: (it) => {
      if (it.line.length === 0) it.close();
      else it._deleteRight();
    },
    l: (it) => {
      cursorTo(it.output, 0, 0);
      clearScreenDown(it.output);
      it._refreshLine();
    },
    u: both.backspace, k: both.delete, a: toStart, e: toEnd, b: back, f: forward, h: eraseLeft,
    n: newer, p: older, y: (it) => { it._yank(); }, z: (it) => { it._suspend(); },
    w: eraseWordLeft, backspace: eraseWordLeft, delete: eraseWordRight, left: toLeft, right: toRight,
  };
  const escaped = {
    __proto__: null,
    b: toLeft, f: toRight, d: eraseWordRight, delete: eraseWordRight, backspace: eraseWordLeft,
    y: (it) => { it._yankPop(); },
  };
  const plain = {
    __proto__: null,
    backspace: eraseLeft, delete: eraseRight, left: back, right: forward, home: toStart, end: toEnd,
    up: (it) => { if (!it._lineMove(-1)) it._historyPrev(); },
    down: (it) => { if (!it._lineMove(1)) it._historyNext(); },
  };

  // What programs look at though it is Node's own.
  for (const [name, key] of [["_prompt", "prompt"], ["_oldPrompt", "oldPrompt"], ["_questionCallback", "onAnswer"], ["_previousKey", "previousKey"], ["_sawKeyPress", "sawKeyPress"], ["_sawReturnAt", "returnAt"], ["_line_buffer", "buffered"], ["_decoder", "decoder"]]) {
    defineProperty(Interface.prototype, name, {
      get() { return this[kState]?.[key]; },
      set(value) { this[kState][key] = value; },
      configurable: true,
    });
  }

  return { Interface };
})
