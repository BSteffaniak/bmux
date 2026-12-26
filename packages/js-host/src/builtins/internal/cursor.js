// What moves the cursor of a terminal and clears parts of it, for `tty` and `readline`.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidValue, wantFunction } = require("internal/errors");
  const { isNaN } = Number;
  const nothing = (callback) => {
    if (typeof callback === "function") process.nextTick(callback, null);
    return true;
  };

  function cursorTo(stream, x, y, callback) {
    if (callback !== undefined) wantFunction(callback, "callback");
    if (typeof y === "function") [y, callback] = [undefined, y];
    if (isNaN(x)) throw invalidValue("x", x);
    if (isNaN(y)) throw invalidValue("y", y);
    if (stream == null || (typeof x !== "number" && typeof y !== "number")) return nothing(callback);
    if (typeof x !== "number") throw fail(TypeError, "ERR_INVALID_CURSOR_POS", "Cannot set cursor row without setting its column");
    return stream.write(typeof y === "number" ? `\x1b[${y + 1};${x + 1}H` : `\x1b[${x + 1}G`, callback);
  }
  function moveCursor(stream, dx, dy, callback) {
    if (callback !== undefined) wantFunction(callback, "callback");
    if (stream == null || !(dx || dy)) return nothing(callback);
    let text = "";
    if (dx < 0) text += `\x1b[${-dx}D`;
    else if (dx > 0) text += `\x1b[${dx}C`;
    if (dy < 0) text += `\x1b[${-dy}A`;
    else if (dy > 0) text += `\x1b[${dy}B`;
    return stream.write(text, callback);
  }
  function clearLine(stream, direction, callback) {
    if (callback !== undefined) wantFunction(callback, "callback");
    if (stream == null) return nothing(callback);
    return stream.write(direction < 0 ? "\x1b[1K" : direction > 0 ? "\x1b[0K" : "\x1b[2K", callback);
  }
  function clearScreenDown(stream, callback) {
    if (callback !== undefined) wantFunction(callback, "callback");
    return stream == null ? nothing(callback) : stream.write("\x1b[0J", callback);
  }
  return { clearLine, clearScreenDown, cursorTo, moveCursor };
})
