// The keys of a terminal: what each sends, as events of the stream they come from.
(function (natives, require) {
  "use strict";
  const { StringDecoder } = require("string_decoder");
  const ESCAPE = "\x1b";
  const isDigit = (c) => c >= "0" && c <= "9";

  // What follows the escape character, by the terminals that send it.
  const names = {
    __proto__: null,
    // xterm and others.
    OP: "f1", OQ: "f2", OR: "f3", OS: "f4", "[P": "f1", "[Q": "f2", "[R": "f3", "[S": "f4",
    "[A": "up", "[B": "down", "[C": "right", "[D": "left", "[E": "clear", "[F": "end", "[H": "home",
    OA: "up", OB: "down", OC: "right", OD: "left", OE: "clear", OF: "end", OH: "home",
    "[1~": "home", "[2~": "insert", "[3~": "delete", "[4~": "end", "[5~": "pageup", "[6~": "pagedown",
    "[11~": "f1", "[12~": "f2", "[13~": "f3", "[14~": "f4", "[15~": "f5", "[17~": "f6", "[18~": "f7",
    "[19~": "f8", "[20~": "f9", "[21~": "f10", "[23~": "f11", "[24~": "f12",
    "[200~": "paste-start", "[201~": "paste-end",
    // Cygwin and Linux.
    "[[A": "f1", "[[B": "f2", "[[C": "f3", "[[D": "f4", "[[E": "f5", "[[5~": "pageup", "[[6~": "pagedown",
    // rxvt.
    "[7~": "home", "[8~": "end", "[Z": "tab",
  };
  const shifted = { __proto__: null, "[a": "up", "[b": "down", "[c": "right", "[d": "left", "[e": "clear", "[2$": "insert", "[3$": "delete", "[5$": "pageup", "[6$": "pagedown", "[7$": "home", "[8$": "end", "[Z": "tab" };
  const controlled = { __proto__: null, Oa: "up", Ob: "down", Oc: "right", Od: "left", Oe: "clear", "[2^": "insert", "[3^": "delete", "[5^": "pageup", "[6^": "pagedown", "[7^": "home", "[8^": "end" };
  const plain = { __proto__: null, "\r": "return", "\n": "enter", "\t": "tab", "\b": "backspace", "\x7f": "backspace", " ": "space", [ESCAPE]: "escape", "": "escape" };

  // Takes one character after the other; each `yield` gives the key that is complete, as the
  // arguments of its event. An empty text is no character: nothing more came for a while.
  function* reader() {
    let done;
    for (;;) {
      let c = yield done;
      let sequence = c;
      let escaped = false;
      const key = { sequence, name: undefined, ctrl: false, meta: false, shift: false };
      if (c === ESCAPE) {
        escaped = true;
        sequence += c = yield;
        if (c === ESCAPE) sequence += c = yield;
      }
      if (escaped && (c === "O" || c === "[")) {
        let code = c, modifier = 0;
        sequence += c = yield;
        if (code === "O") {
          if (isDigit(c)) {
            modifier = c - 1;
            sequence += c = yield;
          }
          code += c;
        } else {
          if (c === "[") {
            code += c;
            sequence += c = yield;
          }
          // Up to three digits, then maybe a modifier.
          const start = sequence.length - c.length;
          for (let i = 0; i < 3 && isDigit(c); i++) sequence += c = yield;
          if (c === ";") {
            sequence += c = yield;
            if (isDigit(c)) sequence += yield;
          }
          const rest = sequence.slice(start);
          let match;
          if ((match = /^(?:(\d\d?)(?:;(\d))?([~^$])|(\d{3}~))$/.exec(rest))) {
            code += match[4] ?? match[1] + match[3];
            modifier = (match[2] || 1) - 1;
          } else if ((match = /^(?:\d;)?(\d)?([A-Za-z])$/.exec(rest))) {
            code += match[2];
            modifier = (match[1] || 1) - 1;
          } else {
            code += rest;
          }
        }
        key.name = names[code] ?? shifted[code] ?? controlled[code] ?? "undefined";
        key.ctrl = (modifier & 4) !== 0 || code in controlled;
        key.meta = (modifier & 10) !== 0;
        key.shift = (modifier & 1) !== 0 || code in shifted;
        key.code = code;
      } else if (c in plain) {
        key.name = plain[c];
        key.meta = escaped;
      } else if (!escaped && c <= "\x1a") {
        key.name = String.fromCharCode(c.charCodeAt(0) + 96);
        key.ctrl = true;
      } else if (/^[0-9A-Za-z]$/.test(c)) {
        key.name = c.toLowerCase();
        key.shift = c >= "A" && c <= "Z";
        key.meta = escaped;
      } else {
        key.meta = escaped;
      }
      key.sequence = sequence;
      done = [escaped ? undefined : sequence, key];
    }
  }

  const kEmits = Symbol("kEmits");

  // Has `stream` emit "keypress" for what comes, as soon as somebody listens. `lines`, if there
  // is one, reads lines from it.
  function emitKeypressEvents(stream, lines = {}) {
    if (stream[kEmits]) return;
    stream[kEmits] = true;
    const decoder = new StringDecoder("utf8");
    let keys, timer;
    const next = (c) => {
      const key = keys.next(c).value;
      if (key) stream.emit("keypress", ...key);
    };
    const begin = () => {
      keys = reader();
      keys.next();
      stream.on("data", onData);
    };
    function onData(data) {
      if (stream.listenerCount("keypress") === 0) {
        stream.removeListener("data", onData);
        stream.on("newListener", onListener);
        return;
      }
      const all = [...decoder.write(data)];
      if (all.length === 0) return;
      clearTimeout(timer);
      // What comes at once was pasted, or is one key.
      lines._sawKeyPress = all.length === 1;
      lines.isCompletionEnabled = false;
      try {
        for (let i = 0; i < all.length; i++) {
          if (i === all.length - 1) lines.isCompletionEnabled = true;
          next(all[i]);
        }
      } finally {
        lines.isCompletionEnabled = true;
      }
      // Either the key of that name, or the start of what another one sends.
      if (all.at(-1) === ESCAPE) timer = setTimeout(next, lines.escapeCodeTimeout ?? 500, "");
    }
    function onListener(name) {
      if (name !== "keypress") return;
      stream.removeListener("newListener", onListener);
      begin();
    }
    if (stream.listenerCount("keypress") > 0) begin();
    else stream.on("newListener", onListener);
  }

  return { emitKeypressEvents };
})
