// Node's `querystring`, from its documentation.
(function (natives, require) {
  "use strict";
  const { fail } = require("internal/errors");

  // The bytes of a text with escapes, where wrong ones stand for themselves.
  function bytesOf(text, decodeSpaces) {
    text = `${text}`;
    const bytes = new Uint8Array(text.length);
    let length = 0;
    for (let i = 0; i < text.length; i++) {
      const c = text[i];
      if (c === "%" && /^[\da-f]{2}$/i.test(text.slice(i + 1, i + 3))) {
        bytes[length++] = parseInt(text.slice(i + 1, i + 3), 16);
        i += 2;
      } else bytes[length++] = decodeSpaces && c === "+" ? 32 : text.charCodeAt(i);
    }
    return bytes.subarray(0, length);
  }
  function unescapeBuffer(text, decodeSpaces) {
    const { buffer, byteLength } = bytesOf(text, decodeSpaces);
    return require("buffer").Buffer.from(buffer, 0, byteLength);
  }
  function unescape(text, decodeSpaces) {
    try {
      return decodeURIComponent(text);
    } catch {
      return new TextDecoder("utf-8", { ignoreBOM: true }).decode(bytesOf(text, decodeSpaces));
    }
  }

  function escape(value) {
    if (typeof value !== "string") value = typeof value === "object" ? String(value) : `${value}`;
    if (!value.isWellFormed()) throw fail(URIError, "ERR_INVALID_URI", "URI malformed");
    return encodeURIComponent(value);
  }

  // What a value is as text; anything but these is empty.
  const plain = (value) => {
    if (typeof value === "string") return value;
    if (typeof value === "number") return Number.isFinite(value) ? `${value}` : "";
    return typeof value === "bigint" || typeof value === "boolean" ? `${value}` : "";
  };

  function stringify(object, separator, equals, options) {
    separator ||= "&";
    equals ||= "=";
    const encode = typeof options?.encodeURIComponent === "function" ? options.encodeURIComponent : querystring.escape;
    if (object === null || typeof object !== "object") return "";
    const text = (value) => encode(plain(value));
    return Object.keys(object).map((key) => {
      const start = text(key) + equals;
      const value = object[key];
      return Array.isArray(value) ? value.map((one) => start + text(one)).join(separator) : start + text(value);
    }).filter((part) => part !== "").join(separator);
  }

  function parse(text, separator, equals, options) {
    const all = { __proto__: null };
    if (typeof text !== "string" || text === "") return all;
    separator = separator ? `${separator}` : "&";
    equals = equals ? `${equals}` : "=";
    const decode = typeof options?.decodeURIComponent === "function" ? options.decodeURIComponent : querystring.unescape;
    const read = (part) => {
      part = part.replaceAll("+", decode === unescape ? " " : "%20");
      if (decode === unescape && !/%[\da-f]{2}/i.test(part)) return part;
      try {
        return decode(part);
      } catch {
        return unescape(part, true);
      }
    };
    let parts = text.split(separator);
    const most = typeof options?.maxKeys === "number" ? options.maxKeys : 1000;
    if (most > 0) parts = parts.slice(0, most);
    for (const part of parts) {
      if (part === "") continue;
      const at = part.indexOf(equals);
      const key = read(at < 0 ? part : part.slice(0, at));
      const value = at < 0 ? "" : read(part.slice(at + equals.length));
      if (!(key in all)) all[key] = value;
      else if (Array.isArray(all[key])) all[key].push(value);
      else all[key] = [all[key], value];
    }
    return all;
  }

  const querystring = { unescapeBuffer, unescape, escape, stringify, encode: stringify, parse, decode: parse };
  return querystring;
})
