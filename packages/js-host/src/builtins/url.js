// Node's `url`: the functions around the global `URL`, and the old parser, whose rules are those
// of its documentation and of what Node's own does.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, invalidValue, wantObject, wantString } = require("internal/errors");
  const querystring = require("querystring");

  const invalid = (input) => Object.assign(fail(TypeError, "ERR_INVALID_URL", "Invalid URL"), { input });

  // --- The old parser ---------------------------------------------------------------------------

  // Their text after the colon is code, not an address.
  const CODE = ["javascript", "javascript:"];
  const SLASHED = ["http", "https", "ftp", "gopher", "file", "ws", "wss"].flatMap((name) => [name, `${name}:`]);
  const PARTS = ["protocol", "slashes", "auth", "host", "port", "hostname", "hash", "search", "query", "pathname", "path", "href"];

  function Url() {
    for (const name of PARTS) this[name] = null;
  }

  const ESCAPED = /[\t\n\r "'<>\\^`{|}]/g;
  const escaped = (c) => `%${c.charCodeAt(0).toString(16).toUpperCase().padStart(2, "0")}`;

  function parse(url, parseQueryString, slashesDenoteHost) {
    if (url instanceof Url) return url;
    const parsed = new Url();
    parsed.parse(url, parseQueryString, slashesDenoteHost);
    return parsed;
  }

  Url.prototype.parse = function (url, parseQueryString, slashesDenoteHost) {
    wantString(url, "url");
    // Backslashes are slashes, but not in a query.
    let rest = url.replace(/^[\s\uFEFF]+|[\s\uFEFF]+$/g, "");
    const question = rest.search(/[?#]/);
    rest = question < 0 ? rest.replaceAll("\\", "/") : rest.slice(0, question).replaceAll("\\", "/") + rest.slice(question);

    if (!slashesDenoteHost && !rest.includes("#") && !rest.split("?", 1)[0].includes("@")) {
      // A path alone.
      const simple = /^(\/\/?(?!\/)[^?\s]*)(\?[^\s]*)?$/.exec(rest);
      if (simple) {
        this.path = this.href = rest;
        this.pathname = simple[1];
        if (simple[2]) {
          this.search = simple[2];
          this.query = parseQueryString ? querystring.parse(this.search.slice(1)) : this.search.slice(1);
        } else if (parseQueryString) {
          this.search = null;
          this.query = { __proto__: null };
        }
        return this;
      }
    }

    const scheme = /^[a-z0-9.+-]+:/i.exec(rest)?.[0];
    const protocol = scheme?.toLowerCase();
    if (scheme) {
      this.protocol = protocol;
      rest = rest.slice(scheme.length);
    }
    const code = CODE.includes(protocol);
    let slashes = false;
    if (slashesDenoteHost || scheme || /^\/\/[^@/]+@[^@/]+/.test(rest)) {
      slashes = rest.startsWith("//");
      if (slashes && !code) {
        rest = rest.slice(2);
        this.slashes = true;
      }
    }

    if (!code && (slashes || (scheme && !SLASHED.includes(scheme)))) rest = readHost(this, rest, url);
    if (!code) rest = rest.replace(ESCAPED, escaped);

    const hash = rest.indexOf("#");
    const query = rest.slice(0, hash < 0 ? undefined : hash).indexOf("?");
    if (hash >= 0) this.hash = rest.slice(hash);
    if (query >= 0) {
      this.search = rest.slice(query, hash < 0 ? undefined : hash);
      this.query = this.search.slice(1);
      if (parseQueryString) this.query = querystring.parse(this.query);
    } else if (parseQueryString) {
      this.search = null;
      this.query = { __proto__: null };
    }
    const end = query >= 0 ? query : hash;
    const path = end < 0 ? rest : rest.slice(0, end);
    if (path) this.pathname = path;
    if (SLASHED.includes(protocol) && this.hostname && !this.pathname) this.pathname = "/";
    if (this.pathname || this.search) this.path = (this.pathname || "") + (this.search || "");
    this.href = this.format();
    return this;
  };

  // Takes the host, and who goes there, off the start of `rest`.
  function readHost(url, rest, input) {
    let end = -1;
    let at = -1;
    let i = 0;
    // The last `@` before the path ends the name; what cannot be in a host ends that, if it is
    // after the `@`.
    for (; i < rest.length; i++) {
      const c = rest[i];
      if (c === "#" || c === "/" || c === "?") break;
      if (c === "\t" || c === "\n" || c === "\r") {
        // Left out, as in every URL.
        rest = rest.slice(0, i) + rest.slice(i + 1);
        i--;
      } else if (c === "@") {
        at = i;
        end = -1;
      } else if (end < 0 && " \"%';<>\\^`{|}".includes(c)) end = i;
    }
    if (end < 0) end = i;
    if (at >= 0) url.auth = decodeURIComponent(rest.slice(0, at));
    let host = rest.slice(at + 1, end);
    rest = rest.slice(end);
    const port = /:(\d*)$/.exec(host);
    if (port) {
      if (port[1]) url.port = port[1];
      host = host.slice(0, port.index);
    }
    const v6 = host.startsWith("[") && host.endsWith("]");
    if (host.length > 255) host = "";
    if (v6) {
      if (/[\0\t\n\r #%/<>?@\\^|]/.test(host.slice(1, -1))) throw invalid(input);
    } else if (host !== "") {
      // What follows another colon is part of the path.
      const colon = host.indexOf(":");
      if (colon >= 0) {
        rest = `/${host.slice(colon)}${rest}`;
        host = host.slice(0, colon);
      }
      if (/[^\0-\x7f]/.test(host)) host = require("punycode").toASCII(host.normalize("NFKC").toLowerCase());
      if (/[\0\t\n\r #%/:<>?@[\\\]^|]/.test(host)) throw invalid(input);
    }
    host = host.toLowerCase();
    url.hostname = host;
    url.host = host + (url.port ? `:${url.port}` : "");
    if (v6) {
      url.hostname = host.slice(1, -1);
      if (rest[0] !== "/") rest = `/${rest}`;
    }
    return rest;
  }

  Url.prototype.format = function () {
    const auth = this.auth ? `${encodeURIComponent(this.auth).replace(/%3A/gi, ":")}@` : "";
    let protocol = this.protocol || "";
    let pathname = this.pathname || "";
    let hash = this.hash || "";
    let host = "";
    let query = "";
    if (this.host) host = auth + this.host;
    else if (this.hostname) {
      host = auth + (this.hostname.includes(":") && !/^\[.*\]$/.test(this.hostname) ? `[${this.hostname}]` : this.hostname);
      if (this.port) host += `:${this.port}`;
    }
    if (this.query !== null && typeof this.query === "object") query = querystring.stringify(this.query);
    let search = this.search || (query && `?${query}`) || "";
    if (protocol && !protocol.endsWith(":")) protocol += ":";
    pathname = pathname.replace(/[#?]/g, escaped);
    if (this.slashes || SLASHED.includes(protocol)) {
      if (this.slashes || host) {
        if (pathname && pathname[0] !== "/") pathname = `/${pathname}`;
        host = `//${host}`;
      } else if (protocol.startsWith("file")) host = "//";
    }
    search = search.replaceAll("#", "%23");
    if (hash && hash[0] !== "#") hash = `#${hash}`;
    if (search && search[0] !== "?") search = `?${search}`;
    return protocol + host + pathname + search + hash;
  };

  Url.prototype.resolve = function (relative) {
    return this.resolveObject(parse(relative, false, true)).format();
  };

  Url.prototype.resolveObject = function (relative) {
    if (typeof relative === "string") relative = parse(relative, false, true);
    const result = Object.assign(new Url(), this);
    result.hash = relative.hash;
    const finish = () => {
      if (result.pathname !== null || result.search !== null) result.path = (result.pathname || "") + (result.search || "");
      result.href = result.format();
      return result;
    };
    if (relative.href === "") {
      result.href = result.format();
      return result;
    }

    // Another host, by the same protocol.
    if (relative.slashes && !relative.protocol) {
      for (const name of Object.keys(relative)) if (name !== "protocol") result[name] = relative[name];
      if (SLASHED.includes(result.protocol) && result.hostname && !result.pathname) result.path = result.pathname = "/";
      result.href = result.format();
      return result;
    }
    if (relative.protocol && relative.protocol !== result.protocol) {
      if (!SLASHED.includes(relative.protocol)) {
        Object.assign(result, relative);
        result.href = result.format();
        return result;
      }
      result.protocol = relative.protocol;
      if (!relative.host && !/^file:?$/.test(relative.protocol)) {
        // The first part of the path that is not empty is the host.
        const parts = (relative.pathname || "").split("/");
        while (parts.length > 0 && !(relative.host = parts.shift()));
        relative.host ||= "";
        relative.hostname ||= "";
        if (parts[0] !== "") parts.unshift("");
        if (parts.length < 2) parts.unshift("");
        result.pathname = parts.join("/");
      } else result.pathname = relative.pathname;
      result.search = relative.search;
      result.query = relative.query;
      result.host = relative.host || "";
      result.auth = relative.auth;
      result.hostname = relative.hostname || relative.host;
      result.port = relative.port;
      if (result.pathname || result.search) result.path = (result.pathname || "") + (result.search || "");
      result.slashes ||= relative.slashes;
      result.href = result.format();
      return result;
    }

    const base = result.pathname && result.pathname[0] === "/";
    const absolute = relative.host || (relative.pathname && relative.pathname[0] === "/");
    let endsAbsolute = absolute || base || (result.host && relative.pathname);
    const removeAll = endsAbsolute;
    let source = (result.pathname && result.pathname.split("/")) || [];
    const parts = (relative.pathname && relative.pathname.split("/")) || [];
    const opaque = result.protocol && !SLASHED.includes(result.protocol);
    const addHost = (list, host) => {
      if (list[0] === "") list[0] = host;
      else list.unshift(host);
    };
    // Without slashes, the host is the first part of the path.
    if (opaque) {
      result.hostname = "";
      result.port = null;
      if (result.host) addHost(source, result.host);
      result.host = "";
      if (relative.protocol) {
        relative.hostname = null;
        relative.port = null;
        result.auth = null;
        if (relative.host) addHost(parts, relative.host);
        relative.host = null;
      }
      endsAbsolute &&= parts[0] === "" || source[0] === "";
    }

    const splitAuth = () => {
      const both = result.host && result.host.indexOf("@") > 0 && result.host.split("@");
      if (both) {
        result.auth = both.shift();
        result.host = result.hostname = both.shift();
      }
    };
    if (absolute) {
      if (relative.host || relative.host === "") {
        if (result.host !== relative.host) result.auth = null;
        result.host = relative.host;
        result.port = relative.port;
      }
      if (relative.hostname || relative.hostname === "") {
        if (result.hostname !== relative.hostname) result.auth = null;
        result.hostname = relative.hostname;
      }
      result.search = relative.search;
      result.query = relative.query;
      source = parts;
    } else if (parts.length > 0) {
      source.pop();
      source = source.concat(parts);
      result.search = relative.search;
      result.query = relative.query;
    } else if (relative.search !== null && relative.search !== undefined) {
      if (opaque) {
        result.hostname = result.host = source.shift();
        splitAuth();
      }
      result.search = relative.search;
      result.query = relative.query;
      return finish();
    }
    if (source.length === 0) {
      result.pathname = null;
      result.path = result.search ? `/${result.search}` : null;
      result.href = result.format();
      return result;
    }

    const last = source[source.length - 1];
    const trailing = ((result.host || relative.host || source.length > 1) && (last === "." || last === "..")) || last === "";
    let up = 0;
    for (let i = source.length - 1; i >= 0; i--) {
      if (source[i] === ".") source.splice(i, 1);
      else if (source[i] === "..") {
        source.splice(i, 1);
        up++;
      } else if (up) {
        source.splice(i, 1);
        up--;
      }
    }
    if (!endsAbsolute && !removeAll) while (up--) source.unshift("..");
    if (endsAbsolute && source[0] !== "" && (!source[0] || source[0][0] !== "/")) source.unshift("");
    if (trailing && source.join("/").at(-1) !== "/") source.push("");
    const isAbsolute = source[0] === "" || (source[0] && source[0][0] === "/");
    if (opaque) {
      result.hostname = result.host = isAbsolute ? "" : source.length ? source.shift() : "";
      splitAuth();
    }
    endsAbsolute ||= result.host && source.length;
    if (endsAbsolute && !isAbsolute) source.unshift("");
    if (source.length === 0) result.pathname = result.path = null;
    else result.pathname = source.join("/");
    if (result.pathname !== null || result.search !== null) result.path = (result.pathname || "") + (result.search || "");
    result.auth = relative.auth || result.auth;
    result.slashes ||= relative.slashes;
    result.href = result.format();
    return result;
  };

  Url.prototype.parseHost = function () {
    let { host } = this;
    const port = /:(\d*)$/.exec(host);
    if (port) {
      if (port[1]) this.port = port[1];
      host = host.slice(0, port.index);
    }
    if (host) this.hostname = host;
  };

  function format(url, options) {
    if (typeof url === "string") url = parse(url);
    else if (url === null || typeof url !== "object") throw invalidType("urlObject", ["Object", "string"], url);
    else if (url instanceof URL) {
      const settings = { fragment: true, unicode: false, search: true, auth: true };
      if (options) {
        wantObject(options, "options");
        for (const name of Object.keys(settings)) {
          if (options[name] == null) continue;
          settings[name] = Boolean(options[name]);
        }
      }
      let [, protocol, host = "", path, search = "", hash = ""] = /^([^:]*:)(\/\/[^/?#]*)?([^?#]*)(\?[^#]*)?(#.*)?$/s.exec(url.href);
      if (!settings.auth) host = host.replace(/^\/\/.*@/, "//");
      if (settings.unicode && /^[^%]*xn--[^%]*$/.test(url.hostname)) host = host.replace(url.hostname, (name) => domainToUnicode(name) || name);
      return protocol + host + path + (settings.search ? search : "") + (settings.fragment ? hash : "");
    }
    return Url.prototype.format.call(url);
  }

  // --- Around URL ------------------------------------------------------------------------------

  const wantDomain = (args) => {
    if (args.length < 1) throw fail(TypeError, "ERR_MISSING_ARGS", 'The "domain" argument must be specified');
    return `${args[0]}`;
  };
  function domainToASCII(domain) {
    try {
      return new URL(`ws://${wantDomain(arguments)}`).hostname;
    } catch (error) {
      if (error.code === "ERR_MISSING_ARGS") throw error;
      return "";
    }
  }
  function domainToUnicode(domain) {
    const ascii = domainToASCII(wantDomain(arguments));
    return ascii.includes("xn--") ? require("punycode").toUnicode(ascii) : ascii;
  }

  const fromFile = (whole) => (path, options) => {
    const windows = options?.windows ?? process.platform === "win32";
    if (typeof path === "string") path = new URL(path);
    else if (path === null || typeof path !== "object" || !path.href || !path.protocol) throw invalidType("path", ["string", "URL"], path);
    if (path.protocol !== "file:") throw fail(TypeError, "ERR_INVALID_URL_SCHEME", "The URL must be of scheme file");
    const refused = (why) => Object.assign(fail(TypeError, "ERR_INVALID_FILE_URL_PATH", `File URL path ${why}`), { input: path });
    let { pathname } = path;
    if (!windows) {
      if (path.hostname !== "") throw fail(TypeError, "ERR_INVALID_FILE_URL_HOST", `File URL host must be "localhost" or empty on ${process.platform}`);
      if (/%2f/i.test(pathname)) throw refused("must not include encoded / characters");
      return whole(pathname);
    }
    if (/%2f|%5c/i.test(pathname)) throw refused("must not include encoded \\ or / characters");
    pathname = pathname.replaceAll("/", "\\");
    if (path.hostname !== "") return whole(`\\\\${domainToUnicode(path.hostname)}${pathname}`);
    if (!/^\\[a-z]:/i.test(pathname)) throw refused("must be absolute");
    return whole(pathname.slice(1));
  };
  const toPath = fromFile(decodeURIComponent);
  const toBytes = fromFile((path) => querystring.unescapeBuffer(path));
  function fileURLToPath(path, options) { return toPath(path, options); }
  function fileURLToPathBuffer(path, options) { return toBytes(path, options); }

  function pathToFileURL(filepath, options) {
    const windows = options?.windows ?? process.platform === "win32";
    const kind = require("path")[windows ? "win32" : "posix"];
    wantString(filepath, "path");
    const escape = (path) => path.replace(/[ %\\\n\r\t?#[\]^|~]/g, (c) => (c === "\\" && windows ? "/" : escaped(c)));
    const share = windows && /^\\\\(?!\?\\)([^\\]*)(.*)$/s.exec(filepath);
    if (share) {
      if (share[2].length < 2) throw invalidValue("path", filepath, "Missing UNC resource path");
      if (share[1] === "") throw invalidValue("path", filepath, "Empty UNC servername");
      const url = new URL("file://");
      url.hostname = share[1];
      url.pathname = escape(share[2]);
      return url;
    }
    let path = kind.resolve(filepath);
    // The slash at the end is part of what was meant.
    if ((filepath.endsWith("/") || (windows && filepath.endsWith("\\"))) && !path.endsWith(kind.sep)) path += "/";
    return new URL(`file://${windows ? "/" : ""}${escape(path)}`);
  }

  function urlToHttpOptions(url) {
    const { hostname, pathname, port, username, password, search } = url;
    const options = {
      __proto__: null, ...url, protocol: url.protocol, hostname: hostname && hostname[0] === "[" ? hostname.slice(1, -1) : hostname,
      hash: url.hash, search, pathname, path: `${pathname || ""}${search || ""}`, href: url.href,
    };
    if (port !== "") options.port = Number(port);
    if (username || password) options.auth = `${decodeURIComponent(username)}:${decodeURIComponent(password)}`;
    return options;
  }

  return {
    Url,
    parse,
    resolve: (source, relative) => parse(source, false, true).resolve(relative),
    resolveObject: (source, relative) => (source ? parse(source, false, true).resolveObject(relative) : relative),
    format,
    URL,
    URLSearchParams,
    domainToASCII,
    domainToUnicode,
    pathToFileURL,
    fileURLToPath,
    fileURLToPathBuffer,
    urlToHttpOptions,
  };
})
