// Node's `child_process`, which cannot start programs yet.
(function (natives, require) {
  "use strict";
  const { inherit, lacking } = require("internal/stand-ins");
  const EventEmitter = require("events");

  function ChildProcess() {
    EventEmitter.call(this);
    this.connected = false;
    this.signalCode = null;
    this.exitCode = null;
    this.killed = false;
    this.spawnfile = null;
  }
  inherit(ChildProcess, EventEmitter);
  lacking(ChildProcess, "child_process.ChildProcess", "spawn kill ref unref");
  return { ChildProcess };
})
