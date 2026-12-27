//! Interfaces of the web platform in JavaScript that pages and `bmux js` share. Hosts compile a
//! source when a script first asks for one of its names.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

/// The streams of the web: a function `(env)` that returns `{ classes, internals }`. The top of
/// the file says what `env` has.
pub const STREAMS: &str = include_str!("streams.js");

/// The globals that [`STREAMS`] defines, for a host that compresses.
pub const STREAM_CLASSES: &[&str] = &[
    "ByteLengthQueuingStrategy",
    "CompressionStream",
    "CountQueuingStrategy",
    "DecompressionStream",
    "ReadableByteStreamController",
    "ReadableStream",
    "ReadableStreamBYOBReader",
    "ReadableStreamBYOBRequest",
    "ReadableStreamDefaultController",
    "ReadableStreamDefaultReader",
    "TextDecoderStream",
    "TextEncoderStream",
    "TransformStream",
    "TransformStreamDefaultController",
    "WritableStream",
    "WritableStreamDefaultController",
    "WritableStreamDefaultWriter",
];

/// `fetch`, `Request`, `Response`, `Headers`, `FormData`, `Blob` and `File`: a function `(env)`
/// that returns `{ classes, fetch, internals }`. The top of the file says what `env` has.
pub const FETCH: &str = include_str!("fetch.js");
