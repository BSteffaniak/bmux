// `EventSource` (HTML section 9.2): compiled by prelude.js on first use.
(function (H, env) {
  "use strict";
  const { EventTarget, Event, MessageEvent, DOMException, URL, fire, baseHref, later, clearLater, clock, network } = env;
  const CONNECTING = 0, OPEN = 1, CLOSED = 2;
  // The pause before another connection, in milliseconds: what the server said, but no less than
  // `SHORTEST`. It doubles with each connection in a row that brought no event and was over before
  // `STEADY`, up to `LONGEST`.
  const PAUSE = 3000, SHORTEST = 500, LONGEST = 60000, STEADY = 10000, DAY = 86400000;

  class EventSource extends EventTarget {
    #url; #withCredentials; #state = CONNECTING;
    #request = 0; #timer = 0; #origin = ""; #lastEventId = ""; #retry = PAUSE; #failures = 0; #opened = 0;
    constructor(url, init) {
      if (arguments.length === 0) throw new TypeError("Failed to construct 'EventSource': 1 argument required, but only 0 present.");
      super();
      const given = String(url);
      if (init !== undefined && init !== null && typeof init !== "object" && typeof init !== "function") throw new TypeError("Failed to construct 'EventSource': The provided value is not of type 'EventSourceInit'.");
      this.#withCredentials = Boolean(init && init.withCredentials);
      try { this.#url = new URL(given, baseHref()).href; } catch (e) {
        throw new DOMException("Failed to construct 'EventSource': Cannot open an EventSource to '" + given + "'. The URL is invalid.", "SyntaxError");
      }
      this.onopen = null; this.onmessage = null; this.onerror = null;
      this.#timer = later(() => this.#connect(), 0);
    }
    get url() { return this.#url; }
    get withCredentials() { return this.#withCredentials; }
    get readyState() { return this.#state; }
    close() {
      this.#state = CLOSED;
      clearLater(this.#timer);
      if (this.#request) network().close(this.#request);
      this.#request = 0;
    }
    #tell(event) {
      event.isTrusted = true;
      fire(this, event);
    }
    #connect() {
      const [id, reason] = H.eventsOpen(this.#url, this.#withCredentials, this.#lastEventId);
      if (id === "") { this.#fail(reason); return; }
      this.#request = Number(id);
      this.#expect();
    }
    #expect() { network().expect(this.#request, (kind, fields) => this.#onAnswer(kind, fields)); }
    #onAnswer(kind, fields) {
      if (kind === "failed" || kind === "end") this.#reconnect(kind === "end" ? "the server ended it" : fields[2], kind === "failed");
      else if (kind === "refused") this.#fail(fields[2]);
      else if (kind === "events") this.#receive(fields);
      else {
        this.#origin = new URL(fields[3]).origin;
        this.#state = OPEN;
        this.#opened = clock();
        this.#tell(new Event("open"));
        if (kind === "body") this.#read(); else if (this.#state === OPEN) this.#reconnect("it was empty", false);
      }
    }
    #read() {
      if (this.#state !== OPEN) return;
      this.#expect();
      H.fetchRead(this.#request, "events");
    }
    // `fields`: see `events_fields` of the natives.
    #receive(fields) {
      this.#lastEventId = fields[2];
      if (fields[3] !== "") this.#retry = Math.min(Number(fields[3]), DAY);
      if (fields.length > 4) this.#failures = 0;
      for (let i = 4; i < fields.length && this.#state === OPEN; i += 3) {
        this.#tell(new MessageEvent(fields[i], { data: fields[i + 1], origin: this.#origin, lastEventId: fields[i + 2] }));
      }
      this.#read();
    }
    #reconnect(reason, isFailure) {
      this.#request = 0;
      if (this.#state === OPEN && clock() - this.#opened >= STEADY) this.#failures = 0;
      this.#state = CONNECTING;
      const pause = Math.max(this.#retry, SHORTEST);
      const longer = Math.min(pause * 2 ** Math.min(this.#failures, 16), Math.max(pause, LONGEST));
      this.#failures++;
      H.log(isFailure ? 2 : 0, "EventSource " + this.#url + " connects again in " + longer + " ms: " + reason);
      this.#timer = later(() => this.#connect(), longer);
      this.#tell(new Event("error"));
    }
    #fail(reason) {
      this.#request = 0;
      this.#state = CLOSED;
      H.log(2, "EventSource failed: " + reason);
      this.#tell(new Event("error"));
    }
  }
  for (const [name, value] of [["CONNECTING", CONNECTING], ["OPEN", OPEN], ["CLOSED", CLOSED]]) {
    for (const holder of [EventSource, EventSource.prototype]) Object.defineProperty(holder, name, { value, enumerable: true });
  }
  for (const name of ["url", "withCredentials", "readyState", "close"]) Object.defineProperty(EventSource.prototype, name, { enumerable: true });
  Object.defineProperty(EventSource.prototype, Symbol.toStringTag, { value: "EventSource", configurable: true });
  return EventSource;
})
