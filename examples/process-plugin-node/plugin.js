#!/usr/bin/env node
const MAGIC = Buffer.from("BMUXPRC1", "ascii");

function encodeU32Leb128(value) {
  const out = [];
  let n = value >>> 0;
  do {
    let byte = n & 0x7f;
    n >>>= 7;
    if (n !== 0) {
      byte |= 0x80;
    }
    out.push(byte);
  } while (n !== 0);
  return Buffer.from(out);
}

function decodeU32Leb128(buffer, offset = 0) {
  let result = 0;
  let shift = 0;
  let index = offset;
  while (index < buffer.length) {
    const byte = buffer[index];
    result |= (byte & 0x7f) << shift;
    index += 1;
    if ((byte & 0x80) === 0) {
      return { value: result >>> 0, nextOffset: index };
    }
    shift += 7;
    if (shift > 28) {
      throw new Error("varint too large");
    }
  }
  throw new Error("truncated varint");
}

function encodeString(value) {
  const bytes = Buffer.from(value, "utf8");
  return Buffer.concat([encodeU32Leb128(bytes.length), bytes]);
}

// Typed-stable service-codec values: every value starts with a type tag,
// integers are LEB128 varints (signed ones zigzag-encoded), strings are
// length-prefixed, and a struct variant is NAMED_VARIANT, its name, its field
// count, then (field name, value) pairs.
const I32 = 4;
const U16 = 7;
const STRING = 13;
const NONE = 15;
const SOME = 16;
const NAMED_VARIANT = 21;
const PROTOCOL_VERSION = 1;

function tagged(tag, ...parts) {
  return Buffer.concat([Buffer.from([tag]), ...parts]);
}

function i32(value) {
  return tagged(I32, encodeU32Leb128(((value << 1) ^ (value >> 31)) >>> 0));
}

function u16(value) {
  return tagged(U16, encodeU32Leb128(value));
}

function string(value) {
  return tagged(STRING, encodeString(value));
}

function structVariant(name, fields) {
  const parts = [Buffer.from([NAMED_VARIANT]), encodeString(name), encodeU32Leb128(fields.length)];
  for (const [field, value] of fields) {
    parts.push(encodeString(field), value);
  }
  return Buffer.concat(parts);
}

function encodeFrame(payloadBuffer) {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(payloadBuffer.length, 0);
  return Buffer.concat([MAGIC, len, payloadBuffer]);
}

function decodeFrame(buffer) {
  if (buffer.length < MAGIC.length + 4) {
    throw new Error("truncated frame header");
  }
  if (!buffer.subarray(0, MAGIC.length).equals(MAGIC)) {
    throw new Error("missing BMUXPRC1 prefix");
  }
  const len = buffer.readUInt32BE(MAGIC.length);
  const start = MAGIC.length + 4;
  const end = start + len;
  if (buffer.length !== end) {
    throw new Error("invalid frame length");
  }
  return buffer.subarray(start, end);
}

function encodeCommandSuccessResponse(invocationId) {
  // ProcessInvocationResponse::Command { protocol_version, invocation_id,
  //   status: 0, outcome: None }
  return structVariant("Command", [
    ["protocol_version", u16(PROTOCOL_VERSION)],
    ["invocation_id", string(invocationId)],
    ["status", i32(0)],
    ["outcome", Buffer.from([NONE])],
  ]);
}

// The host counts a plugin that does not answer its activation with status 0 as
// not active, and says in its log which events a plugin failed to handle.
function encodeLifecycleSuccessResponse(invocationId) {
  // ProcessInvocationResponse::Lifecycle { protocol_version, invocation_id,
  //   status: 0 }
  return structVariant("Lifecycle", [
    ["protocol_version", u16(PROTOCOL_VERSION)],
    ["invocation_id", string(invocationId)],
    ["status", i32(0)],
  ]);
}

function encodeEventResponse(invocationId) {
  // ProcessInvocationResponse::Event { protocol_version, invocation_id,
  //   status: None }
  return structVariant("Event", [
    ["protocol_version", u16(PROTOCOL_VERSION)],
    ["invocation_id", string(invocationId)],
    ["status", Buffer.from([NONE])],
  ]);
}

function encodeErrorResponse(invocationId, details, statusCode) {
  // ProcessInvocationResponse::Error { protocol_version, invocation_id,
  //   details, status }
  return structVariant("Error", [
    ["protocol_version", u16(PROTOCOL_VERSION)],
    [
      "invocation_id",
      invocationId === null ? Buffer.from([NONE]) : tagged(SOME, string(invocationId)),
    ],
    ["details", string(details)],
    ["status", tagged(SOME, i32(statusCode))],
  ]);
}

function readRawString(buffer, offset) {
  const { value: length, nextOffset } = decodeU32Leb128(buffer, offset);
  if (nextOffset + length > buffer.length) {
    throw new Error("truncated string");
  }
  return {
    value: buffer.toString("utf8", nextOffset, nextOffset + length),
    next: nextOffset + length,
  };
}

// The request's variant name and invocation id: a request is a struct variant
// whose first fields are `protocol_version` (u16) and `invocation_id` (string).
function requestHeader(payload) {
  if (payload[0] !== NAMED_VARIANT) {
    throw new Error("not a process invocation request");
  }
  const variant = readRawString(payload, 1);
  let at = decodeU32Leb128(payload, variant.next).nextOffset;
  let field = readRawString(payload, at);
  if (field.value !== "protocol_version" || payload[field.next] !== U16) {
    throw new Error("unexpected request header");
  }
  at = decodeU32Leb128(payload, field.next + 1).nextOffset;
  field = readRawString(payload, at);
  if (field.value !== "invocation_id" || payload[field.next] !== STRING) {
    throw new Error("unexpected request header");
  }
  return { variant: variant.value, invocationId: readRawString(payload, field.next + 1).value };
}

function handleRequest(decodedPayload) {
  let header;
  try {
    header = requestHeader(decodedPayload);
  } catch {
    return encodeErrorResponse(null, "invalid BMUX service-codec request payload", 2);
  }

  if (header.variant === "Command") {
    return encodeCommandSuccessResponse(header.invocationId);
  }
  if (header.variant === "Lifecycle") {
    return encodeLifecycleSuccessResponse(header.invocationId);
  }
  if (header.variant === "Event") {
    return encodeEventResponse(header.invocationId);
  }
  return encodeErrorResponse(header.invocationId, "unsupported request kind in node example", 2);
}

const chunks = [];
process.stdin.on("data", (chunk) => chunks.push(chunk));
process.stdin.on("end", () => {
  try {
    const requestFrame = Buffer.concat(chunks);
    const payload = decodeFrame(requestFrame);
    const responsePayload = handleRequest(payload);
    process.stdout.write(encodeFrame(responsePayload));
  } catch (error) {
    process.stderr.write(`node process plugin example failed: ${error.message}\n`);
    process.exitCode = 2;
  }
});
