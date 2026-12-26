// Node's `diagnostics_channel`: named channels that libraries publish messages to, and that cost
// next to nothing while nobody listens.
(function (natives, require, process) {
  "use strict";
  const { invalidType, wantFunction } = require("internal/errors");
  const { setPrototypeOf, getPrototypeOf } = Object;
  const plain = (data) => data;

  // The channels that somebody holds, by name; those with subscribers are held here.
  const channels = new Map();
  const active = new Set();
  const gone = new FinalizationRegistry((name) => {
    if (channels.get(name)?.deref() === undefined) channels.delete(name);
  });

  // `Channel` has the methods of a channel nobody listens to. One with subscribers is an
  // `ActiveChannel` instead.
  class ActiveChannel {
    subscribe(subscription) {
      wantFunction(subscription, "subscription");
      // Copied, so one that is being published to sees no change.
      this._subscribers = [...this._subscribers, subscription];
    }
    unsubscribe(subscription) {
      const at = this._subscribers.indexOf(subscription);
      if (at === -1) return false;
      this._subscribers = this._subscribers.toSpliced(at, 1);
      rest(this);
      return true;
    }
    bindStore(store, transform) { this._stores.set(store, transform); }
    unbindStore(store) {
      if (!this._stores.delete(store)) return false;
      rest(this);
      return true;
    }
    get hasSubscribers() { return true; }
    publish(data) {
      for (const subscriber of this._subscribers) {
        try { subscriber(data, this.name); } catch (error) { process.nextTick(() => { throw error; }); }
      }
    }
    runStores(data, run, self, ...args) {
      let call = () => {
        this.publish(data);
        return Reflect.apply(run, self, args);
      };
      for (const [store, transform = plain] of this._stores) {
        const next = call;
        call = () => {
          let context;
          try { context = transform(data); } catch (error) {
            process.nextTick(() => { throw error; });
            return next();
          }
          return store.run(context, next);
        };
      }
      return call();
    }
  }

  function wake(channel) {
    setPrototypeOf(channel, ActiveChannel.prototype);
    channel._subscribers = [];
    channel._stores = new Map();
    active.add(channel);
  }
  function rest(channel) {
    if (channel._subscribers.length > 0 || channel._stores.size > 0) return;
    setPrototypeOf(channel, Channel.prototype);
    channel._subscribers = undefined;
    channel._stores = undefined;
    active.delete(channel);
  }

  class Channel {
    constructor(name) {
      this._subscribers = undefined;
      this._stores = undefined;
      this.name = name;
      channels.set(name, new WeakRef(this));
      gone.register(this, name);
    }
    static [Symbol.hasInstance](value) {
      const prototype = value === null || typeof value !== "object" ? null : getPrototypeOf(value);
      return prototype === Channel.prototype || prototype === ActiveChannel.prototype;
    }
    subscribe(subscription) {
      wantFunction(subscription, "subscription");
      wake(this);
      this.subscribe(subscription);
    }
    unsubscribe() { return false; }
    bindStore(store, transform) {
      wake(this);
      this.bindStore(store, transform);
    }
    unbindStore() { return false; }
    get hasSubscribers() { return false; }
    publish() {}
    runStores(data, run, self, ...args) { return Reflect.apply(run, self, args); }
  }

  function channel(name) {
    const known = channels.get(name)?.deref();
    if (known) return known;
    if (typeof name !== "string" && typeof name !== "symbol") throw invalidType("channel", ["string", "symbol"], name);
    return new Channel(name);
  }
  const subscribe = (name, subscription) => channel(name).subscribe(subscription);
  const unsubscribe = (name, subscription) => channel(name).unsubscribe(subscription);
  const hasSubscribers = (name) => channels.get(name)?.deref()?.hasSubscribers ?? false;

  const EVENTS = ["start", "end", "asyncStart", "asyncEnd", "error"];

  class TracingChannel {
    constructor(nameOrChannels) {
      for (const event of EVENTS) {
        let own;
        if (typeof nameOrChannels === "string") own = channel(`tracing:${nameOrChannels}:${event}`);
        else if (nameOrChannels !== null && typeof nameOrChannels === "object") {
          own = nameOrChannels[event];
          if (!(own instanceof Channel)) {
            // What Node says of one that is missing.
            if (own === undefined || own === null) throw new TypeError("Cannot convert undefined or null to object");
            throw invalidType(`nameOrChannels.${event}`, ["Channel"], own);
          }
        } else throw invalidType("nameOrChannels", ["string", "TracingChannel", "Object"], nameOrChannels);
        Object.defineProperty(this, event, { value: own });
      }
    }
    get hasSubscribers() { return EVENTS.some((event) => this[event].hasSubscribers); }
    subscribe(handlers) {
      for (const event of EVENTS) if (handlers[event]) this[event].subscribe(handlers[event]);
    }
    unsubscribe(handlers) {
      let done = true;
      for (const event of EVENTS) if (handlers[event] && !this[event].unsubscribe(handlers[event])) done = false;
      return done;
    }
    traceSync(run, context = {}, self, ...args) {
      if (!this.hasSubscribers) return Reflect.apply(run, self, args);
      const { start, end, error } = this;
      return start.runStores(context, () => {
        try {
          const result = Reflect.apply(run, self, args);
          context.result = result;
          return result;
        } catch (thrown) {
          context.error = thrown;
          error.publish(context);
          throw thrown;
        } finally { end.publish(context); }
      });
    }
    tracePromise(run, context = {}, self, ...args) {
      if (!this.hasSubscribers) return Reflect.apply(run, self, args);
      const { start, end, asyncStart, asyncEnd, error } = this;
      const resolved = (result) => {
        context.result = result;
        asyncStart.publish(context);
        asyncEnd.publish(context);
        return result;
      };
      const rejected = (reason) => {
        context.error = reason;
        error.publish(context);
        asyncStart.publish(context);
        asyncEnd.publish(context);
        return Promise.reject(reason);
      };
      return start.runStores(context, () => {
        try {
          let promise = Reflect.apply(run, self, args);
          if (!(promise instanceof Promise)) promise = Promise.resolve(promise);
          return promise.then(resolved, rejected);
        } catch (thrown) {
          context.error = thrown;
          error.publish(context);
          throw thrown;
        } finally { end.publish(context); }
      });
    }
    traceCallback(run, position = -1, context = {}, self, ...args) {
      if (!this.hasSubscribers) return Reflect.apply(run, self, args);
      const { start, end, asyncStart, asyncEnd, error } = this;
      const callback = args.at(position);
      wantFunction(callback, "callback");
      args.splice(position, 1, function (failed, result) {
        if (failed) {
          context.error = failed;
          error.publish(context);
        } else context.result = result;
        return asyncStart.runStores(context, () => {
          try { return Reflect.apply(callback, this, arguments); } finally { asyncEnd.publish(context); }
        });
      });
      return start.runStores(context, () => {
        try { return Reflect.apply(run, self, args); } catch (thrown) {
          context.error = thrown;
          error.publish(context);
          throw thrown;
        } finally { end.publish(context); }
      });
    }
  }
  const tracingChannel = (nameOrChannels) => new TracingChannel(nameOrChannels);

  return { channel, hasSubscribers, subscribe, tracingChannel, unsubscribe, Channel };
})
