// What a worker of `cluster` closes when it leaves, besides its servers: its sockets of `dgram`.
// `null` in all other programs.
(function () {
  "use strict";
  return { datagrams: null };
})
