// Node's `cluster`: this program is the primary one, and cannot start others that share its ports.
(function (natives, require, process) {
  "use strict";
  const EventEmitter = require("events");
  const { lacking, unavailable } = require("internal/stand-ins");

  function Worker(options) {
    if (!(this instanceof Worker)) return new Worker(options);
    EventEmitter.call(this);
    this.exitedAfterDisconnect = undefined;
    this.state = options?.state || "none";
    this.id = options?.id | 0;
    if (options?.process) {
      this.process = options.process;
      this.process.on("error", (...args) => this.emit("error", ...args));
      this.process.on("message", (...args) => this.emit("message", ...args));
    }
  }
  Object.setPrototypeOf(Worker.prototype, EventEmitter.prototype);
  Object.setPrototypeOf(Worker, EventEmitter);
  lacking(Worker, "cluster.Worker", "kill send isDead isConnected disconnect destroy");

  const cluster = new EventEmitter();
  function setupPrimary(options) {
    cluster.settings = {
      args: process.argv.slice(2), exec: process.argv[1], execArgv: process.execArgv, silent: false,
      ...cluster.settings, ...options,
    };
    process.nextTick(() => cluster.emit("setup", cluster.settings));
  }
  return Object.assign(cluster, {
    isWorker: false, isMaster: true, isPrimary: true, Worker, workers: {}, settings: {}, SCHED_NONE: 1, SCHED_RR: 2, schedulingPolicy: 2,
    setupPrimary, setupMaster: setupPrimary,
    fork() { throw unavailable("cluster.fork"); },
    // There are no others to wait for.
    disconnect(callback) { if (callback) process.nextTick(callback); },
  });
})
