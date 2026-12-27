// Node's `stream/consumers`: all of a stream at once.
(function (natives, require) {
  "use strict";
  const { Buffer } = require("buffer");

  async function text(stream) {
    const decoder = new TextDecoder();
    let all = "";
    for await (const chunk of stream) all += typeof chunk === "string" ? chunk : decoder.decode(chunk, { stream: true });
    return all + decoder.decode();
  }
  async function buffer(stream) {
    const chunks = [];
    for await (const chunk of stream) {
      if (typeof chunk === "string") chunks.push(Buffer.from(chunk));
      else if (chunk instanceof ArrayBuffer) chunks.push(Buffer.from(chunk));
      else chunks.push(ArrayBuffer.isView(chunk) ? Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength) : Buffer.from(String(chunk)));
    }
    return Buffer.concat(chunks);
  }
  async function bytes(stream) { return new Uint8Array(await arrayBuffer(stream)); }
  async function arrayBuffer(stream) {
    const { buffer: whole, byteOffset, byteLength } = await buffer(stream);
    return whole.slice(byteOffset, byteOffset + byteLength);
  }
  async function json(stream) { return JSON.parse(await text(stream)); }
  async function blob(stream) { return new (require("internal/web-fetch").Blob)([await arrayBuffer(stream)]); }
  return { arrayBuffer, blob, buffer, bytes, text, json };
})
