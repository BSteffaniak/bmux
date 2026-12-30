// Node's `cluster`: a program starts others that share its ports.
//
// The primary program opens each port and hands the socket to the workers that ask for it, over the
// channel of `fork`. From then on each worker takes connections by itself, as with `SCHED_NONE`.
(function (natives, require, process) {
  "use strict";
  const EventEmitter = require("events");
  const { kOwn } = require("internal/channel");
  const { nextTick } = process;
  const ID = "NODE_UNIQUE_ID", POLICY = "NODE_CLUSTER_SCHED_POLICY";
  const SCHED_NONE = 1, SCHED_RR = 2;
  // The messages between the programs, which scripts do not see. (Those of Node are others.)
  const CMD = "NODE_BMUX_CLUSTER";
  const TCP = 4, TCP6 = 6, PATH = -1;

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
  Object.assign(Worker.prototype, {
    kill(...args) { this.destroy(...args); },
    send(...args) { return this.process.send(...args); },
    isDead() { return this.process.exitCode !== null && this.process.exitCode !== undefined || (this.process.signalCode ?? null) !== null; },
    isConnected() { return this.process.connected; },
  });

  // (To ask for `connected` connects it.)
  const isWorker = process.env[ID] !== undefined && process.connected === true && process[kOwn] !== undefined;
  const cluster = Object.assign(new EventEmitter(), { isWorker, isMaster: !isWorker, isPrimary: !isWorker });
  return isWorker ? asWorker() : asPrimary();

  // ---------- the program that starts the others ----------
  function asPrimary() {
    const { errors } = require("internal/system");
    const numberOf = (code) => [...errors.keys()].find((number) => errors.get(number)[0] === code);
    // So many ports one worker can have open.
    const MOST = 1024;
    // What is open: `{ native, workers }`, by what was asked for.
    const ports = new Map();
    // How to say something to a worker, and what it has open.
    const own = new WeakMap();
    let host, last = 0, isWarned = false;

    function warn() {
      if (isWarned) return;
      isWarned = true;
      process.emitWarning("cluster.SCHED_RR is not available in bmux js: the workers take connections by themselves, as with cluster.SCHED_NONE.");
    }

    function leave(worker, key) {
      const one = ports.get(key);
      if (!one?.workers.delete(worker) || one.workers.size > 0) return;
      ports.delete(key);
      host.closeShared(one.native);
    }
    function leaveAll(worker) {
      const { keys } = own.get(worker);
      for (const key of keys) leave(worker, key);
      keys.clear();
    }

    // The port that a worker asks for: an error's number or `{ key, native }`.
    function open(worker, { address, port, backlog, how, index }) {
      const { keys } = own.get(worker);
      const isInt = (value, from, to) => Number.isInteger(value) && value >= from && value <= to;
      if (!(address === undefined || typeof address === "string") || !isInt(port, -1, 65535) || !isInt(backlog, 0, 2 ** 31 - 1)
        || !isInt(how, 0, 15) || !isInt(index, 0, 2 ** 53)) return numberOf("EINVAL");
      const key = JSON.stringify([address, port, how, port === 0 ? index : 0]);
      // It has that already.
      if (keys.has(key)) return numberOf("EADDRINUSE");
      if (keys.size >= MOST) return numberOf("EMFILE");
      let one = ports.get(key);
      if (!one) {
        host ??= natives.sockets();
        let native;
        try {
          native = host.share(address, port, backlog, how);
        } catch (error) {
          if (error?.code !== "ERR_ACCESS_DENIED") throw error;
          native = numberOf("EACCES");
        }
        if (typeof native === "number") return native;
        one = { native, workers: new Set() };
        ports.set(key, one);
      }
      one.workers.add(worker);
      keys.add(key);
      return { key, native: one.native };
    }

    function hear(worker, message) {
      const { say } = own.get(worker);
      switch (message.act) {
        case "online":
          worker.state = "online";
          worker.emit("online");
          cluster.emit("online", worker);
          return;
        case "queryServer": {
          if (!worker.isConnected() || worker.isDead()) return;
          const found = open(worker, message);
          if (typeof found === "number") return void say({ ack: message.seq, errno: found });
          // (On Windows it is described for that program, and else goes along.)
          const text = host.described(found.native, worker.process._handle?.native);
          if (typeof text === "number") {
            own.get(worker).keys.delete(found.key);
            leave(worker, found.key);
            return void say({ ack: message.seq, errno: text });
          }
          return void say({ ack: message.seq, key: found.key, text }, undefined, found.native);
        }
        case "listening": {
          const { addressType, address = null, port } = message;
          worker.state = "listening";
          const where = { addressType, address, port, fd: undefined };
          worker.emit("listening", where);
          cluster.emit("listening", worker, where);
          return;
        }
        case "close":
          if (own.get(worker).keys.delete(message.key)) leave(worker, message.key);
          return;
        case "exitedAfterDisconnect":
          worker.exitedAfterDisconnect = true;
          return void say({ ack: message.seq });
      }
    }

    Object.assign(Worker.prototype, {
      disconnect() {
        this.exitedAfterDisconnect = true;
        if (this.isConnected()) own.get(this)?.say({ act: "disconnect" });
        remove(this);
        return this;
      },
      destroy(signal) { this.process.kill(signal || "SIGTERM"); },
    });

    let whenGone = [];
    function remove(worker) {
      if (worker.isConnected() || !worker.isDead()) return;
      delete cluster.workers[worker.id];
      check();
    }
    function check() {
      if (whenGone.length === 0 || Object.keys(cluster.workers).length > 0) return;
      const all = whenGone;
      whenGone = [];
      for (const callback of all) callback();
    }

    function setupPrimary(options) {
      cluster.settings = {
        args: process.argv.slice(2), exec: process.argv[1], execArgv: process.execArgv, silent: false,
        ...cluster.settings, ...options,
      };
      const { settings } = cluster;
      nextTick(() => cluster.emit("setup", settings));
    }

    function fork(env) {
      setupPrimary();
      if (policy() === "rr") warn();
      const id = ++last;
      const { exec, args, cwd, execArgv, serialization, silent, windowsHide, stdio, gid, uid } = cluster.settings;
      const child = require("child_process").fork(exec, args, {
        cwd, execArgv, serialization, silent, windowsHide, stdio, gid, uid, env: { ...process.env, ...env, [ID]: `${id}` },
      });
      const worker = new Worker({ id, process: child });
      worker.on("message", function (message, handle) { cluster.emit("message", this, message, handle); });
      const channel = child[kOwn];
      own.set(worker, { keys: new Set(), say: (message, callback, native) => { if (worker.isConnected()) channel.post({ cmd: CMD, ...message }, callback, native); } });
      channel.hear = (message) => { if (message.cmd === CMD) hear(worker, message); };
      child.once("exit", (code, signal) => {
        leaveAll(worker);
        remove(worker);
        worker.exitedAfterDisconnect = Boolean(worker.exitedAfterDisconnect);
        worker.state = "dead";
        worker.emit("exit", code, signal);
        cluster.emit("exit", worker, code, signal);
      });
      child.once("disconnect", () => {
        leaveAll(worker);
        remove(worker);
        worker.exitedAfterDisconnect = Boolean(worker.exitedAfterDisconnect);
        worker.state = "disconnected";
        worker.emit("disconnect");
        cluster.emit("disconnect", worker);
      });
      nextTick(() => cluster.emit("fork", worker));
      cluster.workers[id] = worker;
      return worker;
    }

    const policy = () => process.env[POLICY];
    Object.assign(cluster, { Worker, workers: {}, settings: {}, SCHED_NONE, SCHED_RR });
    Object.defineProperty(cluster, "schedulingPolicy", {
      get: () => SCHED_NONE,
      set(value) { if (value === SCHED_RR) warn(); },
      enumerable: true, configurable: true,
    });
    return Object.assign(cluster, {
      setupPrimary, setupMaster: setupPrimary, fork,
      disconnect(callback) {
        const workers = Object.values(cluster.workers);
        if (typeof callback === "function") whenGone.push(callback);
        if (workers.length === 0) nextTick(check);
        for (const worker of workers) if (worker.isConnected()) worker.disconnect();
      },
    });
  }

  // ---------- a program that was started ----------
  function asWorker() {
    const channel = process[kOwn];
    const id = Number(process.env[ID]);
    delete process.env[ID];
    const worker = new Worker({ id, state: "online", process });
    const leaving = require("internal/leaving");
    leaving.datagrams = new Set();
    // What waits for an answer, by number.
    const asked = new Map();
    // Those that listen here, by what they asked for.
    const servers = new Map();
    // How often each port was asked for that the system picks: the first of each worker is the same.
    const indexes = new Map();
    let last = 0, host;

    const say = (message, callback) => channel.post({ cmd: CMD, ...message }, callback);
    function ask(message, then) {
      const seq = ++last;
      asked.set(seq, then);
      // The program goes on until the answer is there.
      channel.hold(true);
      say({ seq, ...message });
    }
    channel.hear = (message) => {
      if (message.cmd !== CMD) return;
      const then = asked.get(message.ack);
      if (then) {
        asked.delete(message.ack);
        channel.hold(false);
        then(message);
      } else if (message.act === "disconnect") leave(false);
    };

    // Used by servers of `net` and `http`. `then(error, native, port)` hears of the socket, and
    // `error` is thrown or the system's number.
    const share = {
      ask(address, port, backlog, how, then) {
        host ??= natives.sockets();
        const { reader } = channel;
        try {
          host.want(reader, address, port, backlog, how);
        } catch (error) {
          nextTick(then, error);
          return;
        }
        let index = 0;
        if (port === 0) {
          const kind = JSON.stringify([address, how]);
          index = indexes.get(kind) ?? 0;
          indexes.set(kind, index + 1);
        }
        ask({ act: "queryServer", address, port, backlog, how, index }, ({ errno, key, text }) => {
          if (errno !== undefined) {
            host.wantNoMore(reader);
            then(errno);
            return;
          }
          const native = host.given(reader, text ?? "", address, port, backlog, how);
          if (typeof native === "number") {
            say({ act: "close", key });
            then(native);
          } else then(null, native, key);
        });
      },
      opened(server, key, isPath, address, port) {
        servers.set(key, server);
        const own = server.address();
        say({ act: "listening", addressType: isPath ? PATH : address !== undefined && own.family === "IPv6" ? TCP6 : TCP, address, port: isPath ? port : own.port });
      },
      closed(key) {
        servers.delete(key);
        if (process.connected) say({ act: "close", key });
      },
      // It is not used.
      refused(key, native) {
        host.closeShared(native);
        this.closed(key);
      },
    };
    require("internal/sockets").shareBy(share);

    // Closes all servers, and the channel when that is done.
    function leave(isOwn) {
      if (worker.exitedAfterDisconnect) return;
      worker.exitedAfterDisconnect = true;
      for (const socket of leaving.datagrams) socket.close();
      let left = 1;
      const done = () => {
        if (--left === 0 && process.connected) process.disconnect();
      };
      for (const server of servers.values()) {
        left++;
        server.close(done);
      }
      if (isOwn && process.connected) ask({ act: "exitedAfterDisconnect" }, done);
      else done();
    }
    Object.assign(Worker.prototype, {
      disconnect() {
        leave(true);
        return this;
      },
      destroy() {
        if (!process.connected) process.exit(0);
        if (this.exitedAfterDisconnect) return;
        this.exitedAfterDisconnect = true;
        ask({ act: "exitedAfterDisconnect" }, () => { if (process.connected) process.disconnect(); });
        process.once("disconnect", () => process.exit(0));
      },
    });

    process.once("disconnect", () => {
      worker.emit("disconnect");
      // The other program is gone, or wants no more of this one.
      if (!worker.exitedAfterDisconnect) process.exit(0);
    });
    say({ act: "online" });
    return Object.assign(cluster, { worker, Worker });
  }
})
