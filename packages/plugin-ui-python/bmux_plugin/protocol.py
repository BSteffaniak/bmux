"""Version 2 of bmux's process plugin protocol: both sides ask and answer.

A frame is ``BMUXPRC2``, a big-endian u32 length, then a service-codec value: a
``ProcessHostFrame`` from the host, a ``ProcessPluginFrame`` from the plugin.
``docs/plugins.md`` describes them. :class:`bmux_plugin.Plugin` speaks this
protocol; nothing else needs this module.
"""

from __future__ import annotations

import struct
from typing import Any, BinaryIO

from bmux_ui.codec import I32, U8, U16, U32, U64, Some, Variant, encode

MAGIC = b"BMUXPRC2"
TRANSPORT = "stdio-v2"
VERSION = U16(2)
# The host holds a plugin to these too.
MAX_FRAME_BYTES = 4 * 1024 * 1024
MAX_PAYLOAD_BYTES = 1024 * 1024
STREAM_WINDOW = 16


def read_frame(stream: BinaryIO) -> bytes | None:
    """The next frame's payload, or ``None`` when the host closed stdin."""
    header = stream.read(len(MAGIC) + 4)
    if not header:
        return None
    if len(header) != len(MAGIC) + 4 or not header.startswith(MAGIC):
        raise ValueError("not a BMUXPRC2 frame")
    (length,) = struct.unpack(">I", header[len(MAGIC) :])
    if length > MAX_FRAME_BYTES:
        raise ValueError(f"a frame of {length} bytes is over the limit")
    payload = stream.read(length)
    if len(payload) != length:
        raise ValueError("truncated frame")
    return payload


def frame(value: Variant) -> bytes:
    payload = encode(value)
    if len(payload) > MAX_FRAME_BYTES:
        raise ValueError(f"a frame of {len(payload)} bytes is over the limit")
    return MAGIC + struct.pack(">I", len(payload)) + payload


def _answer(kind: str, invocation_id: str | None, /, **fields: Any) -> Variant:
    about = {"protocol_version": VERSION}
    if invocation_id is not None:
        about["invocation_id"] = invocation_id
    return Variant("Answer", Variant(kind, fields={**about, **fields}))


def lifecycle(invocation_id: str) -> Variant:
    return _answer("Lifecycle", invocation_id, status=I32(0))


def event(invocation_id: str) -> Variant:
    return _answer("Event", invocation_id, status=Some(I32(0)))


def command(invocation_id: str, status: int, error: str | None = None) -> Variant:
    outcome = Some({"error_message": None if error is None else Some(error)})
    return _answer("Command", invocation_id, status=I32(status), outcome=outcome)


def service(invocation_id: str, payload: bytes, error: tuple[str, str] | None = None) -> Variant:
    refused = None if error is None else Some({"code": error[0], "message": error[1]})
    return _answer("Service", invocation_id, response={"payload": payload, "error": refused})


def error(invocation_id: str, details: str) -> Variant:
    return _answer("Error", None, invocation_id=Some(invocation_id), details=details, status=Some(I32(1)))


def publish(kind: str, payload: bytes, state: bool) -> Variant:
    return _answer("Publish", None, kind=kind, state=state, payload=[U8(byte) for byte in payload])


def host_call(call: int, invocation_id: str | None, request: dict, streaming: bool, timeout: float | None) -> Variant:
    return Variant(
        "HostCall",
        {
            "call": U64(call),
            "invocation_id": None if invocation_id is None else Some(invocation_id),
            "capability": request["capability"],
            "kind": Variant(request["kind"]),
            "interface": request["interface"],
            "operation": request["operation"],
            "payload": request["payload"],
            "timeout_ms": None if timeout is None else Some(U64(max(0, round(timeout * 1000)))),
            "streaming": streaming,
        },
    )


def cancel(call: int) -> Variant:
    return Variant("Cancel", fields={"call": U64(call)})


def stream_event(invocation_id: str, payload: bytes) -> Variant:
    return Variant("Event", fields={"invocation_id": invocation_id, "payload": payload})


def credit(call: int, frames: int) -> Variant:
    return Variant("Credit", fields={"call": U64(call), "frames": U32(frames)})


def turn(invocation_id: str, turn: str) -> Variant:
    """`turn` is ``Runs``, ``Queued`` or ``Waits``."""
    return Variant("Turn", fields={"invocation_id": invocation_id, "turn": Variant(turn)})
