// Node's `os`.
(function (natives, require, process) {
  "use strict";
  const { fail, wantInteger, wantObject } = require("internal/errors");
  const { os: constants, errors } = require("internal/system");
  const windows = process.platform === "win32";
  const env = (...names) => names.map((name) => process.env[name]).find((value) => value);

  // As text too, like Node's.
  const fact = (name, get) => {
    const f = { [name]() { return get(); } }[name];
    Object.defineProperty(f, Symbol.toPrimitive, { value: get, configurable: true });
    return f;
  };
  let known;
  const names = () => (known ??= natives.machineNames());

  function failed(number, call) {
    const [code, message] = errors.get(number) ?? ["UNKNOWN", "unknown error"];
    const error = fail(Error, "ERR_SYSTEM_ERROR", `A system error occurred: ${call} returned ${code} (${message})`);
    error.name = "SystemError";
    return Object.assign(error, { info: { errno: number, code, message, syscall: call }, errno: number, syscall: call });
  }

  // An address as the numbers it consists of.
  const mask = (prefix, v6) => {
    const size = v6 ? 16 : 8;
    const parts = Array.from({ length: v6 ? 8 : 4 }, (_, i) => {
      const bits = Math.min(Math.max(prefix - i * size, 0), size);
      return ((1 << size) - 1) & ~((1 << (size - bits)) - 1);
    });
    if (!v6) return parts.join(".");
    const text = parts.map((part) => part.toString(16)).join(":");
    return text.replace(/(?:^|:)0(?::0)+$/, "::");
  };

  const { arch, platform } = process;
  return {
    arch: fact("arch", () => arch),
    availableParallelism: fact("availableParallelism", () => natives.parallelism()),
    cpus() {
      return natives.cpus().map(([model, speed, user, nice, sys, idle, irq]) => ({ model, speed, times: { user, nice, sys, idle, irq } }));
    },
    endianness: fact("endianness", () => (new Uint8Array(new Uint16Array([1]).buffer)[0] === 1 ? "LE" : "BE")),
    freemem: fact("freemem", () => natives.machineMemory()[1]),
    getPriority(pid = 0) {
      wantInteger(pid, "pid", -(2 ** 31), 2 ** 31 - 1);
      const [failure, priority] = natives.priority(pid);
      if (failure) throw failed(failure, "uv_os_getpriority");
      return priority;
    },
    homedir: fact("homedir", () => (windows ? env("USERPROFILE") : env("HOME")) ?? natives.user()[1] ?? "/"),
    hostname: fact("hostname", () => names()[4]),
    loadavg() { return natives.load(); },
    networkInterfaces() {
      const all = {};
      for (const [name, address, prefix, mac, internal] of natives.addresses()) {
        const v6 = address.includes(":");
        const one = { address, netmask: mask(prefix, v6), family: v6 ? "IPv6" : "IPv4", mac, internal, cidr: `${address}/${prefix}` };
        if (v6) one.scopeid = 0;
        (all[name] ??= []).push(one);
      }
      return all;
    },
    platform: fact("platform", () => platform),
    release: fact("release", () => names()[1]),
    setPriority(pid, priority) {
      if (priority === undefined) [pid, priority] = [0, pid];
      wantInteger(pid, "pid", -(2 ** 31), 2 ** 31 - 1);
      wantInteger(priority, "priority", -20, 19);
      const [failure] = natives.priority(pid, priority);
      if (failure) throw failed(failure, "uv_os_setpriority");
    },
    tmpdir: fact("tmpdir", () => {
      if (windows) return (env("TEMP", "TMP") ?? `${env("SystemRoot", "windir")}\\temp`).replace(/([^:])\\$/, "$1");
      return (env("TMPDIR", "TMP", "TEMP") ?? "/tmp").replace(/(.)\/$/, "$1");
    }),
    totalmem: fact("totalmem", () => natives.machineMemory()[0]),
    type: fact("type", () => names()[0]),
    userInfo(options) {
      if (options !== undefined) wantObject(options, "options");
      const [name, home, shell] = natives.user();
      const info = {
        uid: windows ? -1 : natives.id("getuid"), gid: windows ? -1 : natives.id("getgid"),
        username: name ?? env("USER", "USERNAME", "LOGNAME") ?? "", homedir: home ?? env("HOME", "USERPROFILE") ?? "", shell: shell ?? (windows ? null : env("SHELL") ?? null),
      };
      return info;
    },
    uptime: fact("uptime", () => natives.machineUptime()),
    version: fact("version", () => names()[2]),
    machine: fact("machine", () => names()[3]),
    constants,
    EOL: windows ? "\r\n" : "\n",
    devNull: windows ? "\\\\.\\nul" : "/dev/null",
  };
})
