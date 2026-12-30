// Node's `dgram`: its class, of which there are no sockets yet.
(function (natives, require) {
  "use strict";
  const { fail } = require("internal/errors");
  const { inherit, lacking, unavailable } = require("internal/stand-ins");

  function Socket(type) {
    type = type !== null && typeof type === "object" ? type.type : type;
    if (type !== "udp4" && type !== "udp6") throw fail(TypeError, "ERR_SOCKET_BAD_TYPE", "Bad socket type specified. Valid types are: udp4, udp6");
    throw unavailable("dgram.Socket");
  }
  inherit(Socket, require("events"));
  lacking(Socket, "dgram.Socket", "bind connect disconnect sendto send close address remoteAddress setBroadcast setTTL setMulticastTTL setMulticastLoopback setMulticastInterface"
    + " addMembership dropMembership addSourceSpecificMembership dropSourceSpecificMembership ref unref setRecvBufferSize setSendBufferSize getRecvBufferSize"
    + " getSendBufferSize getSendQueueSize getSendQueueCount");

  return { Socket, createSocket(type, listener) { return new Socket(type, listener); } };
})
