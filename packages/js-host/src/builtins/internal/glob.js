// Patterns of names, for `glob`, `watch` and `path.matchesGlob`.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, wantBoolean, wantFunction, wantObject } = require("internal/errors");
  const windows = process.platform === "win32";
  // There, letters in patterns with something special in them stand for both cases.
  const anyCase = windows || process.platform === "darwin";

  // ---------- One name ----------

  const CLASSES = {
    alnum: "\\p{L}\\p{Nl}\\p{Nd}", alpha: "\\p{L}\\p{Nl}", ascii: "\\x00-\\x7f", blank: "\\p{Zs}\\t", cntrl: "\\p{Cc}", digit: "\\p{Nd}", lower: "\\p{Ll}",
    print: "\\p{L}\\p{M}\\p{N}\\p{P}\\p{S}\\p{Zs}", punct: "\\p{P}", space: "\\p{Z}\\t\\r\\n\\v\\f", upper: "\\p{Lu}", word: "\\p{L}\\p{Nl}\\p{Nd}\\p{Pc}", xdigit: "A-Fa-f0-9",
  };
  const literally = (text) => text.replace(/[\\^$.*+?()[\]{}|\/]/g, "\\$&");
  const inClass = (text) => text.replace(/[\\^\]\/[-]/g, "\\$&");

  // The end of a class that starts at `at`, and its expression; `undefined` if it is none.
  function classAt(text, at) {
    let i = at + 1, out = "";
    const not = text[i] === "!" || text[i] === "^";
    if (not) i++;
    for (let first = true; i < text.length; first = false) {
      const c = text[i];
      if (c === "]" && !first) return { end: i + 1, source: out === "" ? "(?!)" : `[${not ? "^" : ""}${out}${not ? "/" : ""}]` };
      const named = c === "[" && /^\[:(\w+):\]/.exec(text.slice(i));
      if (named && CLASSES[named[1]]) {
        out += CLASSES[named[1]];
        i += named[0].length;
        continue;
      }
      if (text[i + 1] === "-" && text[i + 2] !== undefined && text[i + 2] !== "]") {
        // A range the wrong way round holds nothing.
        if (c <= text[i + 2]) out += `${inClass(c)}-${inClass(text[i + 2])}`;
        i += 3;
        continue;
      }
      out += inClass(c);
      i++;
    }
    return undefined;
  }
  // The parts between `|` in the brackets that open at `at`, and where they end.
  function choicesAt(text, at) {
    const choices = [];
    let depth = 0, from = at + 1;
    for (let i = at; i < text.length; i++) {
      const c = text[i];
      if (c === "[") {
        const found = classAt(text, i);
        if (found) i = found.end - 1;
      } else if (c === "(") {
        depth++;
      } else if (c === "|" && depth === 1) {
        choices.push(text.slice(from, i));
        from = i + 1;
      } else if (c === ")" && --depth === 0) {
        choices.push(text.slice(from, i));
        return { choices, end: i + 1 };
      }
    }
    return undefined;
  }
  // The expression for `text`, which `rest` follows. `starts` is where a name starts: only a
  // point in the pattern stands for one there.
  function sourceOf(text, rest, starts) {
    const parts = [];
    let special = false;
    for (let i = 0; i < text.length;) {
      const c = text[i];
      const first = starts && i === 0;
      const guard = first ? "(?!\\.)" : "";
      if ("?*+@!".includes(c) && text[i + 1] === "(") {
        const found = choicesAt(text, i + 1);
        if (found) {
          parts.push({ kind: c, choices: found.choices, first });
          special = true;
          i = found.end;
          continue;
        }
      }
      if (c === "*") {
        while (text[i + 1] === "*") i++;
        // It is at least one letter where it is the whole name.
        parts.push(`${guard}${text.replaceAll("*", "") === "" && rest === "" && starts ? "[^/]+?" : "[^/]*?"}`);
        special = true;
      } else if (c === "?") {
        parts.push(`${guard}[^/]`);
        special = true;
      } else {
        const found = c === "[" ? classAt(text, i) : undefined;
        if (found) {
          parts.push(guard + found.source);
          special = true;
          i = found.end;
          continue;
        }
        parts.push(literally(c));
      }
      i++;
    }
    let source = "";
    for (const part of parts.reverse()) {
      if (typeof part === "string") {
        source = part + source;
        continue;
      }
      const choices = part.choices.map((choice) => sourceOf(choice, "x", part.first).source).join("|");
      if (part.kind === "!") source = `${part.first ? "(?!\\.)" : ""}(?:(?!(?:${choices})${source}${rest}$)[^/]*?)${source}`;
      else source = `(?:${choices})${part.kind === "@" ? "" : part.kind}${source}`;
    }
    return { source, special };
  }

  const ANY = Symbol("**");
  // What a part of a pattern stands for: `ANY`, a name, or an expression.
  function toPart(text) {
    if (text === "**") return ANY;
    const { source, special } = sourceOf(text, "", true);
    if (!special) return text;
    return new RegExp(`^(?:${source})$`, anyCase ? "iu" : "u");
  }

  // ---------- Braces ----------

  const MOST = 100000;
  // The end of the braces that open at `at`, and the parts between the commas in them.
  function braceAt(text, at) {
    const parts = [];
    let depth = 0, from = at + 1;
    for (let i = at; i < text.length; i++) {
      const c = text[i];
      if (c === "{") depth++;
      else if (c === "," && depth === 1) {
        parts.push(text.slice(from, i));
        from = i + 1;
      } else if (c === "}" && --depth === 0) {
        parts.push(text.slice(from, i));
        return { parts, end: i + 1 };
      }
    }
    return undefined;
  }
  function rangeOf(text) {
    const found = /^(-?\d+|[a-zA-Z])\.\.(-?\d+|[a-zA-Z])(?:\.\.(-?\d+))?$/.exec(text);
    if (!found) return undefined;
    const numbers = !/[a-z]/i.test(found[1] + found[2]);
    if (!numbers && (/\d/.test(found[1]) || /\d/.test(found[2]))) return undefined;
    const [from, to] = [found[1], found[2]].map((end) => (numbers ? +end : end.charCodeAt(0)));
    const by = Math.max(Math.abs(+(found[3] ?? 1)), 1), padded = [found[1], found[2]].some((end) => /^-?0\d/.test(end));
    const width = padded ? Math.max(found[1].length, found[2].length) : 0;
    const all = [];
    for (let i = from; (from <= to ? i <= to : i >= to) && all.length < MOST; i += from <= to ? by : -by) {
      all.push(numbers ? (i < 0 ? `-${String(-i).padStart(width - 1, "0")}` : String(i).padStart(width, "0")) : String.fromCharCode(i));
    }
    return all;
  }
  function withoutBraces(text) {
    for (let at = text.indexOf("{"); at >= 0; at = text.indexOf("{", at + 1)) {
      const found = braceAt(text, at);
      if (!found) continue;
      const inner = found.parts.length > 1 ? found.parts.flatMap(withoutBraces) : rangeOf(found.parts[0]);
      if (inner === undefined) continue;
      const start = text.slice(0, at), all = [];
      for (const end of withoutBraces(text.slice(found.end))) {
        for (const part of inner) if (all.length < MOST) all.push(start + part + end);
      }
      return all;
    }
    return [text];
  }

  // ---------- Paths ----------

  // The patterns that `text` stands for: each a root, parts, and whether only directories count.
  function toPatterns(text) {
    // Node takes `\` for `/` in patterns on all systems.
    return withoutBraces(text.replaceAll("\\", "/")).map((one) => {
      const [root] = (windows ? /^(?:[a-z]:)?\/*/i : /^\/*/).exec(one);
      const names = one.slice(root.length).split("/");
      const directory = names.length > 1 && (names.at(-1) === "" || names.at(-1) === ".");
      const parts = [];
      for (const name of names) {
        if (name === "" || name === ".") continue;
        const last = parts.at(-1);
        if (name === ".." && typeof last === "string" && last !== "..") parts.pop();
        else if (name !== "**" || last !== ANY) parts.push(toPart(name));
      }
      return { root: root === "" ? "" : root.replace(/\/+$/, "/"), parts, directory, text: one };
    });
  }
  const isName = (part, name) => (part === ANY ? !name.startsWith(".") : typeof part === "string" ? part === name : part.test(name));

  function matchesParts(parts, names, at, from) {
    for (; at < parts.length; at++, from++) {
      if (parts[at] !== ANY) {
        if (from >= names.length || !isName(parts[at], names[from])) return false;
        continue;
      }
      if (at + 1 === parts.length) return from < names.length && names.slice(from).every((name) => isName(ANY, name));
      for (let i = from; i <= names.length; i++) {
        if (matchesParts(parts, names, at + 1, i)) return true;
        if (i < names.length && !isName(ANY, names[i])) return false;
      }
      return false;
    }
    return from === names.length;
  }
  // Whether `path`, with `separator` between its names, is what one of the patterns stands for.
  function matcher(patterns, onWindows = windows) {
    patterns = patterns.flatMap(toPatterns);
    return (path) => {
      if (onWindows) path = path.replaceAll("\\", "/");
      const relative = path.startsWith("./");
      const all = [], isWhole = path.startsWith("/");
      for (const name of path.split("/")) {
        if (name === ".." && all.length > 0 && all.at(-1) !== "..") all.pop();
        else if (name !== "" && (name !== "." || !relative)) all.push(name);
      }
      return patterns.some(({ root, parts, text }) => {
        if (path === text) return true;
        if (!path.startsWith(root) || text.startsWith("./") !== relative) return false;
        // (`**` stands for the root, too.)
        if (root === "" && isWhole) return parts[0] === ANY && matchesParts(parts, ["", ...all], 0, 0);
        return matchesParts(parts, root.length > 1 ? all.slice(1) : all, 0, 0);
      });
    };
  }

  // ---------- Walking ----------

  // Each once: many ways lead to the same.
  function add(states, pattern, at) {
    if (!states.some((state) => state[0] === pattern && state[1] === at)) states.push([pattern, at]);
  }

  // Finds what patterns stand for, directory by directory: `next()` gives the steps for one,
  // which return what they found.
  class Walk {
    #options;
    #core;
    #waiting = new Map();
    #seen = new Set();

    constructor(patterns, options) {
      this.#core = require("internal/files");
      this.#options = toOptions(options);
      patterns = toList(patterns);
      for (const { root, parts, directory } of patterns.flatMap(toPatterns)) {
        // Neither the directory itself nor one above it is found.
        if (root === "" && parts.every((part) => part === "..")) continue;
        this.#wait(root, [], { parts, directory }, 0);
      }
    }
    get isOver() { return this.#waiting.size === 0; }

    // `links` is where those in the path lead that `**` or another pattern followed.
    #wait(path, links, pattern, at) {
      let place = this.#waiting.get(path);
      if (!place) this.#waiting.set(path, place = { path, links, states: [] });
      add(place.states, pattern, at);
    }
    #whole(path) {
      const { cwd } = this.#options;
      if (cwd === undefined) return path || ".";
      return require("path").isAbsolute(path) ? path : require("path").join(cwd, path);
    }
    // What the host says about `path`, or nothing if that fails: only what is refused is told.
    *#ask(act, path, ...rest) {
      const found = yield [act, this.#whole(path), ...rest];
      return found < 0 ? undefined : found;
    }
    *#typeOf(path, itself) {
      const found = yield* this.#ask("stat", path, itself, false);
      return found === undefined ? undefined : this.#core.typeOfMode(found[1]);
    }
    #found(found, path, type) {
      if (this.#seen.has(path)) return;
      this.#seen.add(path);
      const { withFileTypes } = this.#options;
      const { basename, dirname, isAbsolute } = require("path");
      if (!withFileTypes) {
        found.push(path || ".");
        return;
      }
      const whole = this.#whole(path);
      found.push(new this.#core.Dirent(isAbsolute(path) || path !== "" ? basename(path) : basename(whole), type, path === "" ? "." : dirname(this.#options.cwd === undefined ? path : whole)));
    }
    #isExcluded(path, name, type) {
      const { exclude, withFileTypes } = this.#options;
      if (exclude === undefined) return false;
      if (!withFileTypes || exclude.takesPaths) return exclude(exclude.takesPaths ? path : name);
      return exclude(new this.#core.Dirent(name, type, require("path").dirname(this.#whole(path))));
    }

    *next() {
      const found = [];
      const [[, { path, links, states }]] = this.#waiting;
      this.#waiting.delete(path);
      const { UV_DIRENT_DIR, UV_DIRENT_LINK } = this.#core.constants;
      const { join } = require("path");
      const below = (name) => (path === "" ? name : join(path, name));
      const listed = [], named = new Map();
      // `**` stands for no directory too.
      for (let i = 0; i < states.length; i++) {
        const [pattern, at] = states[i];
        const { parts } = pattern;
        if (at === parts.length) {
          if (path !== "" || parts.length > 0) this.#found(found, path, UV_DIRENT_DIR);
        } else if (parts[at] === ANY) {
          listed.push(states[i]);
          add(states, pattern, at + 1);
        } else if (typeof parts[at] === "string") {
          if (!named.has(parts[at])) named.set(parts[at], []);
          named.get(parts[at]).push(states[i]);
        } else {
          listed.push(states[i]);
        }
      }
      // Names are looked up, so a directory that cannot be listed can be passed.
      for (const [name, those] of named) {
        const child = below(name);
        const type = yield* this.#typeOf(child, true);
        if (type === undefined || (name !== ".." && this.#isExcluded(child, name, type))) continue;
        // Links are followed that stand in the pattern, but not after something special.
        const goesOn = those.some(([{ parts }, at]) => at + 1 < parts.length && parts.slice(0, at).every((part) => typeof part === "string"));
        const isDirectory = type === UV_DIRENT_DIR || (type === UV_DIRENT_LINK && goesOn && (yield* this.#typeOf(child, false)) === UV_DIRENT_DIR);
        for (const [pattern, at] of those) {
          if (at + 1 < pattern.parts.length) {
            if (isDirectory) this.#wait(child, links, pattern, at + 1);
          } else if (!pattern.directory || type === UV_DIRENT_DIR) {
            this.#found(found, child, type);
          }
        }
      }
      if (listed.length === 0) return found;
      const list = (yield* this.#ask("list", path)) ?? [];
      for (let i = 0; i < list.length; i += 2) {
        const name = typeof list[i] === "string" ? list[i] : this.#core.named(list[i]);
        const type = list[i + 1];
        const those = listed.filter(([{ parts }, at]) => isName(parts[at], name));
        const child = below(name);
        if (those.length === 0 || this.#isExcluded(child, name, type)) continue;
        let isDirectory = type === UV_DIRENT_DIR, around = links;
        if (type === UV_DIRENT_LINK && this.#options.followSymlinks) {
          const there = yield* this.#ask("realPath", child);
          // One that leads to where it was before goes in a circle.
          isDirectory = there !== undefined && !links.includes(there) && (yield* this.#typeOf(child, false)) === UV_DIRENT_DIR;
          around = [...links, there];
        }
        for (const [pattern, at] of those) {
          const { parts, directory } = pattern;
          const isLast = at + 1 === parts.length;
          if (isLast && (!directory || type === UV_DIRENT_DIR)) this.#found(found, child, type);
          if (!isDirectory) continue;
          if (parts[at] === ANY) this.#wait(child, around, pattern, at);
          else if (!isLast) this.#wait(child, around, pattern, at + 1);
        }
      }
      return found;
    }
  }

  function toList(patterns) {
    if (!Array.isArray(patterns)) patterns = [wantText(patterns, "patterns")];
    else patterns.forEach((one, i) => { wantText(one, `patterns[${i}]`); });
    return patterns;
  }
  function wantText(value, name) {
    if (typeof value !== "string") throw invalidType(name, "string", value);
    return value;
  }
  function toOptions(options) {
    if (options === undefined) return {};
    if (options === null || typeof options !== "object") throw invalidType("options", "object", options);
    let { cwd, exclude, withFileTypes, followSymlinks } = options;
    if (cwd !== undefined) cwd = cwd?.href ? require("url").fileURLToPath(cwd) : wantText(cwd, "options.cwd");
    if (followSymlinks !== undefined) wantBoolean(followSymlinks, "options.followSymlinks");
    if (Array.isArray(exclude)) {
      exclude.forEach((one, i) => { wantText(one, `options.exclude[${i}]`); });
      const isMatch = matcher(exclude.flatMap((one) => (one.endsWith("/**") ? [one, one.slice(0, -3)] : [one])));
      exclude = (path) => isMatch(path);
      exclude.takesPaths = true;
    } else if (exclude !== undefined && typeof exclude !== "function") {
      throw invalidType("options.exclude", ["function", "string[]"], exclude);
    }
    return { cwd, exclude, withFileTypes: !!withFileTypes, followSymlinks };
  }

  // All that `patterns` stand for.
  function* glob(patterns, options) {
    const walk = new Walk(patterns, options);
    const all = [];
    while (!walk.isOver) all.push(...(yield* walk.next()));
    return all;
  }
  function matchesGlob(path, pattern, onWindows) {
    wantText(path, "path");
    wantText(pattern, "pattern");
    return matcher([pattern], onWindows)(path);
  }
  return { Walk, glob, matcher, matchesGlob };
})
