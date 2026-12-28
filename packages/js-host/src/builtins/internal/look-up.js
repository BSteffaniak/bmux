// `dns.lookup`: the addresses that the system knows for a name.
(function (natives, require, process) {
  "use strict";
  const { invalidType, invalidValue, wantBoolean, wantFunction, wantNumber, wantOneOf } = require("internal/errors");
  const { hints: { ADDRCONFIG, ALL, V4MAPPED } } = require("internal/system");
  const { isIP } = require("net");
  let host;

  // The system tells only in words what was wrong.
  function failure(why, hostname) {
    const [code, errno] = /temporary/i.test(why) ? ["EAI_AGAIN", -3001] : ["ENOTFOUND", -3008];
    return Object.assign(new Error(`getaddrinfo ${code} ${hostname}`), { errno, code, syscall: "getaddrinfo", hostname });
  }

  function ordered(all, order) {
    if (order === "verbatim") return all;
    const first = order === "ipv4first" ? 4 : 6;
    return [...all.filter(({ family }) => family === first), ...all.filter(({ family }) => family !== first)];
  }

  // `(hostname, options, callback, order)`, where the order is what `options` can change.
  function lookup(hostname, options, callback, order = "verbatim") {
    if (hostname && typeof hostname !== "string") throw invalidType("hostname", "string", hostname);
    let family = 0, all = false;
    if (typeof options === "function") [callback, options] = [options, undefined];
    else wantFunction(callback, "callback");
    if (typeof options === "number") {
      wantOneOf(options, "family", [0, 4, 6]);
      family = options;
    }
    else if (options != null) {
      if (typeof options !== "object") throw invalidType("options", ["integer", "object"], options);
      if (options.hints != null) {
        wantNumber(options.hints, "options.hints");
        if ((options.hints & ~(ADDRCONFIG | ALL | V4MAPPED)) !== 0) throw invalidValue("hints", options.hints >>> 0);
      }
      if (options.family === "IPv4" || options.family === "IPv6") family = Number(options.family[3]);
      else if (options.family != null) {
        wantOneOf(options.family, "options.family", [0, 4, 6]);
        family = options.family;
      }
      if (options.all != null) wantBoolean(options.all, "options.all");
      all = options.all === true;
      if (options.verbatim != null) {
        wantBoolean(options.verbatim, "options.verbatim");
        order = options.verbatim ? "verbatim" : "ipv4first";
      }
      if (options.order != null) {
        wantOneOf(options.order, "options.order", ["verbatim", "ipv4first", "ipv6first"]);
        order = options.order;
      }
    }
    const tell = (addresses) => {
      if (all) callback(null, addresses);
      else callback(null, addresses[0].address, addresses[0].family);
    };
    if (!hostname) {
      process.nextTick(() => (all ? callback(null, []) : callback(null, null, family === 6 ? 6 : 4)));
      return {};
    }
    const own = isIP(hostname);
    if (own) {
      process.nextTick(tell, [{ address: hostname, family: own }]);
      return {};
    }
    host ??= natives.sockets();
    host.later.lookUp((error, found) => {
      if (error) return callback(error);
      if (typeof found === "string" || typeof found === "number") return callback(failure(`${found}`, hostname));
      const addresses = found.map((address) => ({ address, family: isIP(address) })).filter((one) => family === 0 || one.family === family);
      if (addresses.length === 0) return callback(failure("", hostname));
      tell(ordered(addresses, order));
    }, hostname);
    return {};
  }
  return lookup;
})
