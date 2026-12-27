# bmux_web_scripts

Interfaces of the web platform written once, in JavaScript, for both hosts that
have them: pages ([`bmux_web_api`](../web-api/README.md)) and `bmux js`
([`bmux_js_host`](../js-host/README.md)). This crate only holds the source. A
host compiles it when a script first asks for one of its names, so programs that
use none pay for none.

- `STREAMS` (`src/streams.js`): the [Streams Standard](https://streams.spec.whatwg.org/)
  (`ReadableStream` with byte streams, `WritableStream`, `TransformStream`, the
  queuing strategies), `TextEncoderStream`, `TextDecoderStream` and, for a host
  that can compress, `CompressionStream` and `DecompressionStream`. The functions
  are the abstract operations of the standard, step by step. What it needs of a
  host is at its top.

- `FETCH` (`src/fetch.js`): the classes of the [Fetch Standard](https://fetch.spec.whatwg.org/)
  (`fetch`, `Request`, `Response`, `Headers`) with `FormData`, `Blob` and
  `File`. How servers are asked is the host's: it gives the head of a response
  first and then its body in pieces. Only `bmux js` uses it yet.

Streams cannot be transferred: `structuredClone` and `postMessage` refuse them
with a `DataCloneError`, also in the list of what to transfer.

The tests are in the hosts: both run the web platform tests in `tests/wpt/`
([where they are from](tests/wpt/README.md)).
