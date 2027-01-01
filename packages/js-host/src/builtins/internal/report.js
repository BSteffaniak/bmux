// `process.report`: what is known of the program and the machine, for people and for programs that
// look for the kind of system. A restricted run gets no more than its permissions open.
(function (natives, require, process) {
  "use strict";
  const { fail, wantBoolean, wantObject, wantString } = require("internal/errors");
  const { unavailable } = require("internal/stand-ins");
  const os = require("os");
  const path = require("path");
  let written = 0;

  const settings = { directory: "", filename: "", compact: false, excludeNetwork: false, signal: "SIGUSR2", excludeEnv: false };
  const report = {
    writeReport(file, err) {
      if (typeof file === "object" && file !== null) [file, err] = [undefined, file];
      else if (file !== undefined) wantString(file, "file");
      if (err !== undefined) wantObject(err, "err");
      return write("JavaScript API", "API", file, err);
    },
    getReport(err) {
      if (err !== undefined) wantObject(err, "err");
      return about(new Date(), "JavaScript API", "GetReport", null, err);
    },
  };
  function write(event, trigger, file, err) {
    const now = new Date();
    const name = file || settings.filename || nameAt(now);
    const text = JSON.stringify(about(now, event, trigger, name, err), null, settings.compact ? undefined : 2);
    if (name === "stdout" || name === "stderr") process[name].write(`${text}\n`);
    else {
      require("fs").writeFileSync(path.resolve(settings.directory, name), `${text}\n`);
      process.stderr.write(`\nWriting Node.js report to file: ${name}\nNode.js report completed\n`);
    }
    return name;
  }
  const setting = (name, check, called = name, changed = () => {}) => {
    Object.defineProperty(report, name, {
      get: () => settings[name],
      set(value) {
        check(value, called);
        settings[name] = value;
        changed(value);
      },
      enumerable: true, configurable: true,
    });
  };
  for (const name of ["directory", "filename"]) setting(name, wantString);
  for (const name of ["compact", "excludeNetwork", "excludeEnv"]) setting(name, wantBoolean);
  setting("signal", (value) => {
    wantString(value, "signal");
    if (os.constants.signals[value] === undefined) {
      const hint = os.constants.signals[value.toUpperCase()] === undefined ? "" : " (signals must use all capital letters)";
      throw fail(TypeError, "ERR_UNKNOWN_SIGNAL", `Unknown signal: ${value}${hint}`);
    }
  }, "signal", listen);
  for (const name of ["reportOnFatalError", "reportOnSignal", "reportOnUncaughtException"]) settings[name] = false;
  // Nobody is left to write one then.
  setting("reportOnFatalError", (value) => {
    wantBoolean(value, "trigger");
    if (value) throw unavailable("process.report.reportOnFatalError");
  });
  setting("reportOnSignal", wantBoolean, "trigger", listen);
  setting("reportOnUncaughtException", wantBoolean, "trigger", (isOn) => {
    // (See process.js.)
    natives.reportUncaught = isOn ? (error) => { write("Exception", "Exception", undefined, Object(error) === error ? error : new Error(String(error))); } : undefined;
  });
  const onSignal = (name) => { write(name, "Signal", undefined, { stack: "" }); };
  let heard;
  function listen() {
    if (heard !== undefined) process.off(heard, onSignal);
    heard = settings.reportOnSignal ? settings.signal : undefined;
    if (heard !== undefined) process.on(heard, onSignal);
  }

  const two = (number) => String(number).padStart(2, "0");
  const threadId = () => (natives.isWorker() ? require("worker_threads").threadId : 0);
  function nameAt(now) {
    const day = `${now.getFullYear()}${two(now.getMonth() + 1)}${two(now.getDate())}`;
    const time = `${two(now.getHours())}${two(now.getMinutes())}${two(now.getSeconds())}`;
    return `report.${day}.${time}.${process.pid}.${threadId()}.${String(++written).padStart(3, "0")}.json`;
  }

  function about(now, event, trigger, filename, error) {
    const permits = (scope) => natives.permits() || natives.permits(scope);
    const header = {
      reportVersion: 5, event, trigger, filename,
      dumpEventTime: now.toISOString().replace(/\.\d+/, ""), dumpEventTimeStamp: String(now.getTime()),
      processId: process.pid, threadId: threadId(), cwd: process.cwd(), commandLine: [...process.argv], nodejsVersion: process.version,
    };
    const libc = natives.libcVersion();
    if (libc !== undefined) header.glibcVersionRuntime = libc;
    Object.assign(header, {
      wordSize: 64, arch: process.arch, platform: process.platform, componentVersions: { ...process.versions }, release: { ...process.release },
      osName: os.type(), osRelease: os.release(), osVersion: os.version(), osMachine: os.machine(),
      cpus: os.cpus().map(({ model, speed, times }) => ({ model, speed, ...times })),
    });
    if (!settings.excludeNetwork && permits("net")) {
      header.networkInterfaces = Object.entries(os.networkInterfaces()).flatMap(([name, all]) =>
        all.map(({ internal, mac, address, netmask, family, scopeid }) => ({ name, internal, mac, address, netmask, family, ...(scopeid === undefined ? {} : { scopeid }) })));
    }
    header.host = os.hostname();

    if (error === undefined) {
      error = new Error("JavaScript Callstack");
      error.name = "Error [ERR_SYNTHETIC]";
      error.code = "ERR_SYNTHETIC";
      Error.captureStackTrace(error, trigger === "API" ? report.writeReport : report.getReport);
    }
    const [message, ...stack] = String(error.stack ?? error).split("\n");
    const all = {
      header,
      javascriptStack: {
        message, stack: stack.map((line) => line.trim()),
        errorProperties: Object.fromEntries(Object.entries(error).filter(([name]) => name !== "name").map(([name, value]) => [name, String(value)])),
      },
      javascriptHeap: heap(),
      resourceUsage: usage(),
      // There is no such library here.
      libuv: [],
    };
    // Any script finds these elsewhere, but reports are kept and sent.
    if (!settings.excludeEnv && natives.permits()) all.environmentVariables = { ...process.env };
    if (permits("fs.read")) {
      const objects = natives.sharedObjects();
      if (objects !== undefined) all.sharedObjects = objects;
    }
    return all;
  }

  function heap() {
    const heap = require("v8").getHeapStatistics();
    return { totalMemory: heap.total_heap_size, availableMemory: heap.total_available_size, usedMemory: heap.used_heap_size, memoryLimit: heap.heap_size_limit };
  }
  function usage() {
    const used = process.resourceUsage();
    const [total, free] = natives.machineMemory();
    const [user, kernel] = [used.userCPUTime / 1e6, used.systemCPUTime / 1e6];
    const percent = (seconds) => 100 * seconds / Math.max(process.uptime(), 1e-3);
    return {
      free_memory: free, total_memory: total, rss: process.memoryUsage.rss(), available_memory: free, userCpuSeconds: user, kernelCpuSeconds: kernel,
      cpuConsumptionPercent: percent(user + kernel), userCpuConsumptionPercent: percent(user), kernelCpuConsumptionPercent: percent(kernel),
      maxRss: used.maxRSS * 1024, pageFaults: { IORequired: used.majorPageFault, IONotRequired: used.minorPageFault },
      fsActivity: { reads: used.fsRead, writes: used.fsWrite },
    };
  }

  return report;
})
