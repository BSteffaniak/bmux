// Node's `inspector`: no debugger can come, and a session with the engine cannot be opened. What
// is told to a debugger goes nowhere, as in Node when none is there.
(function (natives, require) {
  "use strict";
  const { fail } = require("internal/errors");
  const { unavailable } = require("internal/stand-ins");
  const EventEmitter = require("events");

  const silent = (names) => Object.fromEntries(names.split(" ").map((name) => [name, { [name]() {} }[name]]));

  class Session extends EventEmitter {
    connect() { throw unavailable("inspector.Session.connect"); }
    connectToMainThread() {
      if (natives.isWorker()) throw unavailable("inspector.Session.connectToMainThread");
      throw fail(Error, "ERR_INSPECTOR_NOT_WORKER", "Current thread is not a worker");
    }
    post() { throw fail(Error, "ERR_INSPECTOR_NOT_CONNECTED", "Session is not connected"); }
    disconnect() {}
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
