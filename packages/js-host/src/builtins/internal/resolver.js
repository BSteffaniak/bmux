// Asks servers for names, for `dns` and `dns/promises`.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, invalidValue, wantInteger, wantString } = require("internal/errors");
  const { isIP } = require("net");
  const { nextTick } = process;
  let host;

  const codes = { NODATA: "ENODATA", FORMERR: "EFORMERR", SERVFAIL: "ESERVFAIL", NOTFOUND: "ENOTFOUND", NOTIMP: "ENOTIMP", REFUSED: "EREFUSED", BADQUERY: "EBADQUERY", BADNAME: "EBADNAME", BADFAMILY: "EBADFAMILY", BADRESP: "EBADRESP", CONNREFUSED: "ECONNREFUSED", TIMEOUT: "ETIMEOUT", EOF: "EOF", FILE: "EFILE", NOMEM: "ENOMEM", DESTRUCTION: "EDESTRUCTION", BADSTR: "EBADSTR", BADFLAGS: "EBADFLAGS", NONAME: "ENONAME", BADHINTS: "EBADHINTS", NOTINITIALIZED: "ENOTINITIALIZED", LOADIPHLPAPI: "ELOADIPHLPAPI", ADDRGETNETWORKPARAMS: "EADDRGETNETWORKPARAMS", CANCELLED: "ECANCELLED" };

  const PORT = 53;
  // How long a server has at first, in milliseconds, and how often all are asked.
  const TIME = 2000, ROUNDS = 4;
  // Questions that are out at the same time; each has a socket.
  const MOST = 64;

  // How the records of each kind look; the host gives them as `[kind, ttl, ...]`.
  const NAMES = { 1: "A", 2: "NS", 5: "CNAME", 6: "SOA", 12: "PTR", 15: "MX", 16: "TXT", 28: "AAAA", 33: "SRV", 35: "NAPTR", 52: "TLSA", 257: "CAA" };
  const shapes = {
    MX: ([priority, exchange]) => ({ exchange, priority, type: "MX" }),
    SRV: ([priority, weight, port, name]) => ({ name, port, priority, weight, type: "SRV" }),
    NAPTR: ([order, preference, flags, service, regexp, replacement]) => ({ flags, service, regexp, replacement, order, preference, type: undefined }),
    SOA: ([nsname, hostmaster, serial, refresh, retry, expire, minttl]) => ({ nsname, hostmaster, serial, refresh, retry, expire, minttl, type: undefined }),
    CAA: ([critical, tag, value]) => ({ critical, type: "CAA", [tag]: value }),
    TLSA: ([certUsage, selector, match, data]) => ({ certUsage, selector, match, data: data.buffer }),
    TXT: (texts) => texts,
  };
  const simple = ([value]) => value;
  // All that is there, in Node's order.
  const EVERY = ["A", "AAAA", "CNAME", "MX", "NS", "TXT", "SRV", "PTR", "NAPTR", "SOA", "TLSA", "CAA"];
  function every(all) {
    const found = [];
    for (const kind of EVERY) {
      for (const [number, ttl, ...rest] of all) {
        if (NAMES[number] !== kind) continue;
        if (kind === "A" || kind === "AAAA") found.push({ address: rest[0], ttl, type: kind });
        else if (kind === "TXT") found.push({ entries: rest, type: kind });
        else if (shapes[kind]) found.push({ ...shapes[kind](rest), type: kind });
        else found.push({ value: rest[0], type: kind });
      }
    }
    return found;
  }

  // What is asked by each method. `missing` is the error if the answer has only other records.
  const KINDS = {
    resolveAny: { number: 255, kind: "ANY", syscall: "queryAny" },
    resolve4: { number: 1, kind: "A", syscall: "queryA" },
    resolve6: { number: 28, kind: "AAAA", syscall: "queryAaaa" },
    resolveCaa: { number: 257, kind: "CAA", syscall: "queryCaa" },
    resolveCname: { number: 5, kind: "CNAME", syscall: "queryCname", missing: "ENODATA", isFirst: true },
    resolveMx: { number: 15, kind: "MX", syscall: "queryMx" },
    resolveNs: { number: 2, kind: "NS", syscall: "queryNs", missing: "ENODATA" },
    resolveTlsa: { number: 52, kind: "TLSA", syscall: "queryTlsa" },
    resolveTxt: { number: 16, kind: "TXT", syscall: "queryTxt" },
    resolveSrv: { number: 33, kind: "SRV", syscall: "querySrv" },
    resolvePtr: { number: 12, kind: "PTR", syscall: "queryPtr", missing: "ENODATA" },
    resolveNaptr: { number: 35, kind: "NAPTR", syscall: "queryNaptr" },
    resolveSoa: { number: 6, kind: "SOA", syscall: "querySoa", missing: "EBADRESP", isOne: true },
  };
  const REVERSE = { number: 12, kind: "PTR", syscall: "getHostByAddr", missing: "ENODATA" };

  function made(what, ttl, all) {
    if (what.kind === "ANY") return every(all);
    const own = all.filter(([number]) => number === what.number);
    if (own.length === 0 && what.missing) return what.missing;
    const shape = shapes[what.kind] ?? simple;
    if (what.isOne) return shape(own[0].slice(2));
    if (what.isFirst) own.length = 1;
    if (ttl && (what.number === 1 || what.number === 28)) return own.map(([, seconds, address]) => ({ address, ttl: seconds }));
    return own.map((one) => shape(one.slice(2)));
  }

  const failure = (code, syscall, hostname) => Object.assign(new Error(`${syscall} ${code} ${hostname}`), { errno: undefined, code, syscall, hostname });

  // The method for `rrtype`.
  function chosen(type) {
    wantString(type, "rrtype");
    const method = Object.keys(KINDS).find((name) => KINDS[name].kind === type);
    if (!method) throw invalidValue("rrtype", type);
    return method;
  }

  // The name that is asked for to learn that of an address.
  function reversed(address) {
    const family = address.includes("%") ? 0 : isIP(address);
    if (family === 4) return `${address.split(".").reverse().join(".")}.in-addr.arpa`;
    if (family !== 6) throw Object.assign(failure("EINVAL", "getHostByAddr", address), { errno: require("os").constants.errno.EINVAL * -1 });
    // All eight groups, of which the last two may be written as an address of the older kind.
    const [, before, a, b, c, d] = /^(.*:)(\d+)\.(\d+)\.(\d+)\.(\d+)$/.exec(address) ?? [];
    if (before) address = `${before}${(a * 256 + +b).toString(16)}:${(c * 256 + +d).toString(16)}`;
    const [start, end] = address.split("::").map((side) => (side === "" ? [] : side.split(":")));
    const groups = end === undefined ? start : [...start, ...Array(8 - start.length - end.length).fill("0"), ...end];
    return `${groups.map((group) => group.padStart(4, "0")).join("").split("").reverse().join(".").toLowerCase()}.ip6.arpa`;
  }

  // The name as it is sent, or `undefined`.
  function sent(name) {
    if (!/[^\0-\x7f]/.test(name)) return name.toLowerCase();
    if (/[/?#@:\\\s]/.test(name)) return undefined;
    return require("url").domainToASCII(name) || undefined;
  }

  const shownServer = ([address, port]) => (port === PORT ? address : isIP(address) === 6 ? `[${address}]:${port}` : `${address}:${port}`);
  // (Without the network of an address that is only for one, as Node.)
  const shownOfSystem = ([address, port]) => shownServer([address.replace(/%.*/, ""), port]);
  function server(text) {
    const invalid = () => fail(TypeError, "ERR_INVALID_IP_ADDRESS", `Invalid IP address: ${text}`);
    let [, address, port] = isIP(text) ? [text, text] : /^\[([^[\]]*)\](?::(\d{1,5}))?$/.exec(text) ?? /^([\d.]+):(\d{1,5})$/.exec(text) ?? [];
    if (address === undefined || !isIP(address)) throw invalid();
    port = port === undefined ? PORT : Number(port);
    if (port === 0 || port > 65535) throw invalid();
    // Only addresses that each network has need its name.
    if (!/^fe[89ab]/i.test(address)) address = address.replace(/%.*/, "");
    return [address, port];
  }

  // What the system says, without what is no address; Node takes this computer if nothing is left.
  function ofSystem(texts) {
    const all = new Map();
    for (const text of texts) {
      let one;
      try { one = server(text); } catch { continue; }
      // (Such an address means nothing without its network.)
      if (!/^fe[89ab]/i.test(one[0]) || one[0].includes("%")) all.set(one.join(), one);
    }
    return all.size > 0 ? [...all.values()] : [["127.0.0.1", PORT]];
  }

  // Questions that go out, and those that wait until they may.
  let active = 0;
  const waiting = new Set();
  function next() {
    for (const start of waiting) {
      if (active >= MOST) return;
      waiting.delete(start);
      start();
    }
  }

  const kAsk = Symbol("ask");
  class ResolverBase {
    #servers;
    #time;
    #longest;
    #rounds;
    #from = ["0.0.0.0", "::"];
    #pending = new Set();
    constructor(options = undefined) {
      const { timeout = -1, tries = ROUNDS, maxTimeout = 0 } = { ...options };
      wantInteger(timeout, "options.timeout", -1, 2 ** 31 - 1);
      wantInteger(tries, "options.tries", 1, 2 ** 31 - 1);
      wantInteger(maxTimeout, "options.maxTimeout", 0, 2 ** 32 - 1);
      this.#time = timeout < 0 ? undefined : timeout;
      this.#rounds = tries;
      this.#longest = maxTimeout;
    }
    // Who is asked, and how long each has at first.
    #settings() {
      host ??= natives.sockets();
      const [seconds, ...found] = host.nameServers();
      const time = this.#time ?? (seconds ? Math.min(seconds * 1000, 2 ** 31) : TIME);
      return { servers: this.#servers ?? ofSystem(found), time };
    }
    cancel() {
      const all = [...this.#pending];
      this.#pending.clear();
      for (const cancel of all) cancel();
    }
    getServers() { return this.#settings().servers.map(this.#servers ? shownServer : shownOfSystem); }
    setServers(servers) {
      if (!Array.isArray(servers)) throw invalidType("servers", "Array", servers);
      const all = servers.map((one, i) => {
        wantString(one, `servers[${i}]`);
        return server(one);
      });
      if (this.#pending.size > 0) {
        throw fail(Error, "ERR_DNS_SET_SERVERS_FAILED", `c-ares failed to set servers: "There are pending queries." [${require("util").inspect(servers)}]`);
      }
      this.#servers = all;
    }
    setLocalAddress(ipv4, ipv6) {
      wantString(ipv4, "ipv4");
      if (ipv6 !== undefined) wantString(ipv6, "ipv6");
      const from = ["0.0.0.0", "::"], given = [ipv4, ipv6].filter((one) => one !== undefined).map((one) => [isIP(one), one]);
      if (given.some(([family, one]) => family === 0 || one.includes("%"))) throw fail(TypeError, "ERR_INVALID_ARG_VALUE", "Invalid IP address.");
      if (given.length === 2 && given[0][0] === given[1][0]) throw fail(TypeError, "ERR_INVALID_ARG_VALUE", `Cannot specify two IPv${given[0][0]} addresses.`);
      for (const [family, one] of given) from[family === 4 ? 0 : 1] = one;
      this.#from = from;
    }
    // Asks for what `method` gives of `name`, which goes to the servers as `asked`.
    [kAsk](method, name, ttl, callback, asked = sent(name)) {
      const what = method === "reverse" ? REVERSE : KINDS[method];
      const { number, syscall } = what;
      let id, start;
      const done = (error, result) => {
        this.#pending.delete(cancel);
        if (error) callback(error);
        else callback(null, result);
      };
      const cancel = () => {
        waiting.delete(start);
        // Its end does not matter any more.
        if (id !== undefined) host.keep(id, false);
        id = null;
        nextTick(done, failure("ECANCELLED", syscall, name));
      };
      this.#pending.add(cancel);
      if (asked === undefined) return void nextTick(() => { if (id !== null) done(failure("EBADNAME", syscall, name)); });
      let settings;
      try {
        settings = this.#settings();
      } catch (denied) {
        return void nextTick(() => { if (id !== null) done(denied); });
      }
      const { servers, time } = settings;
      const over = (error, found) => {
        active--;
        next();
        if (id !== null) done(error, found);
      };
      const question = () => {
        id = host.later.askNames((error, found) => {
          if (typeof found === "number") found = "ECONNREFUSED";
          // As in Node, whatever went wrong with the servers.
          if (typeof found === "string" && what === REVERSE) found = "ENOTFOUND";
          if (!error && typeof found !== "string") found = made(what, ttl, found);
          if (typeof found === "string") error = failure(found, syscall, name);
          over(error, found);
        }, asked, number, servers.map((one) => one.join(" ")).join("\n"), time, this.#longest, this.#rounds, ...this.#from);
      };
      start = () => {
        active++;
        if (method !== "reverse") return question();
        // The system's own list comes first.
        id = host.later.listedNames((error, names) => {
          if (id === null || error || names) over(error, names);
          else question();
        }, name);
      };
      waiting.add(start);
      next();
    }
  }

  // What the functions of the modules ask.
  let own;
  const current = () => (own ??= new ResolverBase());
  function setServers(servers) {
    const other = new ResolverBase();
    other.setServers(servers);
    own = other;
  }
  return { ResolverBase, kAsk, KINDS, chosen, codes, current, reversed, setServers };
})
