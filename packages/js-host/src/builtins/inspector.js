// Node's `inspector`: no debugger can come, and of what a session can ask the engine only the
// counts of what ran are there. What is told to a debugger goes nowhere, as in Node when none is
// there.
(function (natives, require) {
  "use strict";
  const { fail, wantFunction, wantObject, wantString } = require("internal/errors");
  const { unavailable } = require("internal/stand-ins");
  const EventEmitter = require("events");

  const silent = (names) => Object.fromEntries(names.split(" ").map((name) => [name, { [name]() {} }[name]]));

  const refused = (code, message) => fail(Error, "ERR_INSPECTOR_COMMAND", `Inspector error ${code}: ${message}`);

  // What a session asked for, and the answers to it.
  class Profiler {
    #isOn = false;
    // How to count, while it does.
    #counting;
    "Profiler.enable"() { this.#isOn = true; }
    "Profiler.disable"() {
      this.end();
      this.#isOn = false;
    }
    "Profiler.startPreciseCoverage"({ callCount = false, detailed = false }) {
      if (!this.#isOn) throw refused(-32000, "Profiler is not enabled");
      this.#counting = { callCount, detailed };
      natives.startCounts();
      return { timestamp: natives.now() / 1000 };
    }
    "Profiler.stopPreciseCoverage"() {
      if (!this.#isOn) throw refused(-32000, "Profiler is not enabled");
      this.end();
    }
    "Profiler.takePreciseCoverage"() {
      if (this.#counting === undefined) throw refused(-32000, "Precise coverage has not been started.");
      const { callCount, detailed } = this.#counting, { result, timestamp } = JSON.parse(natives.takeCounts());
      for (const script of result) {
        for (const one of script.functions) {
          if (!detailed) {
            one.ranges.length = 1;
            one.isBlockCoverage = false;
          }
          if (!callCount) for (const range of one.ranges) range.count = Math.min(range.count, 1);
        }
      }
      return { result, timestamp };
    }
    end() { this.#counting = undefined; }
  }

  class Session extends EventEmitter {
    #profiler;
    connect() {
      if (this.#profiler !== undefined) throw fail(Error, "ERR_INSPECTOR_ALREADY_CONNECTED", "The inspector session is already connected");
      this.#profiler = new Profiler();
    }
    connectToMainThread() {
      if (natives.isWorker()) throw unavailable("inspector.Session.connectToMainThread");
      throw fail(Error, "ERR_INSPECTOR_NOT_WORKER", "Current thread is not a worker");
    }
    post(method, params, callback) {
      wantString(method, "method");
      if (callback === undefined && typeof params === "function") [params, callback] = [undefined, params];
      if (params != null) wantObject(params, "params");
      if (callback !== undefined) wantFunction(callback, "callback");
      if (this.#profiler === undefined) throw fail(Error, "ERR_INSPECTOR_NOT_CONNECTED", "Session is not connected");
      let answer;
      try {
        if (!/^Profiler\./.test(method) || !(method in this.#profiler)) throw refused(-32601, `'${method}' wasn't found`);
        answer = this.#profiler[method](params ?? {}) ?? {};
      } catch (error) {
        callback?.(error);
        return;
      }
      callback?.(null, answer);
    }
    disconnect() {
      this.#profiler?.end();
      this.#profiler = undefined;
    }
  }

  return {
    open() { throw unavailable("inspector.open"); },
    // It is closed.
    close() {},
    url() { return undefined; },
    waitForDebugger() { throw fail(Error, "ERR_INSPECTOR_NOT_ACTIVE", "Inspector is not active"); },
    console: silent("debug error info log warn dir dirxml table trace group groupCollapsed groupEnd clear count countReset assert profile profileEnd time timeLog timeEnd timeStamp context"),
    Session,
    Network: silent("requestWillBeSent responseReceived loadingFinished loadingFailed dataSent dataReceived webSocketCreated webSocketClosed webSocketHandshakeResponseReceived"),
    NetworkResources: silent("put"),
    DOMStorage: silent("domStorageItemAdded domStorageItemRemoved domStorageItemUpdated domStorageItemsCleared registerStorage"),
  };
})
