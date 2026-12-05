"""bmux's process plugin protocol: framed requests on stdin, framed responses
and publications on stdout.

A frame is ``BMUXPRC1``, a big-endian u32 length, then a service-codec value:
a ``ProcessInvocationRequest`` from the host, a ``ProcessInvocationResponse``
from the plugin. A long-running plugin (``process_persistent_worker = true``)
keeps reading requests; it may write ``Publish`` frames at any time.
"""

from __future__ import annotations

import struct
import sys
from typing import Any, BinaryIO

from .codec import I32, U8, U16, Some, Variant, decode, encode

MAGIC = b"BMUXPRC1"
PROTOCOL_VERSION = U16(1)


def read_frame(stream: BinaryIO) -> bytes | None:
    """The next frame's payload, or ``None`` when the host closed stdin."""
    header = stream.read(len(MAGIC) + 4)
    if not header:
        return None
    if len(header) != len(MAGIC) + 4 or not header.startswith(MAGIC):
        raise ValueError("not a BMUXPRC1 frame")
    (length,) = struct.unpack(">I", header[len(MAGIC) :])
    payload = stream.read(length)
    if len(payload) != length:
        raise ValueError("truncated frame")
    return payload


def write_frame(stream: BinaryIO, payload: bytes) -> None:
    stream.write(MAGIC + struct.pack(">I", len(payload)) + payload)
    stream.flush()


def decode_request(payload: bytes) -> Variant:
    """A ``ProcessInvocationRequest``: a variant (``Command``, ``Lifecycle``,
    ``Event`` or ``Service``) whose fields are a dict."""
    request = decode(payload)
    if not isinstance(request, Variant) or request.fields is None:
        raise ValueError("not a process invocation request")
    return request


def _response(name: str, invocation_id: str, **fields: Any) -> bytes:
    return encode(
        Variant(
            name,
            fields={"protocol_version": PROTOCOL_VERSION, "invocation_id": invocation_id, **fields},
        )
    )


def lifecycle_response(invocation_id: str, status: int = 0) -> bytes:
    return _response("Lifecycle", invocation_id, status=I32(status))


def event_response(invocation_id: str, status: int | None = None) -> bytes:
    return _response(
        "Event", invocation_id, status=None if status is None else Some(I32(status))
    )


def command_response(invocation_id: str, status: int = 0) -> bytes:
    return _response("Command", invocation_id, status=I32(status), outcome=None)


def service_response(invocation_id: str, payload: bytes) -> bytes:
    return _response(
        "Service", invocation_id, response={"payload": payload, "error": None}
    )


def error_response(invocation_id: str | None, details: str, status: int = 1) -> bytes:
    return encode(
        Variant(
            "Error",
            fields={
                "protocol_version": PROTOCOL_VERSION,
                "invocation_id": None if invocation_id is None else Some(invocation_id),
                "details": details,
                "status": Some(I32(status)),
            },
        )
    )


def publish(kind: str, payload: bytes, state: bool = False) -> bytes:
    """A publication on one of the plugin's declared event kinds."""
    return encode(
        Variant(
            "Publish",
            fields={
                "protocol_version": PROTOCOL_VERSION,
                "kind": kind,
                "state": state,
                # `Vec<u8>` on the Rust side: a sequence of bytes.
                "payload": [U8(byte) for byte in payload],
            },
        )
    )


def log(message: str) -> None:
    """Write a diagnostic line where the host keeps the plugin's stderr."""
    sys.stderr.write(message + "\n")
    sys.stderr.flush()
