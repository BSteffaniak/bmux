#!/usr/bin/env python3
from __future__ import annotations

import struct
import sys

MAGIC = b"BMUXPRC1"


def read_frame(stdin_bytes: bytes) -> bytes:
    if len(stdin_bytes) < len(MAGIC) + 4:
        raise ValueError("truncated frame header")
    if not stdin_bytes.startswith(MAGIC):
        raise ValueError("missing BMUXPRC1 prefix")
    payload_len = struct.unpack(">I", stdin_bytes[len(MAGIC) : len(MAGIC) + 4])[0]
    start = len(MAGIC) + 4
    end = start + payload_len
    if len(stdin_bytes) != end:
        raise ValueError("invalid frame length")
    return stdin_bytes[start:end]


def encode_frame(payload: bytes) -> bytes:
    return MAGIC + struct.pack(">I", len(payload)) + payload


# Responses are typed-stable service-codec values: every value starts with a
# type tag, integers are LEB128 varints (signed ones zigzag-encoded), strings
# are length-prefixed, and a struct variant is NAMED_VARIANT, its name, its
# field count, then (field name, value) pairs.
U8, U16, I32, STRING, NONE, SOME, SEQ, NAMED_VARIANT = 6, 7, 4, 13, 15, 16, 17, 21
BOOL = 1
PROTOCOL_VERSION = 1


def encode_u32_leb128(value: int) -> bytes:
    out = bytearray()
    current = value & 0xFFFFFFFF
    while True:
        byte = current & 0x7F
        current >>= 7
        if current:
            byte |= 0x80
        out.append(byte)
        if not current:
            break
    return bytes(out)


def decode_u32_leb128(payload: bytes, offset: int = 0) -> tuple[int, int]:
    result = 0
    shift = 0
    index = offset
    while index < len(payload):
        byte = payload[index]
        result |= (byte & 0x7F) << shift
        index += 1
        if byte & 0x80 == 0:
            return result, index
        shift += 7
        if shift > 28:
            raise ValueError("varint too large")
    raise ValueError("truncated varint")


def raw_str(value: str) -> bytes:
    payload = value.encode("utf-8")
    return encode_u32_leb128(len(payload)) + payload


def u16(value: int) -> bytes:
    return bytes([U16]) + encode_u32_leb128(value)


def i32(value: int) -> bytes:
    return bytes([I32]) + encode_u32_leb128(((value << 1) ^ (value >> 31)) & 0xFFFFFFFF)


def string(value: str) -> bytes:
    return bytes([STRING]) + raw_str(value)


def some(value: bytes) -> bytes:
    return bytes([SOME]) + value


def struct_variant(name: str, fields: list[tuple[str, bytes]]) -> bytes:
    out = bytes([NAMED_VARIANT]) + raw_str(name) + encode_u32_leb128(len(fields))
    for field, value in fields:
        out += raw_str(field) + value
    return out


def encode_command_success_response(invocation_id: str) -> bytes:
    # ProcessInvocationResponse::Command { protocol_version, invocation_id,
    #   status: 0, outcome: None }
    return struct_variant(
        "Command",
        [
            ("protocol_version", u16(PROTOCOL_VERSION)),
            ("invocation_id", string(invocation_id)),
            ("status", i32(0)),
            ("outcome", bytes([NONE])),
        ],
    )


def encode_error_response(invocation_id: str | None, details: str, status_code: int) -> bytes:
    # ProcessInvocationResponse::Error { protocol_version, invocation_id,
    #   details, status }
    return struct_variant(
        "Error",
        [
            ("protocol_version", u16(PROTOCOL_VERSION)),
            (
                "invocation_id",
                bytes([NONE]) if invocation_id is None else some(string(invocation_id)),
            ),
            ("details", string(details)),
            ("status", some(i32(status_code))),
        ],
    )


PRESENTATION_KIND = "example.process.python/presentation"

