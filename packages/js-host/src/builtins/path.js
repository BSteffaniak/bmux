// Node's `path`: `posix` and `win32`.
(function (natives, require, process) {
  "use strict";
  const { wantString, wantObject } = require("internal/errors");

  // `segments` without `.`, and `..` taken out with what it follows. Those that lead above the
  // start stay, unless that is a root.
  function reduce(segments, rooted) {
    const out = [];
    for (const segment of segments) {
      if (segment === "" || segment === ".") continue;
      if (segment !== "..") out.push(segment);
      else if (out.length > 0 && out[out.length - 1] !== "..") out.pop();
      else if (!rooted) out.push(segment);
    }
    return out;
  }

  // The last name in `path`, whose names start at `start`.
  function lastName(path, start, isSeparator) {
    let end = path.length;
    while (end > start && isSeparator(path[end - 1])) end--;
    let begin = end;
    while (begin > start && !isSeparator(path[begin - 1])) begin--;
    return [begin, end];
  }

  function extension(name) {
    const dot = name.lastIndexOf(".");
    return dot <= 0 || name === ".." ? "" : name.slice(dot);
  }

  function basename(path, suffix, start, isSeparator) {
    if (suffix !== undefined) wantString(suffix, "suffix");
    wantString(path, "path");
    const [begin, end] = lastName(path, start(path), isSeparator);
    const name = path.slice(begin, end);
    if (!suffix || suffix.length > path.length) return name;
    if (suffix === path) return "";
    if (!name.endsWith(suffix)) return name.length < suffix.length && suffix.endsWith(name) ? path.slice(begin) : name;
    return name === suffix ? name : name.slice(0, -suffix.length);
  }

  const format = (separator) => function format(pathObject) {
    wantObject(pathObject, "pathObject");
    const { ext } = pathObject;
    const directory = pathObject.dir || pathObject.root;
    const base = pathObject.base || `${pathObject.name || ""}${ext ? `${ext[0] === "." ? "" : "."}${ext}` : ""}`;
    if (!directory) return base;
    return directory === pathObject.root ? `${directory}${base}` : `${directory}${separator}${base}`;
  };

  // ---------- posix ----------
  const isSlash = (character) => character === "/";
  const atStart = () => 0;
  const posix = {
    resolve(...paths) {
      let resolved = "";
      for (let i = paths.length - 1; i >= 0 && resolved[0] !== "/"; i--) {
        wantString(paths[i], `paths[${i}]`);
        if (paths[i] !== "") resolved = `${paths[i]}/${resolved}`;
      }
      if (resolved[0] !== "/") resolved = `${process.cwd()}/${resolved}`;
      return `/${reduce(resolved.split("/"), true).join("/")}`;
    },
    normalize(path) {
      wantString(path, "path");
      if (path === "") return ".";
      const rooted = path[0] === "/";
      let normal = reduce(path.split("/"), rooted).join("/");
      if (normal === "") {
        if (rooted) return "/";
        return path.endsWith("/") ? "./" : ".";
      }
      if (path.endsWith("/")) normal += "/";
      return rooted ? `/${normal}` : normal;
    },
    isAbsolute(path) {
      wantString(path, "path");
      return path[0] === "/";
    },
    join(...paths) {
      for (const path of paths) wantString(path, "path");
      const joined = paths.filter((path) => path !== "").join("/");
      return joined === "" ? "." : posix.normalize(joined);
    },
    relative(from, to) {
      wantString(from, "from");
      wantString(to, "to");
      if (from === to) return "";
      from = posix.resolve(from);
      to = posix.resolve(to);
      return between(from.slice(1), to.slice(1), "/", (name) => name);
    },
    toNamespacedPath(path) { return path; },
    dirname(path) {
      wantString(path, "path");
      if (path === "") return ".";
      const [begin] = lastName(path, 1, isSlash);
      let end = begin;
      if (end > 1) end--;
      if (begin <= 1) return path[0] === "/" ? "/" : ".";
      return path.slice(0, end) === "/" && path[0] === "/" && path[1] === "/" ? "//" : path.slice(0, end);
    },
    basename(path, suffix) { return basename(path, suffix, atStart, isSlash); },
    extname(path) {
      wantString(path, "path");
      return extension(path.slice(...lastName(path, 0, isSlash)));
    },
    format: format("/"),
    parse(path) {
      wantString(path, "path");
      const root = path[0] === "/" ? "/" : "";
      const [begin, end] = lastName(path, root.length, isSlash);
      const base = path.slice(begin, end);
      const ext = extension(base);
      const dir = begin > root.length ? path.slice(0, begin - 1) : root;
      return { root, dir, base, ext, name: ext === "" ? base : base.slice(0, -ext.length) };
    },
    sep: "/",
    delimiter: ":",
    win32: null,
    posix: null,
  };

  // The way from one resolved path to another, without their roots.
  function between(from, to, separator, same) {
    const source = from === "" ? [] : from.split(separator);
    const target = to === "" ? [] : to.split(separator);
    let common = 0;
    while (common < source.length && common < target.length && same(source[common]) === same(target[common])) common++;
    return [...source.slice(common).fill(".."), ...target.slice(common)].join(separator);
  }

  // ---------- win32 ----------
  const isEither = (character) => character === "/" || character === "\\";
  const isLetter = (character) => /^[A-Za-z]$/.test(character ?? "");

  // What `path` starts with: the drive (`C:`) or share (`\\server\share`) it names, whether it is
  // absolute, and where the names start.
  function rootOf(path) {
    if (isEither(path[0])) {
      if (!isEither(path[1])) return { device: "", absolute: true, end: 1 };
      let at = 2;
      const word = () => {
        const start = at;
        while (at < path.length && !isEither(path[at])) at++;
        return path.slice(start, at);
      };
      const skip = () => {
        const start = at;
        while (at < path.length && isEither(path[at])) at++;
        return at > start;
      };
      const server = word();
      if (server === "" || !skip() || at === path.length) return { device: "", absolute: true, end: 1 };
      word();
      const shareEnd = at;
      if (server === "." || server === "?") return { device: `\\\\${server}`, absolute: true, end: 4, shareEnd };
      const share = path.slice(0, at).split(/[\\/]+/)[2];
      return { device: `\\\\${server}\\${share}`, absolute: true, end: at, shareEnd, share: true };
    }
    if (isLetter(path[0]) && path[1] === ":") {
      const absolute = isEither(path[2]);
      return { device: path.slice(0, 2), absolute, end: absolute ? 3 : 2 };
    }
    return { device: "", absolute: false, end: 0 };
  }

  const isReserved = (path) => path.includes(":") && RESERVED.includes(path.slice(0, path.indexOf(":")).toUpperCase());

  const win32 = {
    resolve(...paths) {
      let device = "";
      let tail = "";
      let absolute = false;
      for (let i = paths.length - 1; i >= -1; i--) {
        let path;
        if (i >= 0) {
          path = paths[i];
          wantString(path, `paths[${i}]`);
          if (path === "") continue;
        } else if (device === "") {
          path = process.cwd();
        } else {
          // Each drive has a working directory of its own.
          path = process.env[`=${device}`] || process.cwd();
          if (path.slice(0, 2).toLowerCase() !== device.toLowerCase() && path[2] === "\\") path = `${device}\\`;
        }
        const root = rootOf(path);
        if (root.device !== "") {
          if (device === "") device = root.device;
          else if (root.device.toLowerCase() !== device.toLowerCase()) continue;
        }
        if (absolute) {
          if (device !== "") break;
          continue;
        }
        tail = `${path.slice(root.end)}\\${tail}`;
        absolute = root.absolute;
        if (absolute && device !== "") break;
      }
      tail = reduce(tail.split(/[\\/]/), absolute).join("\\");
      return absolute ? `${device}\\${tail}` : `${device}${tail}` || ".";
    },
    normalize(path) {
      wantString(path, "path");
      if (path === "") return ".";
      const colon = path.indexOf(":");
      if (isReserved(path)) {
        const tail = reduce(path.slice(colon + 1).split(/[\\/]/), false).join("\\") || ".";
        return `.\\${path.slice(0, colon + 1)}${tail}${isEither(path[path.length - 1]) ? "\\" : ""}`;
      }
      const { device, absolute, end, share } = rootOf(path);
      if (path.length === 1) return path === "/" ? "\\" : path;
      if (share && end === path.length) return `${device}\\`;
      let tail = reduce(path.slice(end).split(/[\\/]/), absolute).join("\\");
      if (tail === "" && !absolute) tail = ".";
      if (tail !== "" && isEither(path[path.length - 1])) tail += "\\";
      if (!absolute && device === "" && path.includes(":")) {
        // What `..` leaves must not become a drive.
        if (isLetter(tail[0]) && tail[1] === ":") return `.\\${tail}`;
        for (let colon = path.indexOf(":"); colon !== -1; colon = path.indexOf(":", colon + 1)) {
          if (colon === path.length - 1 || isEither(path[colon + 1])) return `.\\${tail}`;
        }
      }
      return `${device}${absolute ? "\\" : ""}${tail}`;
    },
    isAbsolute(path) {
      wantString(path, "path");
      return isEither(path[0]) || (isLetter(path[0]) && path[1] === ":" && isEither(path[2]));
    },
    join(...paths) {
      for (const path of paths) wantString(path, "path");
      const parts = paths.filter((path) => path !== "");
      if (parts.length === 0) return ".";
      let joined = parts.join("\\");
      // Two separators at the start mean a share only if the first path has them, and more.
      let slashes = 0;
      const first = parts[0];
      let replace = true;
      if (isEither(first[0])) {
        slashes++;
        if (first.length > 1 && isEither(first[1])) {
          slashes++;
          if (first.length > 2) {
            if (isEither(first[2])) slashes++;
            else replace = false;
          }
        }
      }
      if (replace) {
        while (slashes < joined.length && isEither(joined[slashes])) slashes++;
        if (slashes >= 2) joined = `\\${joined.slice(slashes)}`;
      }
      // Names of devices stay as they are.
      if (joined.split("\\").some(isReserved)) return joined.replaceAll("/", "\\");
      return win32.normalize(joined);
    },
    relative(from, to) {
      wantString(from, "from");
      wantString(to, "to");
      if (from === to) return "";
      const source = win32.resolve(from);
      const target = win32.resolve(to);
      const lower = (name) => name.toLowerCase();
      if (source === target || lower(source) === lower(target)) return "";
      const trim = (path) => path.replace(/^\\+|\\+$/g, "");
      const a = trim(source).split("\\");
      const b = trim(target).split("\\");
      if (lower(a[0]) !== lower(b[0]) && a[0] !== "" && b[0] !== "") return target;
      return between(trim(source), trim(target), "\\", lower);
    },
    toNamespacedPath(path) {
      if (typeof path !== "string" || path === "") return path;
      const full = win32.resolve(path);
      if (full.length <= 2) return path;
      if (full.startsWith("\\\\")) {
        if (full[2] !== "?" && full[2] !== ".") return `\\\\?\\UNC\\${full.slice(2)}`;
      } else if (isLetter(full[0]) && full[1] === ":" && full[2] === "\\") return `\\\\?\\${full}`;
      return full;
    },
    dirname(path) {
      wantString(path, "path");
      if (path === "") return ".";
      if (path.length === 1) return isEither(path) ? path : ".";
      const root = rootOf(path);
      if (root.shareEnd === path.length) return path;
      const start = root.shareEnd === undefined ? root.end : root.shareEnd + 1;
      const [begin] = lastName(path, start, isEither);
      if (begin <= start) return start === 0 ? "." : path.slice(0, start);
      return path.slice(0, begin - 1);
    },
    basename(path, suffix) {
      return basename(path, suffix, (path) => (isLetter(path[0]) && path[1] === ":" ? 2 : 0), isEither);
    },
    extname(path) {
      wantString(path, "path");
      const start = isLetter(path[0]) && path[1] === ":" ? 2 : 0;
      return extension(path.slice(...lastName(path, start, isEither)));
    },
    format: format("\\"),
    parse(path) {
      wantString(path, "path");
      if (path === "") return { root: "", dir: "", base: "", ext: "", name: "" };
      const found = rootOf(path);
      const end = Math.min(found.shareEnd === undefined ? found.end : found.shareEnd + 1, path.length);
      const root = path.slice(0, end);
      const [begin, last] = lastName(path, end, isEither);
      const base = path.slice(begin, last);
      const ext = extension(base);
      const dir = begin > end ? path.slice(0, begin - 1) : root;
      return { root, dir, base, ext, name: ext === "" ? base : base.slice(0, -ext.length) };
    },
    sep: "\\",
    delimiter: ";",
    win32: null,
    posix: null,
  };
  const RESERVED = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "COM\xb9", "COM\xb2", "COM\xb3", "LPT\xb9", "LPT\xb2", "LPT\xb3",
  ];

  posix.matchesGlob = function matchesGlob(path, pattern) { return require("internal/glob").matchesGlob(path, pattern, false); };
  win32.matchesGlob = function matchesGlob(path, pattern) { return require("internal/glob").matchesGlob(path, pattern, true); };
  posix.win32 = win32.win32 = win32;
  posix.posix = win32.posix = posix;
  posix._makeLong = posix.toNamespacedPath;
  win32._makeLong = win32.toNamespacedPath;
  return process.platform === "win32" ? win32 : posix;
})
