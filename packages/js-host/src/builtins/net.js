// Node's `net`. Its sockets and servers are in `internal/sockets.js`: many programs only want to
// tell addresses apart.
(function (natives, require) {
  "use strict";
  const { wantBoolean, wantInteger } = require("internal/errors");
  const { closed, lazily } = require("internal/stand-ins");

  const isIPv4 = (address) => /^(?:(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(?:\.(?!$)|$)){4}$/.test(`${address}`);
  function isIPv6(address) {
    // Without the zone.
    const text = `${address}`.replace(/%[\da-z.:-]+$/i, "");
    const halves = text.split("::");
    if (halves.length > 2) return false;
    let groups = 0;
    for (let i = 0; i < halves.length; i++) {
      if (halves[i] === "") continue;
      const parts = halves[i].split(":");
      groups += parts.length;
      if (parts.at(-1).includes(".") && i === halves.length - 1) {
        if (!isIPv4(parts.pop())) return false;
        groups++;
      }
      if (!parts.every((part) => /^[\da-f]{1,4}$/i.test(part))) return false;
    }
    return halves.length === 2 ? groups < 8 : groups === 8;
  }
  const isIP = (address) => (isIPv4(address) ? 4 : isIPv6(address) ? 6 : 0);

  const sockets = () => require("internal/sockets");
  let chooses = true, attempt = 250;
  return lazily({
    isIP, isIPv4, isIPv6,
    createServer(options, listener) { return new (sockets().Server)(options, listener); },
    connect(...args) { return sockets().createConnection(...args); },
    createConnection(...args) { return sockets().createConnection(...args); },
    _normalizeArgs(args) { return sockets().normalize(args); },
    getDefaultAutoSelectFamily() { return chooses; },
    setDefaultAutoSelectFamily(value) {
      wantBoolean(value, "value");
      chooses = value;
    },
    getDefaultAutoSelectFamilyAttemptTimeout() { return attempt; },
    setDefaultAutoSelectFamilyAttemptTimeout(value) {
      wantInteger(value, "value", 1, 2 ** 31 - 1);
      attempt = Math.max(value, 10);
    },
  }, {
    Socket: () => sockets().Socket,
    Stream: () => sockets().Socket,
    Server: () => sockets().Server,
    BlockList: () => closed("net.BlockList", undefined, "addAddress addRange addSubnet check toJSON fromJSON"),
    SocketAddress: () => closed("net.SocketAddress", undefined, "toJSON"),
  });
})