# A one-row bar split off the bottom of the attach viewport, drawn by every
# attach client. The JSON is bmux_plugin::surface::PublishedPresentation; only
# the fields the bar uses are stated.
PRESENTATION = (
    '{"revision":1,'
    '"layouts":[{"id":{"owner_plugin_id":"example.process.python","local_id":"bar"},'
    '"order":0,"operation":{"Split":{"edge":"Bottom","extent":{"Cells":1}}}}],'
    '"surfaces":[{"id":{"owner_plugin_id":"example.process.python","local_id":"bar",'
    '"retained_id":"70726f63-6573-732e-7079-74686f6e0001"},"revision":1,'
    '"target":{"Layout":{"owner_plugin_id":"example.process.python","local_id":"bar"}},'
    '"opaque":true,"ops":[{"TextRun":{"x":0,"y":0,"text":" from a python process ",'
    '"style":{"reverse":true}}}]}]}'
)


def encode_publish(kind: str, state: bool, payload: bytes) -> bytes:
    # ProcessInvocationResponse::Publish { protocol_version, kind, state,
    #   payload }, written before the invocation's response. `payload` is a
    #   `Vec<u8>`: a sequence of u8 values.
    sequence = bytes([SEQ]) + encode_u32_leb128(len(payload))
    sequence += b"".join(bytes([U8, byte]) for byte in payload)
    return struct_variant(
        "Publish",
        [
            ("protocol_version", u16(PROTOCOL_VERSION)),
            ("kind", string(kind)),
            ("state", bytes([BOOL, 1 if state else 0])),
            ("payload", sequence),
        ],
    )


def encode_lifecycle_success_response(invocation_id: str) -> bytes:
    # ProcessInvocationResponse::Lifecycle { protocol_version, invocation_id,
    #   status: 0 }.
    return struct_variant(
        "Lifecycle",
        [
            ("protocol_version", u16(PROTOCOL_VERSION)),
            ("invocation_id", string(invocation_id)),
            ("status", i32(0)),
        ],
    )


def encode_event_response(invocation_id: str) -> bytes:
    # ProcessInvocationResponse::Event { protocol_version, invocation_id,
    #   status: None }.
    return struct_variant(
        "Event",
        [
            ("protocol_version", u16(PROTOCOL_VERSION)),
            ("invocation_id", string(invocation_id)),
            ("status", bytes([NONE])),
        ],
    )


def read_raw_str(payload: bytes, offset: int) -> tuple[str, int]:
    length, start = decode_u32_leb128(payload, offset)
    if start + length > len(payload):
        raise ValueError("truncated string")
    return payload[start : start + length].decode("utf-8"), start + length


def request_header(payload: bytes) -> tuple[str, str]:
    """The request's variant name and invocation id. A request is a struct
    variant whose first fields are `protocol_version` (u16) and
    `invocation_id` (a string)."""
    if not payload or payload[0] != NAMED_VARIANT:
        raise ValueError("not a process invocation request")
    variant, at = read_raw_str(payload, 1)
    _, at = decode_u32_leb128(payload, at)
    field, at = read_raw_str(payload, at)
    if field != "protocol_version" or payload[at] != U16:
        raise ValueError("unexpected request header")
    _, at = decode_u32_leb128(payload, at + 1)
    field, at = read_raw_str(payload, at)
    if field != "invocation_id" or payload[at] != STRING:
        raise ValueError("unexpected request header")
    invocation_id, _ = read_raw_str(payload, at + 1)
    return variant, invocation_id


def handle_request(payload: bytes) -> list[bytes]:
    """The frames answering one request: publications, then the response."""
    try:
        variant, invocation_id = request_header(payload)
    except Exception:
        return [encode_error_response(None, "invalid BMUX service-codec request payload", 2)]

    if variant == "Command":
        return [encode_command_success_response(invocation_id)]
    if variant == "Lifecycle":
        # Lifecycle (activation): publish the presentation, then succeed.
        return [
            encode_publish(PRESENTATION_KIND, True, PRESENTATION.encode("utf-8")),
            encode_lifecycle_success_response(invocation_id),
        ]
    if variant == "Event":
        # The host's events; this example has no use for them.
        return [encode_event_response(invocation_id)]

    return [
        encode_error_response(invocation_id, "unsupported request kind in python example", 2)
    ]


def main() -> int:
    try:
        request_bytes = sys.stdin.buffer.read()
        payload = read_frame(request_bytes)
        for frame in handle_request(payload):
            sys.stdout.buffer.write(encode_frame(frame))
        sys.stdout.buffer.flush()
        return 0
    except Exception as error:
        sys.stderr.write(f"python process plugin example failed: {error}\n")
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
